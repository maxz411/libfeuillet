//! A PDF's links and outline, as every format gives them.
use hayro_interpret::hayro_syntax::Pdf;
use hayro_interpret::hayro_syntax::object::dict::keys::{
    A, ANNOTS, D, DEST, DESTS, F, FIRST, KIDS, LIMITS, NAMES, NEXT, RECT, S, SUBTYPE, TITLE, URI,
};
use hayro_interpret::hayro_syntax::object::{
    Array, Dict, Name, Object, ObjectIdentifier, Rect as PdfRect,
};
use hayro_interpret::util::{RectExt, TransformExt};
use rustc_hash::{FxHashMap, FxHashSet};
use vello::kurbo::{Affine, Point, Rect};

use feuillet_page::{Action, Destination, Link, OutlineEntry};

use crate::cpu::{ANNOT_HIDDEN, ANNOT_NO_VIEW};

/// Outline entries read at most, against files whose outline loops.
const MAX_OUTLINE: usize = 100_000;
/// How deep a name tree is followed.
const MAX_DEPTH: usize = 32;

pub(crate) struct Navigator<'a> {
    pdf: &'a Pdf,
    /// Each page's index, by its object.
    pages: &'a FxHashMap<ObjectIdentifier, usize>,
    catalog: Option<Dict<'a>>,
}

/// Each page's index, by its object.
pub(crate) fn page_objects(pdf: &Pdf) -> FxHashMap<ObjectIdentifier, usize> {
    pdf.pages()
        .iter()
        .enumerate()
        .filter_map(|(i, page)| Some((page.raw().obj_id()?, i)))
        .collect()
}

impl<'a> Navigator<'a> {
    pub(crate) fn new(pdf: &'a Pdf, pages: &'a FxHashMap<ObjectIdentifier, usize>) -> Self {
        let catalog = pdf.xref().get::<Dict<'_>>(pdf.xref().root_id());
        Self {
            pdf,
            pages,
            catalog,
        }
    }

