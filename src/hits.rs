//! Hit-testing apart from the document, so it never waits on a render.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, OnceLock};

use hayro_edit::{Annotation, Found, Kind, flags};
use hayro_interpret::hayro_syntax::{Pdf, object::ObjectIdentifier};
use vello::kurbo::{Affine, Point};

/// What a [`Document`](crate::Document) displays at one moment, for
/// hit-testing: the highlight, underline, strike-out, ink and note
/// annotations on each page, without those flagged hidden and those without
/// an appearance the renderer draws. Pages the displayed layer leaves alone
/// show the opened file's (parsed lazily on first query per page); pages it
/// edits show what the displayed PDF, once verified, reads back there.
/// Annotations more than one page lists are never offered. It is immutable and
/// holds its own references to the data it shares with the document, so it
/// borrows nothing: it is cheap to make after each [`Document::set_layer`],
/// keeps showing what it was made from after later layers and after the
/// document is dropped, and can be queried from any thread while the document
/// renders. After a later [`Document::set_layer`], even one that clears the
/// layer, its [`Hit::edit`] indices still point into the edits of the layer it
/// captured.
///
/// [`Document::set_layer`]: crate::Document::set_layer
#[derive(Clone)]
pub struct HitTester {
    /// Opened PDF for lazy per-page annotation parsing, or `None` for non-PDFs.
    pub(crate) source: Option<Arc<Pdf>>,
    /// Each page's transform from user space to displayed points from its
    /// top left, and how much it scales lengths.
    pub(crate) spaces: Arc<[(Affine, f64)]>,
    /// Each page's annotations in the opened file, in user space, parsed on
    /// first use and shared with the document and other hit testers.
    pub(crate) found: Arc<[OnceLock<Arc<[Found]>>]>,
    /// Annotations more than one page lists, computed once on first use.
    pub(crate) shared: Arc<OnceLock<BTreeSet<ObjectIdentifier>>>,
    /// What each page the displayed layer edits shows, in user space.
    pub(crate) edited: Arc<BTreeMap<usize, Arc<[Shown]>>>,
}

impl fmt::Debug for HitTester {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HitTester")
            .field("pages", &self.spaces.len())
            .field("edited", &self.edited)
            .finish()
    }
}

/// An annotation a page displays, in drawing order.
#[derive(Clone, Debug)]
pub(crate) struct Shown {
    /// The file's annotation object, unless an edit added it.
    pub(crate) object: Option<ObjectIdentifier>,
    /// The add or replacement that wrote it, if one did.
    pub(crate) edit: Option<usize>,
    pub(crate) annotation: Annotation,
    /// Whether the renderer draws it.
    pub(crate) drawn: bool,
}

/// A displayed annotation near a point, from [`HitTester::hits`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hit {
    /// The file's annotation object, for an annotation the opened file has,
    /// replaced or not. `None` for an added one.
    pub object: Option<ObjectIdentifier>,
    /// The index, in the edits of the layer the tester was made from, of the
    /// add or replacement that shows it. `None` for an untouched file one.
    pub edit: Option<usize>,
    pub kind: Kind,
    /// How far the point is from what it draws, in page points; zero on it.
    pub distance: f64,
    /// Whether the point is inside the area it marks: a markup annotation's
    /// quads, such as the words under an underline, or a note's rectangle.
    /// Never for ink.
    pub inside: bool,
}

impl HitTester {
    /// The opened file's annotations on a page, in user space. One that more
    /// than one page lists is left out: the writer refuses to change it, so
    /// it's never offered for editing and only draws as part of the page.
    pub(crate) fn found(&self, page: usize) -> &[Found] {
        let (Some(source), Some(slot)) = (&self.source, self.found.get(page)) else {
            return &[];
        };
        slot.get_or_init(|| {
            let shared = self.shared.get_or_init(|| hayro_edit::shared(source));
            hayro_edit::annotations(&source.pages()[page])
                .into_iter()
                .filter(|f| !shared.contains(&f.object))
                .collect()
        })
    }

    /// Every displayed annotation within `reach` of `point` on a page, topmost
    /// first, with both in displayed page points from its top left. An
    /// invalid page has none.
    pub fn hits(&self, page: usize, point: Point, reach: f64) -> Vec<Hit> {
        let Some(&(to_page, scale)) = self.spaces.get(page) else {
            return Vec::new();
        };
        let at = to_page.inverse() * point;
        // (object, edit, annotation, whether it's drawn), in drawing order.
        let shown: Vec<_> = match self.edited.get(&page) {
            Some(shown) => shown
                .iter()
                .map(|s| (s.object, s.edit, &s.annotation, s.drawn))
                .collect(),
            None => self
                .found(page)
                .iter()
                .map(|f| (Some(f.object), None, &f.annotation, f.has_appearance))
                .collect(),
        };
        shown
            .into_iter()
            .rev()
            // What the renderer leaves out can't be hit either.
            .filter(|(.., a, drawn)| *drawn && a.flags & (flags::HIDDEN | flags::NO_VIEW) == 0)
            .filter_map(|(object, edit, a, _)| {
                let distance = a.distance(at) * scale;
                (distance <= reach).then(|| Hit {
                    object,
                    edit,
                    kind: a.kind,
                    distance,
                    inside: a.contains(at),
                })
            })
            .collect()
    }
}
