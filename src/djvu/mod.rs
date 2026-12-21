//! DjVu documents as a [`Source`], over the decoder crate.
//!
//! What this module does with the decoder:
//!
//! - **Open** reads the document directory and each page's `INFO` chunk, and
//!   nothing else. A page is `width * 72 / dpi` by `height * 72 / dpi`
//!   points, turned by the chunk's rotation. An indirect (multi-file)
//!   document is [`OpenError::Unsupported`]; a file with no pages is
//!   [`OpenError::Damaged`].
//! - **Drawing** a page is one [`ImageOp`] covering it, whose [`Raster`] is
//!   the page composited from its layers (background, then foreground
//!   through the mask) at the page's pixel size, with `max_reduction` 8.
//!   Making the list decodes nothing.
//! - **Pixels** are decoded in `Raster::render`: the mask and the wavelet
//!   coefficients of each layer once per page, kept in a cache shared by the
//!   document's pages that evicts least recently used pages above 256 MiB
//!   natively and 64 MiB in a browser, and always keeps the page being
//!   drawn. A layer in a codec the decoder lacks (`Smmr`, `BGjp`, `FGjp`) is
//!   left out of its page: without its mask or background the page shows
//!   what remains on white, and without its foreground colours the mask
//!   draws in black. The requested region is composited straight from those layers at
//!   the requested reduction, so a thumbnail never composites full
//!   resolution. A shared shape dictionary is decoded once and kept for the
//!   document's lifetime.
//! - **Text** comes from the page's text chunk: one [`TextLine`] per line
//!   zone in the file's order, with a [`TextGlyph`] for each character zone,
//!   or each word zone where the file has no characters, and a space between
//!   words. Zone rectangles are scaled to points. Text with no zones (kept
//!   only for search) is one line per line of the text, each one glyph
//!   covering the page. A page's text stops at 4 MiB. `image_fraction` is one
//!   for a page with a background or foreground image and zero for a page
//!   with only a mask.
//! - **Links** are the annotation chunk's map areas, by their bounding
//!   rectangles: a `#name` or `#number` URL is a jump to that page, anything
//!   else opens outside.
//! - **Outline** is the navigation chunk's bookmarks, resolved the same way.
//! - **Locations** are a fixed-page format's ([`Location::on_page`] and
//!   [`Location::page_position`]).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use feuillet_djvu as djvu;
use feuillet_page::kurbo::{Affine, Rect, Size};
use feuillet_page::{
    Action, Destination, DisplayList, Format, ImageOp, Link, Location, Op, OpenError, OutlineEntry,
    PixelRect, Raster, Source, TextGlyph, TextLayer, TextLine,
};

/// Decoded layers kept for a document's pages, in bytes.
#[cfg(not(target_arch = "wasm32"))]
const CACHE_BUDGET: usize = 256 << 20;
#[cfg(target_arch = "wasm32")]
const CACHE_BUDGET: usize = 64 << 20;

/// The most text a page gives: bytes, lines and glyphs. A dense printed page
/// has a few hundred lines and some thousands of characters.
const MAX_PAGE_TEXT: usize = 4 << 20;
const MAX_PAGE_LINES: usize = 20_000;
const MAX_PAGE_GLYPHS: usize = 200_000;

/// Opens a DjVu file.
pub(crate) fn open(bytes: Arc<[u8]>) -> Result<Arc<dyn Source>, OpenError> {
    Ok(Arc::new(Djvu::open(bytes)?))
}

struct Djvu {
    inner: Arc<Inner>,
}

struct Inner {
    doc: djvu::Document,
    /// Distinguishes this document's rasters from every other's in the process.
    id: u64,
    pages: Vec<PageMeta>,
    cache: Mutex<LayerCache>,
}

struct PageMeta {
    info: djvu::PageInfo,
    /// Display size in pixels.
    pixels: (u32, u32),
    size: Size,
    /// Whether the page has an image layer, read from its chunks the first
    /// time its text is asked for.
    has_image: OnceLock<bool>,
}