    /// The links on a page, in annotation order: later ones are on top.
    pub(crate) fn links(&self, page: usize) -> Vec<Link> {
        let Some(p) = self.pdf.pages().get(page) else {
            return Vec::new();
        };
        let to_page = p.initial_transform(true).to_kurbo();
        let (w, h) = p.render_dimensions();
        let bounds = Rect::new(0., 0., w.into(), h.into());
        let Some(annotations) = p.raw().get::<Array<'_>>(ANNOTS) else {
            return Vec::new();
        };
        annotations
            .filter_iter::<Dict<'_>>()
            .filter(|a| {
                a.get::<Name<'_>>(SUBTYPE)
                    .is_some_and(|n| n.as_ref() == b"Link")
                    // Hidden or NoView: not drawn, so not followed.
                    && a.get::<u32>(F).unwrap_or(0) & (ANNOT_HIDDEN | ANNOT_NO_VIEW) == 0
            })
            .filter_map(|annotation| {
                let rect = to_page
                    .transform_rect_bbox(annotation.get::<PdfRect>(RECT)?.to_kurbo())
                    .intersect(bounds);
                if rect.is_zero_area() || !rect.is_finite() {
                    return None;
                }
                let action = match annotation.get::<Object<'_>>(DEST) {
                    Some(dest) => Action::GoTo(self.destination(dest)?),
                    None => self.action(&annotation.get::<Dict<'_>>(A)?)?,
                };
                Some(Link { rect, action })
            })
            .collect()
    }

    /// The document outline, top level first.
    pub(crate) fn outline(&self) -> Vec<OutlineEntry> {
        let Some(outlines) = self
            .catalog
            .as_ref()
            .and_then(|c| c.get::<Dict<'_>>(b"Outlines"))
        else {
            return Vec::new();
        };
        let mut seen = FxHashSet::default();
        self.entries(outlines.get::<Dict<'_>>(FIRST), &mut seen, 0)
    }

    fn entries(
        &self,
        mut item: Option<Dict<'a>>,
        seen: &mut FxHashSet<ObjectIdentifier>,
        depth: usize,
    ) -> Vec<OutlineEntry> {
        let mut entries = Vec::new();
        while let Some(dict) = item {
            if seen.len() >= MAX_OUTLINE || depth > MAX_DEPTH {
                break;
            }
            if let Some(id) = dict.obj_id()
                && !seen.insert(id)
            {
                break;
            }
            let children = self.entries(dict.get::<Dict<'_>>(FIRST), seen, depth + 1);
            let title = dict
                .get::<hayro_interpret::hayro_syntax::object::String<'_>>(TITLE)
                .map(|t| decode_text(t.as_bytes()))
                .unwrap_or_default();
            let title = title.trim();
            let destination = match dict.get::<Object<'_>>(DEST) {
                Some(dest) => self.destination(dest),
                None => dict
                    .get::<Dict<'_>>(A)
                    .and_then(|a| match self.action(&a)? {
                        Action::GoTo(to) => Some(to),
                        Action::Open(_) => None,
                    }),
            };
            if title.is_empty() {
                // Keep what it groups.
                entries.extend(children);
            } else {
                entries.push(OutlineEntry {
                    title: title.into(),
                    destination,
                    children,
                });
            }
            item = dict.get::<Dict<'_>>(NEXT);
        }
        entries
    }

    fn action(&self, action: &Dict<'a>) -> Option<Action> {
        let kind = action.get::<Name<'_>>(S)?;
        match kind.as_ref() {
            b"GoTo" => Some(Action::GoTo(
                self.destination(action.get::<Object<'_>>(D)?)?,
            )),
            b"URI" => {
                let uri = action.get::<hayro_interpret::hayro_syntax::object::String<'_>>(URI)?;
                let uri = String::from_utf8_lossy(uri.as_bytes()).trim().to_owned();
                (!uri.is_empty()).then_some(Action::Open(uri))
            }
            b"GoToR" | b"Launch" => {
                let file = match action.get::<Object<'_>>(F)? {
                    Object::String(s) => decode_text(s.as_bytes()),
                    Object::Dict(spec) => decode_text(
                        spec.get::<hayro_interpret::hayro_syntax::object::String<'_>>(b"UF")
                            .or_else(|| spec.get(F))?
                            .as_bytes(),
                    ),
                    _ => return None,
                };
                (!file.trim().is_empty()).then(|| Action::Open(file.trim().into()))
            }
            _ => None,
        }
    }

    /// An explicit destination array, a named one, or a dictionary holding
    /// one of those in `/D`.
    fn destination(&self, dest: Object<'a>) -> Option<Destination> {
        match dest {
            Object::Array(array) => self.explicit(&array),
            Object::Name(name) => self.named(name.as_ref()),
            Object::String(name) => self.named(name.as_bytes()),
            Object::Dict(dict) => match dict.get::<Object<'_>>(D)? {
                Object::Dict(_) => None,
                inner => self.destination(inner),
            },
            _ => None,
        }
    }

    fn named(&self, name: &[u8]) -> Option<Destination> {
        let catalog = self.catalog.as_ref()?;
        let found = catalog
            .get::<Dict<'_>>(NAMES)
            .and_then(|names| names.get::<Dict<'_>>(DESTS))
            .and_then(|tree| lookup(&tree, name, 0, &mut FxHashSet::default()))
            .or_else(|| catalog.get::<Dict<'_>>(DESTS)?.get::<Object<'_>>(name))?;
        match found {
            Object::Array(array) => self.explicit(&array),
            Object::Dict(dict) => match dict.get::<Object<'_>>(D)? {
                Object::Array(array) => self.explicit(&array),
                _ => None,
            },
            _ => None,
        }
    }

    /// `[page /XYZ left top zoom]` and its kin, in displayed points.
    fn explicit(&self, array: &Array<'a>) -> Option<Destination> {
        let first = array.raw_iter().next()?;
        let page = match first.as_obj_ref() {
            Some(reference) => *self.pages.get(&reference.into())?,
            // Some writers give the page index itself.
            None => match array.iter::<Object<'_>>().next()? {
                Object::Number(n) => usize::try_from(n.as_i64()).ok()?,
                _ => return None,
            },
        };
        let p = self.pdf.pages().get(page)?;
        let mut rest = array.iter::<Object<'_>>().skip(1);
        let kind = match rest.next() {
            Some(Object::Name(name)) => name.as_ref().to_vec(),
            _ => return Some(Destination { page, point: None }),
        };
        let number = |o: Option<Object<'_>>| match o {
            Some(Object::Number(n)) => Some(n.as_f64()),
            _ => None,
        };
        // The coordinates it gives, in PDF space: x then y.
        let (xs, ys): (Vec<f64>, Vec<f64>) = match kind.as_slice() {
            b"XYZ" => {
                let left = number(rest.next());
                (
                    left.into_iter().collect(),
                    number(rest.next()).into_iter().collect(),
                )
            }
            b"FitH" | b"FitBH" => (vec![], number(rest.next()).into_iter().collect()),
            b"FitV" | b"FitBV" => (number(rest.next()).into_iter().collect(), vec![]),
            b"FitR" => {
                let [left, bottom, right, top] = [(); 4].map(|()| number(rest.next()));
                (
                    left.into_iter().chain(right).collect(),
                    bottom.into_iter().chain(top).collect(),
                )
            }
            _ => (vec![], vec![]),
        };
        // The displayed top left of what it gives, an axis it leaves out
        // spanning the page.
        let point = (!xs.is_empty() || !ys.is_empty()).then(|| {
            let crop = p.intersected_crop_box().to_kurbo();
            let span = |given: Vec<f64>, low: f64, high: f64| {
                if given.is_empty() {
                    vec![low, high]
                } else {
                    given
                }
            };
            let xs = span(xs, crop.x0, crop.x1);
            let ys = span(ys, crop.y0, crop.y1);
            let to_page: Affine = p.initial_transform(true).to_kurbo();
            let (w, h) = p.render_dimensions();
            let mut at = Point::new(f64::INFINITY, f64::INFINITY);
            for &x in &xs {
                for &y in &ys {
                    let corner = to_page * Point::new(x, y);
                    at = Point::new(at.x.min(corner.x), at.y.min(corner.y));
                }
            }
            Point::new(at.x.clamp(0., w.into()), at.y.clamp(0., h.into()))
        });
        Some(Destination {
            page,
            point: point.filter(|p| p.is_finite()),
        })
    }
}

