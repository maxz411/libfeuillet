//! The styled tree: what a front end (Markdown, EPUB) hands the layout.
//!
//! It is a box tree with every style already computed. The front end has run
//! its cascade, applied inheritance and resolved every font-relative unit, so
//! the layout never sees a selector, a stylesheet or an `em`. What the layout
//! does with it:
//!
//! - **Lengths** are CSS pixels. The layout multiplies every one by
//!   `LayoutOptions::font_size / 16` to get points, so the document scales as
//!   a whole with the text size. Front ends compute against a root font size
//!   of 16px and resolve `em`, `rem`, `ex`, `pt` and the other absolute units
//!   to pixels (1pt is 4/3 px).
//! - **Blocks and inlines.** An element is block-level or inline-level by its
//!   [`Display`]. A block whose children mix the two has each run of
//!   consecutive inline-level children (elements, text, breaks) laid out as
//!   one paragraph, as CSS wraps them in an anonymous block. A block-level
//!   element inside an inline one ends the paragraph, is laid out as a block,
//!   and the inline resumes after it.
//! - **Margins** of adjoining blocks collapse as in CSS: siblings, and a
//!   block with its first and last child when no padding or border is
//!   between them. Margins at the top of a page are dropped, except a
//!   section's first.
//! - **White space** in text is the source's. The layout collapses and wraps
//!   it by [`Style::white_space`]; front ends don't.
//! - **Pages.** Each section starts a new page. Lines are the unit of
//!   breaking: nothing is split inside a line, an image or a formula, and an
//!   image taller or wider than the page's text area is scaled down to fit
//!   it. Tables break between rows.
//!
//! Front ends leave out what isn't shown (`display: none`, scripts, comments)
//! and lower what this tree has no word for: floats and positioned boxes
//! become ordinary blocks in source order, `inline-block` becomes inline, and
//! flex, grid and multi-column containers become blocks of their children.

use std::ops::Range;
use std::sync::Arc;

/// One section: a Markdown file, or one EPUB spine item. Laying out
/// recurses through the tree, so a front end keeps it shallow (EPUB and
/// Markdown nest elements at most 64 deep, joining deeper content to the
/// element at that depth).
#[derive(Clone, Debug, Default)]
pub struct Section {
    /// The section's block-level content, as the children of an anonymous
    /// root block with [`Style::default`] and the page's text area as its
    /// width. Inline-level nodes here form paragraphs like anywhere else.
    pub nodes: Vec<Node>,
    /// `Some((width, height))` in CSS pixels for a fixed-layout EPUB page:
    /// the section is exactly one page of that size (kept in points at 0.75
    /// to the pixel, whatever the text size), with no margins, its content
    /// laid out in the full page and clipped to it. `None` for content that
    /// flows into pages of the layout's size.
    pub page: Option<(f32, f32)>,
}

#[derive(Clone, Debug)]
pub enum Node {
    Element(Element),
    Text(Text),
    /// A forced line break (`<br>`, a Markdown hard break) in the paragraph.
    Break,
}

/// A run of text in the style of the element that holds it.
#[derive(Clone, Debug)]
pub struct Text {
    /// As the source has it after decoding (entities, escapes), white space
    /// included.
    pub text: String,
    /// The bytes of the section's source this text came from, for
    /// [`Location`](feuillet_page::Location): a place `n` bytes into `text`
    /// is at offset `source.start + min(n, source.len())`. Sources are
    /// Markdown or XHTML files, where text and source agree byte for byte
    /// except at escapes and entities. An empty range marks text that isn't
    /// in the file (alt text, generated markers and titles): locations skip
    /// it.
    pub source: Range<u32>,
}

#[derive(Clone, Debug)]
pub struct Element {
    pub display: Display,
    /// Computed style. Front ends share one `Arc` among elements with equal
    /// styles.
    pub style: Arc<Style>,
    pub body: Body,
    /// The fragment that links address this element by: an HTML `id` (or
    /// `<a name>`), or a Markdown heading's slug or footnote label. Unique
    /// within its section.
    pub id: Option<Arc<str>>,
    /// Where a click on the element goes. Set on the element of an
    /// `<a href>`, inline or block; everything inside it is the link.
    pub link: Option<Target>,
    /// The offset in the section's source where the element starts (its
    /// opening tag, or the first byte of its Markdown), for locating an
    /// element that holds no text, such as an image.
    pub source: u32,
}

/// What an element holds.
#[derive(Clone, Debug)]
pub enum Body {
    Children(Vec<Node>),
    Image(Image),
    Math(Math),
}

