//! What every document format gives libfeuillet's renderers.
//!
//! A document is a list of fixed-size pages, whatever its format. A [`Source`]
//! is one opened file laid out into such pages. For each page it gives a
//! [`DisplayList`] to draw, a [`TextLayer`] to select and search, and the
//! page's [`Link`]s; for the whole document an outline, and a way to turn a
//! spot on a page into a [`Location`] that survives a new layout.
//!
//! DjVu, EPUB and Markdown implement [`Source`]. PDF does not: its pages can
//! need compositing a display list doesn't express, so libfeuillet's
//! `Document` keeps drawing them through hayro and answers the same questions
//! itself.
//!
//! # Coordinates
//!
//! Everything on a page is in points (1/72 inch) from the page's top left
//! corner as displayed, x to the right and y down: the space of
//! `Document::page_size`, of the text layer's bounds and of the annotation
//! layer.
//!
//! # Threads
//!
//! Everything here is `Send + Sync`. A [`Source`] and a [`Raster`] are called
//! from any thread, several at once; whatever they cache they lock themselves.

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub use peniko;
pub use peniko::kurbo;
use peniko::kurbo::{Affine, BezPath, Point, Rect, Size, Stroke};
use peniko::{Color, Fill, FontData};

/// The format of an opened document. The numbers are `FeuilletFormat`'s in
/// `feuillet.h`, where 0 asks to detect the format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum Format {
    Pdf = 1,
    Djvu = 2,
    Epub = 3,
    Markdown = 4,
}

impl Format {
    /// The format the first bytes of a file announce, if any. `%PDF-` within
    /// the first 1024 bytes is a PDF, `AT&TFORM` at the start a DjVu file,
    /// and a zip local file header (`PK\x03\x04`) at the start an EPUB (whose
    /// front end then checks it is one). Markdown has no signature: the host
    /// names it, from the file's extension.
    pub fn detect(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(b"AT&TFORM") {
            Some(Self::Djvu)
        } else if bytes.starts_with(b"PK\x03\x04") {
            Some(Self::Epub)
        } else if bytes[..bytes.len().min(1024)]
            .windows(5)
            .any(|window| window == b"%PDF-")
        {
            Some(Self::Pdf)
        } else {
            None
        }
    }

    /// Whether the format has no pages of its own and is laid out into them
    /// (EPUB, Markdown), so [`LayoutOptions`] apply.
    pub fn reflows(self) -> bool {
        matches!(self, Self::Epub | Self::Markdown)
    }
}

/// Why a file didn't open.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum OpenError {
    /// The format wasn't recognised, this build leaves it out (its cargo
    /// feature is off), or the file uses a feature of its format that isn't
    /// read yet, such as an indirect (multi-file) DjVu document. The text
    /// says which, for logs; hosts say the file isn't supported.
    #[error("this kind of file isn't supported: {0}")]
    Unsupported(String),
    /// A PDF that needs a password, and the one given was missing or wrong.
    #[error("a password is required")]
    Password,
    /// An EPUB whose content is encrypted (DRM). Never decrypted.
    #[error("this book is protected by DRM and can't be opened")]
    Protected,
    /// A fixed-layout EPUB with pages that aren't a single image.
    #[error("fixed-layout books with text pages aren't supported yet")]
    FixedLayout,
    /// The file is damaged or isn't what it claims to be. The text says what
    /// was wrong, for logs; it isn't shown to people.
    #[error("the file is damaged: {0}")]
    Damaged(String),
}

/// One opened document laid out into pages. Immutable: a page's size, drawing
/// and text never change, so they can be cached by page index for as long as
/// the source lives. A reflowed document with other [`LayoutOptions`] is
/// another source, from [`Source::relaid`].
///
/// Page indices start at zero and must be below [`Source::page_count`]; a
/// method given a larger one may panic.
pub trait Source: Send + Sync {
    fn format(&self) -> Format;

