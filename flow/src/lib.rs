//! Lays styled text out into pages.
//!
//! A front end (`feuillet-markdown`, `feuillet-epub`) parses a file into a
//! [`Content`]: sections of [styled tree](tree), the files they refer to,
//! embedded fonts and a table of contents. [`layout`] turns a `Content` and
//! [`LayoutOptions`] into a [`Source`] of pages, which libfeuillet draws,
//! searches and navigates like any other document.
//!
//! The layout knows no format, parses no CSS and never looks outside the
//! `Content` it was given.

mod flow;
mod fonts;
mod image;
mod layout;
mod source;
pub mod tree;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use feuillet_page::peniko::FontData;
use feuillet_page::{Format, LayoutOptions, OpenError, Source};

use tree::{Section, Target};

/// A parsed document, ready to lay out. Front ends implement it; the layout
/// calls it from several threads at once and keeps the `Arc` for as long as
/// any [`Source`] laid out from it lives, so a relayout parses nothing
/// again unless the implementation chooses to.
pub trait Content: Send + Sync {
    /// [`Format::Epub`] or [`Format::Markdown`]: what the laid-out
    /// [`Source::format`] reports.
    fn format(&self) -> Format;

    /// How many sections the document has, at least one. A Markdown file is
    /// one section; an EPUB has one for each spine item it shows, linear
    /// ones in spine order and then the others.
    fn section_count(&self) -> usize;

    /// A section's styled tree. Called once per section for each layout, in
    /// any order and concurrently, so an implementation can parse sections
    /// on the layout's threads and keep none of them, or keep them and hand
    /// out the same `Arc` to every relayout. A section that fails to parse
    /// is an empty one. `index` is below [`Content::section_count`].
    fn section(&self, index: usize) -> Arc<Section>;

    /// The encoded bytes of the file an [`Image`](tree::Image) names, or
    /// `None` if it is missing. The layout calls it only to decode a picture
    /// for a page being drawn, and asks again after dropping the pixels.
    fn resource(&self, source: &str) -> Option<Arc<[u8]>>;

    /// The start of the file an [`Image`](tree::Image) names: at least its
    /// first `len` bytes, or all of it if it is shorter, or `None` if it is
    /// missing. Laying out reads only this, to learn a picture's size from
    /// its header, asking again for more if the header runs past `len`.
    /// Returning more than `len` bytes is fine; the default returns all of
    /// [`Content::resource`], right for bytes already in memory. A
    /// compressed archive should decompress only what it is asked for.
    fn resource_prefix(&self, source: &str, len: usize) -> Option<Arc<[u8]>> {
        let _ = len;
        self.resource(source)
    }

    /// The fonts the document embeds, as plain OpenType or TrueType files
    /// (already taken out of WOFF and deobfuscated). Called once per layout.
    fn fonts(&self) -> Vec<FontFace> {
        Vec::new()
    }

    /// The table of contents, top level first. The layout resolves each
    /// target to a page.
    fn contents(&self) -> Vec<Heading> {
        Vec::new()
    }
}

/// An embedded font and what the document calls it.
#[derive(Clone)]
pub struct FontFace {
    /// The family name the document's styles use for it: `@font-face`'s
    /// `font-family`, which need not be the name inside the font, or for an
    /// embedded font no `@font-face` declares, the family name inside it.
    pub family: Arc<str>,
    /// The weight and style the document declares for the face, or `None` to
    /// take them from the font.
    pub weight: Option<u16>,
    pub italic: Option<bool>,
    pub data: FontData,
}

/// An entry of a document's table of contents.
#[derive(Clone, Debug, PartialEq)]
pub struct Heading {
    pub title: String,
    /// `None` for an entry that only groups its children.
    pub target: Option<Target>,
    pub children: Vec<Heading>,
}

/// Lays a document out into pages.
///
/// `fonts` are the host's own, used after the document's embedded fonts and
/// before any system font: a browser host, which has no system fonts, passes
/// at least one text face here.
///
/// The result reports `content.format()`, has at least one page, and
/// implements all of [`Source`]: `layout` returns `options` normalized (or
/// `None` when every section is a fixed page) and `relaid` lays the same
/// `content` out again. A [`Location`](feuillet_page::Location) names a
/// section and a byte of its source, as [`tree::Text::source`] and
/// [`tree::Element::source`] map them.
///
/// A document with text and no face to set it in, embedded, the host's or
/// the system's, is [`OpenError::Unsupported`].
pub fn layout(
    content: Arc<dyn Content>,
    options: &LayoutOptions,
    fonts: &[FontData],
) -> Result<Arc<dyn Source>, OpenError> {
    static DOCUMENTS: AtomicU64 = AtomicU64::new(0);
    let fonts_setup = fonts::Fonts::new(&content.fonts(), fonts);
    let faceless = fonts_setup.faceless.clone();
    let source = lay_out(
        content,
        options,
        fonts,
        fonts_setup,
        DOCUMENTS.fetch_add(1, Ordering::Relaxed),
        &AtomicBool::new(false),
    )
    .expect("nothing stops it");
    if faceless.load(Ordering::Relaxed) {
        return Err(OpenError::Unsupported(
            "no fonts to set the text in: pass fonts, or build with system-fonts".into(),
        ));
    }
    Ok(source)
}