impl Djvu {
    fn open(bytes: Arc<[u8]>) -> Result<Self, OpenError> {
        let doc = djvu::Document::open(bytes).map_err(open_error)?;
        if doc.is_empty() {
            return Err(OpenError::Damaged("the document has no pages".into()));
        }
        let pages = (0..doc.page_count())
            .map(|index| {
                let page = doc.page(index).map_err(open_error)?;
                let info = page.info();
                let pixels = info.display_size();
                let scale = points_per_pixel(info);
                Ok(PageMeta {
                    info,
                    pixels,
                    size: Size::new(f64::from(pixels.0) * scale, f64::from(pixels.1) * scale),
                    has_image: OnceLock::new(),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Ok(Self {
            inner: Arc::new(Inner {
                doc,
                id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
                pages,
                cache: Mutex::new(LayerCache::default()),
            }),
        })
    }

    fn scale(&self, page: usize) -> f64 {
        points_per_pixel(self.inner.pages[page].info)
    }

    fn has_image(&self, page: usize) -> bool {
        *self.inner.pages[page].has_image.get_or_init(|| {
            self.inner
                .doc
                .page(page)
                .and_then(|page| page.chunk_ids())
                .is_ok_and(|ids| {
                    ids.iter().any(|id| {
                        matches!(
                            id,
                            b"BG44" | b"FG44" | b"PM44" | b"BM44" | b"BGjp" | b"FGjp"
                        )
                    })
                })
        })
    }

    fn rect(&self, page: usize, rect: djvu::Rect) -> Rect {
        let scale = self.scale(page);
        let x = f64::from(rect.x);
        let y = f64::from(rect.y);
        Rect::new(
            x * scale,
            y * scale,
            (x + f64::from(rect.width)) * scale,
            (y + f64::from(rect.height)) * scale,
        )
    }
}

fn open_error(error: djvu::Error) -> OpenError {
    match error {
        djvu::Error::UnsupportedIndirectDocument => OpenError::Unsupported(
            "indirect (multi-file) DjVu documents aren't supported yet".into(),
        ),
        other => OpenError::Damaged(other.to_string()),
    }
}

/// 72 / dpi, with the decoder's 300 dpi for a page that gives none.
fn points_per_pixel(info: djvu::PageInfo) -> f64 {
    72. / if info.dpi == 0 {
        300.
    } else {
        f64::from(info.dpi)
    }
}

impl Source for Djvu {
    fn format(&self) -> Format {
        Format::Djvu
    }

    fn page_count(&self) -> usize {
        self.inner.pages.len()
    }

    fn page_size(&self, page: usize) -> Size {
        self.inner.pages[page].size
    }

    fn drawing(&self, page: usize) -> DisplayList {
        let scale = self.scale(page);
        DisplayList {
            ops: vec![Op::Image(ImageOp {
                raster: Arc::new(PageRaster {
                    inner: self.inner.clone(),
                    page,
                }),
                transform: Affine::scale(scale),
            })],
        }
    }

    fn text(&self, page: usize) -> TextLayer {
        let image_fraction = if self.has_image(page) { 1. } else { 0. };
        let text = self
            .inner
            .doc
            .page(page)
            .and_then(|page| page.text())
            .ok()
            .flatten();
        let mut lines: Vec<TextLine> = Vec::new();
        let mut text_bytes = 0;
        let mut glyphs = 0;
        // Whether the page's limits are reached; the line that would pass one is left out.
        let full = std::cell::Cell::new(false);
        let mut push = |line: TextLine| {
            text_bytes += line.text.len();
            glyphs += line.glyphs.len();
            if text_bytes > MAX_PAGE_TEXT || glyphs > MAX_PAGE_GLYPHS {
                full.set(true);
            } else {
                lines.push(line);
                full.set(lines.len() == MAX_PAGE_LINES);
            }
        };
        match &text {
            Some(djvu::PageText {
                text,
                root: Some(root),
                ..
            }) => collect_lines(text, root, &mut |words| {
                if !full.get()
                    && let Some(line) = text_line(words, |rect| self.rect(page, rect))
                {
                    push(line);
                }
            }),
            // Hidden text with no zones: findable and copyable, placed on
            // the whole page.
            Some(djvu::PageText {
                text, root: None, ..
            }) => {
                let bounds = Rect::from_origin_size((0., 0.), self.page_size(page));
                for line in text.split(['\n', '\x0b', '\x1d', '\x1f']) {
                    if full.get() {
                        break;
                    }
                    let line = normalize(line);
                    if line.is_empty() {
                        continue;
                    }
                    push(TextLine {
                        glyphs: vec![TextGlyph {
                            bytes: 0..line.len(),
                            bounds,
                        }],
                        text: line,
                        bounds,
                    });
                }
            }
            None => {}
        }
        TextLayer {
            lines,
            image_fraction,
        }
    }

    fn links(&self, page: usize) -> Vec<Link> {
        let Ok(links) = self.inner.doc.page(page).and_then(|page| page.links()) else {
            return Vec::new();
        };
        let bounds = Rect::from_origin_size((0., 0.), self.page_size(page));
        links
            .into_iter()
            .filter_map(|link| {
                let action = if let Some(target) = link.page_index {
                    Action::GoTo(Destination {
                        page: target,
                        point: None,
                    })
                } else if link.url.is_empty() || link.url.starts_with('#') {
                    return None;
                } else {
                    Action::Open(link.url)
                };
                let rect = self.rect(page, area_bounds(&link.area)?).intersect(bounds);
                (rect.width() > 0. && rect.height() > 0.).then_some(Link { rect, action })
            })
            .collect()
    }

    fn outline(&self) -> Vec<OutlineEntry> {
        let items = self.inner.doc.outline().ok().flatten().unwrap_or_default();
        let mut entries = Vec::new();
        outline_entries(items, &mut entries);
        entries
    }

    fn locate(&self, page: usize, y: f64) -> Location {
        Location::on_page(page, y, self.page_size(page).height)
    }

    fn resolve(&self, location: Location) -> Destination {
        location.page_position(self.page_count(), |page| self.page_size(page))
    }
}

/// Bookmarks without a title give their place to their children.
fn outline_entries(items: Vec<djvu::OutlineItem>, out: &mut Vec<OutlineEntry>) {
    for item in items {
        let title = item.title.trim();
        if title.is_empty() {
            outline_entries(item.children, out);
            continue;
        }
        let mut children = Vec::new();
        outline_entries(item.children, &mut children);
        out.push(OutlineEntry {
            title: title.to_owned(),
            destination: item
                .page_index
                .map(|page| Destination { page, point: None }),
            children,
        });
    }
}

fn area_bounds(area: &djvu::LinkArea) -> Option<djvu::Rect> {
    match area {
        djvu::LinkArea::Rect(rect) | djvu::LinkArea::Oval(rect) | djvu::LinkArea::Text(rect) => {
            Some(*rect)
        }
        djvu::LinkArea::Poly(points) => {
            let (x0, x1) = points.iter().fold((i32::MAX, i32::MIN), |(lo, hi), p| {
                (lo.min(p.0), hi.max(p.0))
            });
            let (y0, y1) = points.iter().fold((i32::MAX, i32::MIN), |(lo, hi), p| {
                (lo.min(p.1), hi.max(p.1))
            });
            (x0 <= x1).then(|| djvu::Rect::new(x0, y0, x0.abs_diff(x1), y0.abs_diff(y1)))
        }
        // A line annotation is a drawing, not something to click.
        djvu::LinkArea::Line { .. } => None,
    }
}

/// A piece of a line that selects as a whole: its text, already trimmed,
/// and its box.
type Piece = (String, djvu::Rect);

/// A word of a line: its pieces, and whether a space comes before it.
struct Word {
    pieces: Vec<Piece>,
    spaced: bool,
}

/// Whether the reader sees a space between zones `a` and `b`: the text
/// between them has one, or their boxes stand apart by more than a third of
/// their size. Text in scripts written without spaces has neither.
fn separated(text: &str, a: &djvu::TextZone, b: &djvu::TextZone) -> bool {
    let between = text.get(a.text_range.end..b.text_range.start).unwrap_or("");
    if between.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return true;
    }
    let (a, b) = (a.rect, b.rect);
    let gap = |a0: i32, a_len: u32, b0: i32, b_len: u32| {
        let (a0, b0) = (i64::from(a0), i64::from(b0));
        (b0 - (a0 + i64::from(a_len))).max(a0 - (b0 + i64::from(b_len)))
    };
    let gap = gap(a.x, a.width, b.x, b.width).max(gap(a.y, a.height, b.y, b.height));
    let size = |r: djvu::Rect| i64::from(r.width.min(r.height));
    3 * gap > size(a).max(size(b))
}

/// Calls `emit` with the words of each line under `zone`, in file order. A
/// line is a line zone, or a zone above lines that has no lines in it.
fn collect_lines(text: &str, zone: &djvu::TextZone, emit: &mut impl FnMut(Vec<Word>)) {
    use djvu::TextZoneKind::{Char, Line, Word as WordZone};
    let holds_lines = zone
        .children
        .iter()
        .any(|child| !matches!(child.kind, WordZone | Char));
    if zone.kind != Line && holds_lines {
        for child in &zone.children {
            collect_lines(text, child, emit);
        }
        return;
    }
    let zone_text = |zone: &djvu::TextZone| text.get(zone.text_range.clone()).unwrap_or("");
    let mut words: Vec<Word> = Vec::new();
    match zone.kind {
        WordZone | Char => words.push(Word {
            pieces: pieces_of_word(zone, zone_text),
            spaced: false,
        }),
        _ if zone.children.is_empty() => {
            words.push(Word {
                pieces: vec![(normalize(zone_text(zone)), zone.rect)],
                spaced: false,
            });
        }
        _ => {
            // Character zones straight under the line: a blank one ends a word.
            let mut open = false;
            let mut blank = false;
            let mut prev: Option<&djvu::TextZone> = None;
            for child in &zone.children {
                let spaced = blank || prev.is_some_and(|prev| separated(text, prev, child));
                if child.kind == WordZone {
                    words.push(Word {
                        pieces: pieces_of_word(child, zone_text),
                        spaced,
                    });
                    open = false;
                    blank = false;
                } else {
                    let piece = normalize(zone_text(child));
                    if piece.is_empty() {
                        open = false;
                        blank = true;
                    } else if open && !spaced {
                        words.last_mut().unwrap().pieces.push((piece, child.rect));
                    } else {
                        words.push(Word {
                            pieces: vec![(piece, child.rect)],
                            spaced,
                        });
                        open = true;
                        blank = false;
                    }
                }
                prev = Some(child);
            }
        }
    }
    emit(words);
}

/// A word's characters, or the word as one piece where it has none.
fn pieces_of_word<'t>(
    word: &djvu::TextZone,
    text: impl Fn(&djvu::TextZone) -> &'t str,
) -> Vec<Piece> {
    let chars: Vec<Piece> = word
        .children
        .iter()
        .map(|char| (normalize(text(char)), char.rect))
        .filter(|(piece, _)| !piece.is_empty())
        .collect();
    if chars.is_empty() {
        vec![(normalize(text(word)), word.rect)]
    } else {
        chars
    }
}

/// Collapses whitespace and control characters (DjVu's zone separators
/// among them) to single spaces, and trims.
fn normalize(text: &str) -> String {
    text.split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn text_line(words: Vec<Word>, to_points: impl Fn(djvu::Rect) -> Rect) -> Option<TextLine> {
    let mut text = String::new();
    let mut glyphs = Vec::new();
    for Word { pieces, spaced } in words {
        let word: Vec<_> = pieces.into_iter().filter(|(t, _)| !t.is_empty()).collect();
        if word.is_empty() {
            continue;
        }
        if spaced && !text.is_empty() {
            text.push(' ');
        }
        for (piece, rect) in word {
            let start = text.len();
            text.push_str(&piece);
            glyphs.push(TextGlyph {
                bytes: start..text.len(),
                bounds: to_points(rect),
            });
        }
    }
    let bounds = glyphs
        .iter()
        .map(|glyph| glyph.bounds)
        .reduce(|a, b| a.union(b))?;
    Some(TextLine {
        text,
        glyphs,
        bounds,
    })
}

/// One page's pixels, decoded on demand through the document's layer cache.
struct PageRaster {
    inner: Arc<Inner>,
    page: usize,
}

impl Raster for PageRaster {
    fn size(&self) -> (u32, u32) {
        self.inner.pages[self.page].pixels
    }

    fn key(&self) -> u128 {
        u128::from(self.inner.id) << 64 | self.page as u128
    }

    fn max_reduction(&self) -> u32 {
        8
    }

    fn render(&self, region: PixelRect, reduction: u32, out: &mut Vec<u8>) -> Option<(u32, u32)> {
        let (width, height) = self.size();
        let valid = reduction.is_power_of_two()
            && reduction <= self.max_reduction()
            && region.width > 0
            && region.height > 0
            && region.x.is_multiple_of(reduction)
            && region.y.is_multiple_of(reduction)
            && region.x.checked_add(region.width)? <= width
            && region.y.checked_add(region.height)? <= height;
        if !valid {
            return None;
        }
        let layers = self.inner.layers(self.page)?;
        let reduced = djvu::RenderRegion::new(
            region.x / reduction,
            region.y / reduction,
            region.width.div_ceil(reduction),
            region.height.div_ceil(reduction),
        );
        out.clear();
        out.resize(reduced.width as usize * reduced.height as usize * 4, 255);
        layers.render_region(reduced, reduction, out).ok()?;
        Some((reduced.width, reduced.height))
    }
}

/// A page's decoded layers, or `None` once decoding failed.
type Slot = Arc<OnceLock<Option<Arc<djvu::PageLayers>>>>;

/// Decoded layers by page, least recently used first.
#[derive(Default)]
struct LayerCache {
    entries: Vec<(usize, Slot)>,
}

impl Inner {
    /// The page's layers, decoding them if no other render has. Renders of
    /// the same page wait for one decode instead of each doing their own.
    fn layers(&self, page: usize) -> Option<Arc<djvu::PageLayers>> {
        let slot = {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            let slot = match cache.entries.iter().position(|(p, _)| *p == page) {
                Some(at) => cache.entries.remove(at).1,
                None => Slot::default(),
            };
            cache.entries.push((page, slot.clone()));
            slot
        };
        let layers = slot
            .get_or_init(|| {
                let layers = self.doc.page(page).and_then(|page| page.decode_layers());
                layers.ok().map(Arc::new)
            })
            .clone();
        self.evict_to(CACHE_BUDGET);
        layers
    }

    /// Drops least recently used pages until the decoded ones fit `budget`
    /// bytes, keeping the most recent.
    fn evict_to(&self, budget: usize) {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let bytes = |slot: &Slot| {
            slot.get()
                .and_then(Option::as_ref)
                .map_or(0, |layers| layers.approx_memory_bytes())
        };
        // A page decoding meanwhile counts as it was when measured.
        let sizes: Vec<usize> = cache.entries.iter().map(|(_, slot)| bytes(slot)).collect();
        let mut total: usize = sizes.iter().sum();
        let mut evict = 0;
        while total > budget && evict + 1 < sizes.len() {
            total -= sizes[evict];
            evict += 1;
        }
        cache.entries.drain(..evict);
    }
}

#[cfg(test)]
mod tests;