    /// At least one: a file with no pages fails to open with
    /// [`OpenError::Damaged`]. An empty EPUB or Markdown file is one blank
    /// page.
    fn page_count(&self) -> usize;

    /// The page's size in points, as displayed. Both sides are finite and
    /// greater than zero.
    fn page_size(&self, page: usize) -> Size;

    /// What the page draws. Called when a renderer first needs the page and
    /// again after it dropped it, so it should cost about one page's work
    /// (decoding a page's chunk headers, placing one page's lines) and never
    /// decode pixels: those wait in a [`Raster`] until they are drawn.
    fn drawing(&self, page: usize) -> DisplayList;

    /// The page's text for selection, search and copying.
    fn text(&self, page: usize) -> TextLayer;

    /// The page's links, front to back being last to first: where two
    /// overlap, a host takes the later one.
    fn links(&self, page: usize) -> Vec<Link>;

    /// The table of contents, top level first, in reading order. Its
    /// destinations hold for this layout only.
    fn outline(&self) -> Vec<OutlineEntry>;

    /// The location of what is shown `y` points down a page: the first
    /// content starting at or below `y`, or the page's last content if there
    /// is none below. `y` outside the page is clamped. A fixed-page format
    /// returns [`Location::on_page`].
    fn locate(&self, page: usize, y: f64) -> Location;

    /// Where a location is in this layout: its page, and the top left of the
    /// line or block that holds it as the point. Never fails: a location past
    /// the end resolves to the end of the last page, and one inside removed
    /// content to what now follows it. A fixed-page format returns
    /// [`Location::page_position`].
    fn resolve(&self, location: Location) -> Destination;

    /// The options the pages were laid out with, [normalized], or `None` if
    /// the pages are the file's own (PDF, DjVu, a fixed-layout EPUB).
    ///
    /// [normalized]: LayoutOptions::normalized
    fn layout(&self) -> Option<LayoutOptions> {
        None
    }

    /// The same document laid out with other options, sharing everything
    /// parsed with this one. `None` exactly when [`Source::layout`] is.
    /// Locations from one resolve in the other; page indices, destinations
    /// and text offsets don't carry over.
    fn relaid(&self, _options: &LayoutOptions) -> Option<Arc<dyn Source>> {
        None
    }

    /// As [`Source::relaid`], but gives up with `None` once `stop` is set.
    fn relaid_unless(&self, options: &LayoutOptions, stop: &AtomicBool) -> Option<Arc<dyn Source>> {
        let source = self.relaid(options);
        source.filter(|_| !stop.load(Ordering::Relaxed))
    }

    /// As [`Source::relaid`], but only the text around `near`: at least
    /// `above` points of its section before it and `below` points from it on,
    /// into the next sections. The rest has no pages, and there is no table
    /// of contents. Fast enough to follow a changing text size, and laid out
    /// as in the whole document.
    fn relaid_near(
        &self,
        options: &LayoutOptions,
        _near: Location,
        _above: f64,
        _below: f64,
    ) -> Option<Arc<dyn Source>> {
        self.relaid(options)
    }

    /// What the page draws in front of its backgrounds and borders, which
    /// [`Source::parts`] has.
    fn ink(&self, page: usize) -> DisplayList {
        self.drawing(page)
    }

    /// The parts of a page that a new layout moves, back to front, to
    /// animate from one layout to the next. Empty for pages that aren't laid
    /// out here.
    fn parts(&self, _page: usize) -> Vec<Part> {
        Vec::new()
    }
}

/// A part of a page that moves as a whole between layouts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Part {
    /// The same for the same content in every layout. Almost always unique.
    pub key: PartKey,
    /// In points from the page's top left.
    pub bounds: Rect,
    pub kind: PartKind,
}

/// Opaque; its numbers are a section and a place in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PartKey {
    pub section: u32,
    pub place: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PartKind {
    /// A word, picture, formula or list marker: `bounds` of [`Source::ink`].
    Ink,
    /// A background and the borders inside its bounds: top, right, bottom,
    /// left.
    Box {
        background: Option<Color>,
        borders: [(f64, Color); 4],
    },
}