/// Lays a document out; `document` names it for as long as the process
/// runs, the same for its relayouts, so its decoded pictures can be found
/// again by their path. Gives up with `None` once `stop` is set.
pub(crate) fn lay_out(
    content: Arc<dyn Content>,
    options: &LayoutOptions,
    fonts: &[FontData],
    fonts_setup: fonts::Fonts,
    document: u64,
    stop: &AtomicBool,
) -> Option<Arc<dyn Source>> {
    let options = options.normalized();
    let count = content.section_count().max(1);
    let lay_out = |state: &mut (fonts::Fonts, parley::LayoutContext<u32>), index: usize| {
        if stop.load(Ordering::Relaxed) {
            return source::SectionPages::empty();
        }
        let section = if index < content.section_count() {
            content.section(index)
        } else {
            Arc::default()
        };
        lay_out_section(
            &content,
            section,
            &options,
            &mut state.0,
            &mut state.1,
            index,
            document,
            stop,
            None,
        )
    };
    let new_state = || (fonts_setup.clone(), parley::LayoutContext::new());
    #[cfg(not(target_arch = "wasm32"))]
    let sections: Vec<source::SectionPages> = {
        use rayon::prelude::*;
        (0..count)
            .into_par_iter()
            .map_init(new_state, lay_out)
            .collect()
    };
    #[cfg(target_arch = "wasm32")]
    let sections: Vec<source::SectionPages> = {
        let mut state = new_state();
        (0..count).map(|index| lay_out(&mut state, index)).collect()
    };
    if stop.load(Ordering::Relaxed) {
        return None;
    }
    Some(Arc::new(source::FlowSource::new(
        content.clone(),
        options,
        fonts.to_vec(),
        sections,
        document,
    )))
}

/// How many top-level nodes a section's stretches hold, about.
const CHUNK: usize = 48;

/// Lays a section out in stretches split before block-level nodes, side by
/// side when there are threads and in turn when there aren't: the same
/// stretches joined the same way, so the pages never depend on the threads.
fn lay_out_chunks(cx: &mut layout::Context, spine: &layout::Spine) -> flow::Flow {
    let nodes = spine.nodes;
    let mut ranges = Vec::new();
    let mut start = 0;
    for (index, node) in nodes.iter().enumerate() {
        let block = matches!(node, tree::Node::Element(e) if e.display != tree::Display::Inline);
        if block && index - start >= CHUNK {
            ranges.push(start..index);
            start = index;
        }
    }
    ranges.push(start..nodes.len());
    // The first stretch (often the only one) reuses the section's fonts and
    // caches; the others get their own, to lay out alongside it.
    let first = ranges.remove(0);
    #[cfg(target_arch = "wasm32")]
    let chunks = std::iter::once(first)
        .chain(ranges)
        .map(|range| layout::Builder::chunk(cx, &nodes[range], spine))
        .collect();
    #[cfg(not(target_arch = "wasm32"))]
    let chunks = if ranges.is_empty() {
        vec![layout::Builder::chunk(cx, &nodes[first], spine)]
    } else {
        use rayon::prelude::*;
        let fonts = cx.fonts.clone();
        let (scale, max_height, canvas, document, content, stop) = (
            cx.scale,
            cx.max_height,
            cx.canvas,
            cx.document,
            cx.content,
            cx.stop,
        );
        let chunk = |state: &mut (fonts::Fonts, parley::LayoutContext<u32>),
                     range: std::ops::Range<usize>| {
            let mut cx = layout::Context {
                fonts: &mut state.0,
                layout: &mut state.1,
                content,
                scale,
                max_height,
                images: Default::default(),
                glyphs: Default::default(),
                canvas,
                document,
                stop,
                shapes: None,
            };
            layout::Builder::chunk(&mut cx, &nodes[range], spine)
        };
        let new_state = || (fonts.clone(), parley::LayoutContext::new());
        let (head, tail) = rayon::join(
            || layout::Builder::chunk(cx, &nodes[first], spine),
            || {
                ranges
                    .into_par_iter()
                    .map_init(new_state, chunk)
                    .collect::<Vec<_>>()
            },
        );
        std::iter::once(head).chain(tail).collect()
    };
    let mut flow = layout::join(chunks, spine);
    flow.items.sort_by_key(|item| item.slice);
    flow
}