/// How an element takes part in layout.
#[derive(Clone, Debug, PartialEq)]
pub enum Display {
    /// Stacks vertically and fills the width available, unless
    /// [`Style::width`] says otherwise.
    Block,
    /// Flows in a line. Its margins, borders and padding apply horizontally;
    /// its background and decorations are drawn behind and on each line box
    /// it covers. With [`Body::Image`] or [`Body::Math`] it is one
    /// unbreakable box on the baseline (see [`VerticalAlign`]).
    Inline,
    /// A block with a marker hung in the space to its start side: in its
    /// padding or margin, or the list's. The front end has already numbered
    /// it.
    ListItem(Marker),
    /// A table: its children are its [`Display::TableRow`]s, in order.
    /// Captions come before or after it as ordinary blocks, and row groups
    /// are flattened. Column widths follow CSS automatic table layout from
    /// the cells' minimum and maximum content widths, within
    /// [`Style::width`] or else the width available. With `collapse`,
    /// adjoining cell borders are drawn once (the wider wins, then the
    /// earlier cell's) and cells have no gap; without it each cell keeps its
    /// own borders with no spacing between them.
    Table { collapse: bool },
    /// A row: its children are its [`Display::TableCell`]s. A `header` row
    /// stays with the row after it at a page break.
    TableRow { header: bool },
    /// A cell spanning `columns` columns and `rows` rows, each at least one.
    /// Its content is laid out like a block's.
    TableCell { columns: u16, rows: u16 },
}

/// What a list item shows before its first line.
#[derive(Clone, Debug, PartialEq)]
pub enum Marker {
    None,
    Disc,
    Circle,
    Square,
    /// Finished text, such as `3.` or `iv.`, set in the item's style and
    /// right-aligned against the item's text.
    Text(Arc<str>),
    /// A task list checkbox, drawn as a box, checked or not. Not selectable.
    Task {
        checked: bool,
    },
}

/// A picture.
#[derive(Clone, Debug)]
pub struct Image {
    /// The key the layout passes to [`Content::resource`](crate::Content::resource)
    /// for the encoded file (JPEG, PNG, GIF or WebP). The front end chooses
    /// it: an EPUB manifest path, or a Markdown image's path as written.
    pub source: Arc<str>,
    /// Shown in place of an image that is missing or can't be decoded, in
    /// the element's style, and given as the image's selectable text.
    pub alt: String,
    // The displayed size comes from the element's `Style::width` and
    // `Style::height`: with both `Auto` the image is its natural size at one
    // CSS pixel per image pixel, with one given the other follows the aspect
    // ratio, and in every case it shrinks to the width available keeping its
    // aspect ratio.
}

/// A formula in LaTeX, without its delimiters.
#[derive(Clone, Debug)]
pub struct Math {
    pub tex: String,
    /// Display style (`$$…$$`), as opposed to text style (`$…$`). Display
    /// math is normally a centered [`Display::Block`] element.
    pub display: bool,
}

/// Where a link or an outline entry leads.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    /// The element with this `id` in a section of the same document, or the
    /// section's start without one. If no element has the id, the section's
    /// start.
    Internal { section: u32, id: Option<Arc<str>> },
    /// Outside the document, exactly as written. Becomes
    /// [`Action::Open`](feuillet_page::Action::Open).
    External(Arc<str>),
}

/// Straight (not premultiplied) sRGB red, green, blue and alpha.
pub type Rgba = [u8; 4];

/// A computed style. Every field is final: inherited properties were copied
/// down by the front end, and [`Style::default`] is CSS's initial values.
#[derive(Clone, Debug, PartialEq)]
pub struct Style {
    // Text. These apply to the text and inline boxes inside the element.
    /// Families in order of preference. The layout appends its own fallbacks
    /// for characters none of them has.
    pub font_family: Arc<[Family]>,
    /// In CSS pixels.
    pub font_size: f32,
    /// 1 to 1000; 400 is normal and 700 bold.
    pub font_weight: u16,
    pub font_style: FontStyle,
    pub color: Rgba,
    pub line_height: LineHeight,
    pub text_align: TextAlign,
    /// Indent of a paragraph's first line. A percentage is of the
    /// paragraph's width.
    pub text_indent: Length,
    pub underline: bool,
    pub line_through: bool,
    pub text_transform: TextTransform,
    /// Extra space after each character and each word, in CSS pixels.
    pub letter_spacing: f32,
    pub word_spacing: f32,
    pub white_space: WhiteSpace,
    pub vertical_align: VerticalAlign,
    /// Where a table cell's content sits in its row when the row is taller.
    /// Read on cells only; CSS's `vertical-align` on a cell, which a cell
    /// inherits from its row and row group (`middle` unless they say
    /// otherwise).
    pub cell_align: CellAlign,
    pub direction: Direction,
    /// The content's language as a BCP 47 tag (`lang`, `xml:lang`), for
    /// shaping and line breaking.
    pub language: Option<Arc<str>>,