/// A position in a document's content that survives a new layout, a restart
/// and, for Markdown, an edit of the file ([`Location::carried`]). Hosts
/// store the two numbers and hand them back; they mean:
///
/// - Fixed pages (PDF, DjVu, fixed-layout EPUB): `section` is the page index
///   and `offset` how far down the page, in 65536ths of its height.
/// - EPUB: `section` is the index of the spine item among those laid out
///   (`feuillet_flow::Content::section`), and `offset` a byte offset into
///   that item's XHTML as UTF-8 text: the file's own bytes when it is UTF-8
///   (the usual case), its decoded text when it is UTF-16.
/// - Markdown: `section` is 0 and `offset` a byte offset into the file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Location {
    pub section: u32,
    pub offset: u32,
}

impl Location {
    /// A fixed-page format's location for `y` points down a page `height`
    /// points tall.
    pub fn on_page(page: usize, y: f64, height: f64) -> Self {
        let fraction = if height > 0. && y.is_finite() {
            (y / height).clamp(0., 1.)
        } else {
            0.
        };
        Self {
            section: page.min(u32::MAX as usize) as u32,
            offset: ((fraction * 65536.).round() as u32).min(65535),
        }
    }

    /// A fixed-page format's destination for a location, given its page
    /// count (at least one) and each page's size: the page, clamped to the
    /// last, and the point at its left edge that far down.
    pub fn page_position(self, page_count: usize, size: impl Fn(usize) -> Size) -> Destination {
        let page = (self.section as usize).min(page_count.saturating_sub(1));
        let down = if page == self.section as usize {
            f64::from(self.offset.min(65535)) / 65536.
        } else {
            1.
        };
        Destination {
            page,
            point: Some(Point::new(0., down * size(page).height)),
        }
    }

    /// The location in an edited file of what this one pointed at in the old
    /// file, for a format whose offsets are into the file itself (Markdown).
    /// Bytes the two files share at the start and at the end didn't move
    /// relative to their end of the file; a location in the changed middle
    /// goes to where the change starts.
    pub fn carried(self, old: &[u8], new: &[u8]) -> Self {
        let at = self.offset as usize;
        let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
        if at < prefix {
            return self;
        }
        let rest = old.len().min(new.len()) - prefix;
        let suffix = old
            .iter()
            .rev()
            .zip(new.iter().rev())
            .take(rest)
            .take_while(|(a, b)| a == b)
            .count();
        let offset = if at >= old.len() - suffix {
            new.len() - (old.len().max(at) - at)
        } else {
            prefix
        };
        Self {
            section: self.section,
            offset: offset.min(u32::MAX as usize) as u32,
        }
    }
}

/// How a format without pages of its own is laid out into them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayoutOptions {
    /// The size of every page, in points.
    pub page: Size,
    /// The empty border inside each page edge, in points.
    pub margins: Margins,
    /// The size in points at which the document's normal text (CSS `medium`,
    /// 16px) is set. Every length in the document scales with it, so 16 CSS
    /// pixels are always this many points: 12 is the CSS standard of 0.75
    /// points to the pixel.
    pub font_size: f64,
    /// Lays each reflowed section out as one unbroken column, still cut
    /// into pages of about the page's height so that drawing, text and
    /// places work as for any page. Each page is exactly as tall as its
    /// share of the column, with the top margin only on a section's first
    /// page and the bottom margin only on its last, so pages stacked with
    /// no gap read as the column itself; forced page breaks don't cut it.
    /// Pages of a section then differ in height. Fixed-layout pages don't
    /// change.
    pub continuous: bool,
    /// A page begins with the line or block holding this location, wherever
    /// the pages before it end, so a new layout can keep what a reader sees
    /// at the top of a page there. Ignored by a continuous layout.
    pub start: Option<Location>,
}

/// See [`LayoutOptions::margins`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Margins {
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
    pub left: f64,
}