/// Looks a key up in a name tree, visiting each node once.
fn lookup<'a>(
    node: &Dict<'a>,
    key: &[u8],
    depth: usize,
    seen: &mut FxHashSet<ObjectIdentifier>,
) -> Option<Object<'a>> {
    if depth > MAX_DEPTH || node.obj_id().is_some_and(|id| !seen.insert(id)) {
        return None;
    }
    if let Some(names) = node.get::<Array<'_>>(NAMES) {
        let mut items = names.iter::<Object<'_>>();
        while let (Some(name), Some(value)) = (items.next(), items.next()) {
            if let Object::String(name) = name
                && name.as_bytes() == key
            {
                return Some(value);
            }
        }
    }
    for kid in node.get::<Array<'_>>(KIDS)?.filter_iter::<Dict<'_>>() {
        if let Some(limits) = kid.get::<Array<'_>>(LIMITS) {
            let mut limits = limits.iter::<Object<'_>>();
            if let (Some(Object::String(low)), Some(Object::String(high))) =
                (limits.next(), limits.next())
                && (key < low.as_bytes() || key > high.as_bytes())
            {
                continue;
            }
        }
        if let Some(found) = lookup(&kid, key, depth + 1, seen) {
            return Some(found);
        }
    }
    None
}

/// A text string: UTF-16BE or UTF-8 with a byte order mark, otherwise
/// PDFDocEncoding.
fn decode_text(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xfe, 0xff]) {
        let units = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_be_bytes(c));
        char::decode_utf16(units)
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect()
    } else if let Some(rest) = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        String::from_utf8_lossy(rest).into_owned()
    } else {
        const LOW: [char; 8] = ['˘', 'ˇ', 'ˆ', '˙', '˝', '˛', '˚', '˜'];
        const HIGH: [char; 32] = [
            '•', '†', '‡', '…', '—', '–', 'ƒ', '⁄', '‹', '›', '−', '‰', '„', '“', '”', '‘', '’',
            '‚', '™', 'ﬁ', 'ﬂ', 'Ł', 'Œ', 'Š', 'Ÿ', 'Ž', 'ı', 'ł', 'œ', 'š', 'ž', '\u{fffd}',
        ];
        bytes
            .iter()
            .map(|&b| match b {
                0x18..=0x1f => LOW[usize::from(b - 0x18)],
                0x80..=0x9f => HIGH[usize::from(b - 0x80)],
                0xa0 => '€',
                _ => char::from(b),
            })
            .filter(|c| !c.is_control() || *c == ' ')
            .collect()
    }
}