/// Which part of a section to lay out.
#[derive(Clone, Copy)]
pub(crate) struct Near<'a> {
    /// A place in its source.
    pub offset: u32,
    /// How much of the column before and after the place.
    pub above: f64,
    pub below: f64,
    pub shapes: &'a layout::Shapes,
}

/// Lays out the blocks near a place in a section, each as in the whole of it,
/// and tells whether it left out any after them. `whole` leaves out none
/// before them.
fn lay_out_near(
    cx: &mut layout::Context,
    spine: &layout::Spine,
    near: Near,
    whole: bool,
) -> (flow::Flow, bool) {
    // How much source fills the space above can only be guessed.
    let mut reach = if whole { u32::MAX } else { 2_000 };
    loop {
        let from = near.offset.saturating_sub(reach);
        let window = layout::Window::new(from, near.offset, near.below);
        let (chunk, window) = layout::Builder::stretch(cx, spine.nodes, spine, Some(window));
        let (y, cut) = window.map_or((None, false), |window| (window.y, window.cut));
        if from == 0 || y.is_some_and(|y| chunk.reaches(y, near.above)) {
            return (layout::join(vec![chunk], spine), cut);
        }
        // Notes and captions can be shown out of the source's order: without
        // the place, it is in what was left out before.
        reach = if y.is_some() {
            reach.saturating_mul(4)
        } else {
            u32::MAX
        };
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn lay_out_section(
    content: &Arc<dyn Content>,
    section: Arc<Section>,
    options: &LayoutOptions,
    fonts: &mut fonts::Fonts,
    layout_context: &mut parley::LayoutContext<u32>,
    index: usize,
    document: u64,
    stop: &AtomicBool,
    near: Option<Near>,
) -> source::SectionPages {
    use feuillet_page::kurbo::{Point, Size};
    let fixed = section
        .page
        .filter(|(w, h)| w.is_finite() && h.is_finite() && *w > 0. && *h > 0.);
    let (size, origin, width, height, bottom, scale) = match fixed {
        Some((w, h)) => {
            let size = Size::new(f64::from(w) * 0.75, f64::from(h) * 0.75);
            (size, Point::ZERO, size.width, size.height, 0., 0.75)
        }
        None => {
            let margins = options.margins;
            (
                options.page,
                Point::new(margins.left, margins.top),
                options.page.width - margins.left - margins.right,
                options.page.height - margins.top - margins.bottom,
                margins.bottom,
                options.font_size / 16.,
            )
        }
    };
    let mut cx = layout::Context {
        fonts,
        layout: layout_context,
        content,
        scale,
        max_height: height,
        images: Default::default(),
        glyphs: Default::default(),
        canvas: 0,
        document,
        stop,
        shapes: near.map(|near| near.shapes),
    };
    let background = layout::canvas(&section.nodes).map(|(element, background)| {
        cx.canvas = std::ptr::from_ref(element) as usize;
        background
    });
    let spine = layout::Spine::find(&cx, &section.nodes, origin.x, width);
    // Where a page ends depends on a few lines after it.
    let spare = options.page.height / 4.;
    let (mut flow, cut) = match near {
        Some(near) if fixed.is_none() => {
            let below = near.below + spare;
            // Pages are cut from the section's start, or from a place that
            // starts one.
            let place = feuillet_page::Location {
                section: index as u32,
                offset: near.offset,
            };
            let whole = !options.continuous && options.start != Some(place);
            lay_out_near(&mut cx, &spine, Near { below, ..near }, whole)
        }
        _ => (lay_out_chunks(&mut cx, &spine), false),
    };
    if let Some(start) = options.start
        && start.section as usize == index
        && !options.continuous
    {
        flow.break_at(start.offset);
    }
    let pages = match fixed {
        Some(_) => vec![flow::PageRange {
            start: 0.,
            end: height,
            slices: 0..flow.slices.len(),
            clip: false,
        }],
        None if options.continuous => flow.tile(height),
        None => flow.paginate(height),
    };
    let continuous = options.continuous && fixed.is_none();
    let mut pages = source::SectionPages::new(
        flow,
        pages,
        size,
        origin,
        fixed.is_some(),
        continuous,
        bottom,
    );
    // Margins that pages leave out where they end can use up the space below.
    if let Some(near) = near
        && cut
        && !continuous
        && pages.heights_from(near.offset).1 < near.below
    {
        let below = near.below * 2. + spare;
        let near = Some(Near { below, ..near });
        return lay_out_section(
            content,
            section,
            options,
            fonts,
            layout_context,
            index,
            document,
            stop,
            near,
        );
    }
    pages.background = background.map(layout::color);
    pages
}