impl LayoutOptions {
    pub const MIN_FONT_SIZE: f64 = 6.;
    pub const MAX_FONT_SIZE: f64 = 48.;
    /// The shortest and longest page side, in points.
    pub const MIN_SIDE: f64 = 144.;
    pub const MAX_SIDE: f64 = 14400.;

    /// The options actually used for a layout: a page side or font size that
    /// isn't a positive finite number becomes the default's, the rest is
    /// clamped to the limits above, and each margin that isn't a finite
    /// number of at least zero becomes the default's and is then cut to a
    /// third of its page side, so text always has room. Two option sets with
    /// equal normalized forms give identical pages.
    pub fn normalized(self) -> Self {
        let default = Self::default();
        let positive = |value: f64, fallback: f64, min: f64, max: f64| {
            if value.is_finite() && value > 0. {
                value.clamp(min, max)
            } else {
                fallback
            }
        };
        let width = positive(
            self.page.width,
            default.page.width,
            Self::MIN_SIDE,
            Self::MAX_SIDE,
        );
        let height = positive(
            self.page.height,
            default.page.height,
            Self::MIN_SIDE,
            Self::MAX_SIDE,
        );
        let margin = |value: f64, fallback: f64, side: f64| {
            let value = if value.is_finite() && value >= 0. {
                value
            } else {
                fallback
            };
            value.min(side / 3.)
        };
        Self {
            page: Size::new(width, height),
            margins: Margins {
                top: margin(self.margins.top, default.margins.top, height),
                right: margin(self.margins.right, default.margins.right, width),
                bottom: margin(self.margins.bottom, default.margins.bottom, height),
                left: margin(self.margins.left, default.margins.left, width),
            },
            font_size: positive(
                self.font_size,
                default.font_size,
                Self::MIN_FONT_SIZE,
                Self::MAX_FONT_SIZE,
            ),
            continuous: self.continuous,
            start: self.start,
        }
    }
}

impl Default for LayoutOptions {
    /// US Letter with 12 point text in a 432 point column, about 72
    /// characters to the line. Hosts pass the system's paper size instead
    /// (A4 is 595.276 by 841.89).
    fn default() -> Self {
        Self {
            page: Size::new(612., 792.),
            margins: Margins {
                top: 72.,
                right: 90.,
                bottom: 72.,
                left: 90.,
            },
            font_size: 12.,
            continuous: false,
            start: None,
        }
    }
}