    // Boxes. Sides are top, right, bottom, left. Percentages are of the
    // containing block's width, also for top and bottom.
    /// `Auto` on the left and right of a block with a width centers it or
    /// pushes it to a side, as in CSS; elsewhere it is zero.
    pub margin: [Length; 4],
    /// `Auto` is zero.
    pub padding: [Length; 4],
    /// Solid borders; a zero width draws none.
    pub border: [Border; 4],
    pub background: Option<Rgba>,
    /// Of the content box. On a block, a table, a cell or an image. A
    /// percentage is of the containing block's width.
    pub width: Length,
    pub max_width: Length,
    /// Of an image only; elsewhere, and as a percentage, it is `Auto`.
    pub height: Length,

    // Pages.
    /// On block-level elements and table rows.
    pub break_before: Break,
    pub break_after: Break,
    /// `Avoid` keeps the element's lines on one page when it fits on one.
    pub break_inside: BreakInside,
    /// The fewest lines of a paragraph left at the bottom of a page and
    /// carried to the top of the next.
    pub orphans: u8,
    pub widows: u8,
}

impl Style {
    /// A child's style before its own rules: the inherited properties copied
    /// down, the others back to their initial values.
    pub fn inherited(&self) -> Self {
        let initial = Self::default();
        Self {
            vertical_align: initial.vertical_align,
            margin: initial.margin,
            padding: initial.padding,
            border: initial.border,
            background: initial.background,
            width: initial.width,
            max_width: initial.max_width,
            height: initial.height,
            break_before: initial.break_before,
            break_after: initial.break_after,
            break_inside: initial.break_inside,
            ..self.clone()
        }
    }
}

impl Default for Style {
    fn default() -> Self {
        Self {
            font_family: Arc::new([Family::Generic(Generic::Serif)]),
            font_size: 16.,
            font_weight: 400,
            font_style: FontStyle::Normal,
            color: [0, 0, 0, 255],
            line_height: LineHeight::Normal,
            text_align: TextAlign::Start,
            text_indent: Length::Px(0.),
            underline: false,
            line_through: false,
            text_transform: TextTransform::None,
            letter_spacing: 0.,
            word_spacing: 0.,
            white_space: WhiteSpace::Normal,
            vertical_align: VerticalAlign::Baseline,
            cell_align: CellAlign::Middle,
            direction: Direction::Ltr,
            language: None,
            margin: [Length::Px(0.); 4],
            padding: [Length::Px(0.); 4],
            border: [Border::default(); 4],
            background: None,
            width: Length::Auto,
            max_width: Length::Auto,
            height: Length::Auto,
            break_before: Break::Auto,
            break_after: Break::Auto,
            break_inside: BreakInside::Auto,
            orphans: 2,
            widows: 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Length {
    Auto,
    /// CSS pixels.
    Px(f32),
    /// Of the reference the field names, 100 being all of it.
    Percent(f32),
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Border {
    /// In CSS pixels.
    pub width: f32,
    pub color: Rgba,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Family {
    /// A family by name: one the document embeds
    /// ([`Content::fonts`](crate::Content::fonts)), else one the host or the
    /// system has, else skipped.
    Named(Arc<str>),
    Generic(Generic),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Generic {
    Serif,
    SansSerif,
    Monospace,
    Cursive,
    Fantasy,
    SystemUi,
    Math,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontStyle {
    Normal,
    Italic,
    Oblique,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LineHeight {
    /// The font's own line spacing.
    Normal,
    /// A multiple of the element's font size.
    Factor(f32),
    /// CSS pixels.
    Px(f32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextAlign {
    Start,
    End,
    Left,
    Right,
    Center,
    /// Laid out as `Start` until the layout hyphenates.
    Justify,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextTransform {
    None,
    Uppercase,
    Lowercase,
    Capitalize,
}

/// CSS `white-space`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WhiteSpace {
    Normal,
    NoWrap,
    Pre,
    PreWrap,
    PreLine,
}

/// Where an inline box or run sits on its line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerticalAlign {
    Baseline,
    /// Lowered or raised as CSS `sub` and `super`. The front end has already
    /// made the font smaller if it should be.
    Sub,
    Super,
    /// An image or formula centered on the middle of the text's x-height.
    Middle,
}

/// Where a table cell's content sits in its row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellAlign {
    Top,
    Middle,
    Bottom,
    /// The first line's baseline lines up with the other baseline-aligned
    /// cells' of the row; a cell without lines aligns its content's bottom.
    Baseline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Ltr,
    Rtl,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Break {
    Auto,
    /// Start a new page here (`page-break-before: always`, `break-before:
    /// page`, and `left`, `right`, `recto`, `verso`).
    Page,
    /// Keep with the neighbour on that side when both fit on one page: a
    /// heading with the block after it.
    Avoid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BreakInside {
    Auto,
    Avoid,
}