/// The scheme of an absolute URL (`https`, `mailto`), if it has one. A drive
/// letter counts as one.
pub fn scheme(href: &str) -> Option<&str> {
    let (scheme, _) = href.split_once(':')?;
    let mut chars = scheme.chars();
    (chars.next()?.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
    .then_some(scheme)
}

/// Files a document refers to by path and doesn't contain: a Markdown file's
/// local images. The host reads them (from the folder of the file it opened,
/// or over the network for a web host).
pub trait Resources {
    /// The bytes of the file at `path`, or `None` if there is none or it may
    /// not be read. `path` is as the document wrote it after percent-decoding
    /// and without a query or fragment, relative to the document's own
    /// location, such as `images/plot.png` or `../logo.svg`. Never called
    /// with a path that has a scheme (`https:`, `data:`), starts with `/` or
    /// `\`, or names a drive: those aren't fetched. Called only while the
    /// document is being opened, on the opening thread, once for each
    /// distinct path in the order the document first uses them.
    fn read(&self, path: &str) -> Option<Vec<u8>>;
}

/// What a page draws: its operations in paint order, each drawn over the ones
/// before it with ordinary alpha blending, on paper the renderer has already
/// painted white. The renderer clips to the page; a list needn't.
///
/// A list is plain data and independent of zoom: the renderer draws it at any
/// scale, fits upright text to the pixel grid itself, and asks each
/// [`Raster`] for the resolution it needs.
#[derive(Clone, Default)]
pub struct DisplayList {
    pub ops: Vec<Op>,
}

/// One drawing operation. Colors are sRGB and may be translucent.
#[derive(Clone)]
pub enum Op {
    /// Glyphs of one font at one size and color.
    Glyphs(Box<GlyphRun>),
    /// A filled axis-aligned rectangle: a background, a rule, a border side,
    /// an underline. The same as a filled [`Op::Path`], and cheaper.
    Rect {
        rect: Rect,
        color: Color,
    },
    /// A filled or stroked path.
    Path(Box<PathOp>),
    /// A picture.
    Image(ImageOp),
    /// Until the matching [`Op::PopClip`], draw only inside this rectangle
    /// and every enclosing clip. Each push has a pop after it in the same
    /// list.
    PushClip(Rect),
    PopClip,
}

/// A run of glyphs from one font program.
///
/// The glyph with outline point `(u, v)` in font units (y up), placed at
/// `(x, y)`, is drawn at
/// `transform * (x + (u + skew * v) * size / upem, y - v * size / upem)`,
/// where `upem` is the font's units per em.
#[derive(Clone)]
pub struct GlyphRun {
    /// The font file and the face's index in it. Runs of the same face share
    /// one blob, whose id renderers key their outline caches by. It is a
    /// plain OpenType or TrueType font (`glyf`, `CFF` or `CFF2` outlines),
    /// not WOFF. Bitmap and color glyphs are not drawn in this version: a
    /// glyph without an outline draws nothing.
    pub font: FontData,
    /// The em size, in the units `transform` maps to points: the font size
    /// in points when `transform` only translates.
    pub size: f32,
    /// The variable font instance as normalized coordinates (2.14 fixed
    /// point) in the font's axis order, as parley reports them; empty for
    /// the default instance.
    pub coords: Vec<i16>,
    /// The tangent of a synthetic slant, when the family has no italic
    /// face: 0 for none, about 0.25 otherwise. Synthetic bold can't be
    /// asked for: lay text out with the nearest real weight.
    pub skew: f32,
    /// From run space, in which the glyphs are placed (y down), to the
    /// page. A translation for ordinary horizontal text, which is the only
    /// text the renderer fits to the pixel grid.
    pub transform: Affine,
    pub color: Color,
    pub glyphs: Vec<RunGlyph>,
}

/// A glyph id in the run's font, and its origin on the baseline in run space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RunGlyph {
    pub id: u32,
    pub x: f32,
    pub y: f32,
}

/// See [`Op::Path`]. `path` is in its own space, which `transform` takes to
/// the page; a stroke's width and dashes are measured in the path's space
/// too.
#[derive(Clone)]
pub struct PathOp {
    pub path: BezPath,
    pub transform: Affine,
    pub color: Color,
    pub paint: PathPaint,
}

#[derive(Clone)]
pub enum PathPaint {
    Fill(Fill),
    Stroke(Stroke),
}

/// A picture drawn from a [`Raster`]. `transform` takes the raster's pixel
/// space (one unit a full-resolution pixel, origin at the top left of the
/// top left pixel, y down) to the page, so an image `w` by `h` pixels shown
/// in the rectangle `r` has the transform
/// `translate(r.origin()) * scale_non_uniform(r.width() / w, r.height() / h)`.
#[derive(Clone)]
pub struct ImageOp {
    pub raster: Arc<dyn Raster>,
    pub transform: Affine,
}

/// A rectangle of whole pixels: `x` and `y` of its top left pixel, and its
/// size.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PixelRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Pixels that are decoded when they are drawn, for the part of the picture
/// and at the resolution the renderer needs: a DjVu page's layers, or an
/// image in a book.
///
/// The raster owns its decoding caches (decoded coefficients, a decoded
/// JPEG) and bounds their memory itself. Renderers keep only the pixels of
/// what they are showing, and key them by [`Raster::key`].
///
/// A source bounds the size of the rasters it hands out: one whose decoder
/// can't reduce ([`Raster::max_reduction`] of 1) is decoded at full
/// resolution even for a thumbnail. libfeuillet's own sources stop at 2^25
/// pixels or decode reduced.
pub trait Raster: Send + Sync {
    /// The picture's full-resolution size in pixels, both at least one.
    /// Known without decoding pixels.
    fn size(&self) -> (u32, u32);

    /// Identifies the pixels: two rasters with the same key give the same
    /// pixels for the same request for as long as the process runs. A hash
    /// of the encoded bytes, or of a per-document random id with the page
    /// and layer.
    fn key(&self) -> u128;

    /// The largest `reduction` [`Raster::render`] takes: 1 if the decoder
    /// can only produce full resolution, otherwise a power of two up to 8
    /// that it reaches without decoding full resolution first (IW44 skips
    /// wavelet levels). The renderer scales the rest of the way itself.
    fn max_reduction(&self) -> u32 {
        1
    }

    /// Decodes `region` of the picture at 1/`reduction` of full resolution
    /// into `out`, replacing its contents, and returns the size written; or
    /// `None` if the pixels can't be decoded, which leaves that part of the
    /// page as it was.
    ///
    /// `reduction` is a power of two no greater than [`Raster::max_reduction`].
    /// `region` is in full-resolution pixels, not empty, inside the picture,
    /// with `x` and `y` multiples of `reduction`. The result is
    /// `region.width.div_ceil(reduction)` by
    /// `region.height.div_ceil(reduction)` pixels; output pixel `(i, j)` is
    /// the average of the source pixels from
    /// `(region.x + i * reduction, region.y + j * reduction)` up to
    /// `reduction` further each way, as far as the region goes.
    ///
    /// `out` holds RGBA, 8 bits each, alpha not premultiplied, sRGB, rows
    /// from the top with no padding: four bytes per pixel.
    fn render(&self, region: PixelRect, reduction: u32, out: &mut Vec<u8>) -> Option<(u32, u32)>;
}

/// A page's text.
///
/// Lines are in reading order where the format knows it (EPUB, Markdown,
/// DjVu), otherwise in drawing order (PDF). A line's text has no line break
/// in it; hosts join lines with one. The offsets hosts keep into that joined
/// text hold only as long as the page does: not across layouts.
#[derive(Debug, Default)]
pub struct TextLayer {
    pub lines: Vec<TextLine>,
    /// Fraction of the page covered by image bounding boxes, capped at one.
    /// Overlap is counted twice. Clipping paths and transparency are ignored.
    /// A DjVu page with a background or foreground image reports one.
    pub image_fraction: f64,
}

/// One line of text as displayed, including invisible text such as OCR.
#[derive(Debug)]
pub struct TextLine {
    /// Never empty, without a line break, and with exactly one space between
    /// words where the page shows a gap, whatever the source had there.
    pub text: String,
    /// In text order, with ascending, non-overlapping byte ranges. Never
    /// empty. Spaces between words are present only in the string.
    pub glyphs: Vec<TextGlyph>,
    /// Approximate typographic bounds in points from the page's top left:
    /// the union of the glyphs'.
    pub bounds: Rect,
}

/// The smallest piece of a line that selects as a whole: a glyph (a ligature
/// can stand for several characters), a word where a DjVu file locates only
/// words, or a whole formula, whose text is its LaTeX source.
#[derive(Debug)]
pub struct TextGlyph {
    /// Half-open UTF-8 byte range in the containing line's text, on
    /// character boundaries and not empty.
    pub bytes: Range<usize>,
    /// Approximate typographic bounds in points from the page's top left:
    /// for text laid out here, the advance wide and from ascent to descent,
    /// so neighbours on a line touch and share a top and bottom.
    pub bounds: Rect,
}

/// A place in one layout of a document: a page, and optionally a point on it
/// in points from its top left. Without a point it means the top of the page.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Destination {
    pub page: usize,
    pub point: Option<Point>,
}

/// An area of a page that goes somewhere when clicked.
#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    /// In points from the page's top left, inside the page. A link that
    /// wraps over several lines is one `Link` per line.
    pub rect: Rect,
    pub action: Action,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// Jump within the document.
    GoTo(Destination),
    /// Something outside the document, exactly as the document wrote it: a
    /// URL with a scheme, or a path relative to the document (a Markdown
    /// link to a sibling file). The host decides what it opens; libfeuillet
    /// never fetches it.
    Open(String),
}

/// An entry of the table of contents.
#[derive(Clone, Debug, PartialEq)]
pub struct OutlineEntry {
    /// Trimmed and not empty.
    pub title: String,
    /// Where it leads, or `None` for a heading that only groups its
    /// children or whose target is missing.
    pub destination: Option<Destination>,
    pub children: Vec<OutlineEntry>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_formats_by_signature() {
        assert_eq!(Format::detect(b"%PDF-1.7\n"), Some(Format::Pdf));
        assert_eq!(Format::detect(b"\n\n junk %PDF-1.4"), Some(Format::Pdf));
        assert_eq!(
            Format::detect(b"AT&TFORM\0\0\0\x10DJVU"),
            Some(Format::Djvu)
        );
        assert_eq!(Format::detect(b"PK\x03\x04\x0a\0"), Some(Format::Epub));
        assert_eq!(Format::detect(b"# Title\n"), None);
        assert_eq!(Format::detect(b""), None);
    }

    #[test]
    fn page_locations_round_trip() {
        let size = |_| Size::new(600., 800.);
        let location = Location::on_page(3, 200., 800.);
        assert_eq!(
            location,
            Location {
                section: 3,
                offset: 16384
            }
        );
        let there = location.page_position(10, size);
        assert_eq!(there.page, 3);
        assert_eq!(there.point, Some(Point::new(0., 200.)));
        // Past the last page: the end of the last page.
        let end = location.page_position(2, size);
        assert_eq!((end.page, end.point), (1, Some(Point::new(0., 800.))));
        assert_eq!(Location::on_page(0, 900., 800.).offset, 65535);
        assert_eq!(Location::on_page(0, f64::NAN, 800.).offset, 0);
    }

    #[test]
    fn locations_follow_an_edit() {
        let at = |offset| Location { section: 0, offset };
        let old = b"# One\n\nalpha\n\n# Two\n\nbeta\n";
        let new = b"# One\n\nalpha and more\n\n# Two\n\nbeta\n";
        // Before the edit: unmoved. After it: shifted by what was added.
        assert_eq!(at(2).carried(old, new), at(2));
        assert_eq!(at(14).carried(old, new), at(23));
        assert_eq!(at(23).carried(old, new), at(32));
        // The reverse edit shifts back, and a place inside what was removed
        // goes to where the removal starts.
        assert_eq!(at(23).carried(new, old), at(14));
        assert_eq!(at(15).carried(new, old), at(12));
        // Unchanged files, and offsets past the end.
        assert_eq!(at(7).carried(old, old), at(7));
        assert_eq!(at(999).carried(old, new), at(new.len() as u32));
        assert_eq!(at(3).carried(b"abcdef", b""), at(0));
    }

    #[test]
    fn layout_options_normalize() {
        let default = LayoutOptions::default();
        assert_eq!(default.normalized(), default);
        let odd = LayoutOptions {
            page: Size::new(f64::NAN, 100.),
            margins: Margins {
                top: -1.,
                right: 1000.,
                bottom: 0.,
                left: f64::INFINITY,
            },
            font_size: 500.,
            continuous: true,
            start: None,
        }
        .normalized();
        assert_eq!(odd.page, Size::new(612., 144.));
        assert_eq!(odd.margins.top, 48.);
        assert_eq!(odd.margins.right, 204.);
        assert_eq!(odd.margins.bottom, 0.);
        assert_eq!(odd.margins.left, 90.);
        assert_eq!(odd.font_size, 48.);
        assert!(odd.continuous);
    }
}
