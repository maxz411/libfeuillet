//! Lays a section's styled tree out into a [`Flow`]: block flow, paragraphs
//! on parley, lists, tables and images.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use feuillet_page::kurbo::{Affine, BezPath, Rect, Stroke};
use feuillet_page::peniko::{Color, Fill};
use feuillet_page::{GlyphRun, ImageOp, Op, PathOp, PathPaint, RunGlyph};
use parley::{
    Alignment, AlignmentOptions, BaseDirection, IndentOptions, InlineBox, Layout, LayoutContext,
    OverflowWrap, PositionedLayoutItem, RangedBuilder, StyleProperty, TextWrapMode,
    WhiteSpaceCollapse,
};

use crate::Content;
use crate::flow::{Anchor, Decoration, Flow, Fragment, Gap, Item, Line, Slice};
use crate::fonts::{Fonts, families, font_style};
use crate::image::Image;
use crate::tree::{
    Body, CellAlign, Direction, Display, Element, Length, LineHeight, Marker, Node, Rgba, Style,
    Target, TextAlign, TextTransform, VerticalAlign, WhiteSpace,
};

#[cfg(feature = "math")]
#[path = "math.rs"]
mod math;
#[cfg(feature = "math")]
use math::Formula;

/// A laid-out formula; never made without the `math` feature.
#[cfg(not(feature = "math"))]
#[allow(dead_code)]
pub(crate) struct Formula {
    width: f64,
    height: f64,
    depth: f64,
    ops: Vec<Op>,
}

/// The glyphs found for formulas' characters.
#[cfg(feature = "math")]
pub(crate) type Glyphs = HashMap<(Arc<str>, char), Option<math::Found>>;
#[cfg(not(feature = "math"))]
pub(crate) type Glyphs = ();

/// A formula laid out, or `None` to show its source.
fn formula(cx: &mut Context, tex: &str, display: bool, style: &Style) -> Option<Arc<Formula>> {
    #[cfg(feature = "math")]
    {
        math::lay_out(cx, tex, display, style).map(Arc::new)
    }
    #[cfg(not(feature = "math"))]
    {
        let _ = (cx, tex, display, style);
        None
    }
}

/// Paragraphs shaped for the last layouts near a place, so the next one, at
/// another size or width, only breaks their lines again.
#[derive(Default)]
pub(crate) struct Shapes {
    kept: Mutex<HashMap<Shape, (Layout<u32>, u64)>>,
    turn: std::sync::atomic::AtomicU64,
}

impl Shapes {
    /// Starts another layout, forgetting what the last one didn't use.
    pub fn turn(&self) {
        let turn = self.turn.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut kept) = self.kept.lock() {
            kept.retain(|_, (_, used)| *used >= turn);
        }
    }

    fn take(&self, shape: &Shape) -> Option<Layout<u32>> {
        Some(self.kept.lock().ok()?.remove(shape)?.0)
    }

    fn keep(&self, shape: Shape, layout: Layout<u32>) {
        let turn = self.turn.load(std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut kept) = self.kept.lock() {
            kept.insert(shape, (layout, turn));
        }
    }
}

/// All that a paragraph's shaping depends on.
#[derive(PartialEq)]
struct Shape {
    text: String,
    runs: Vec<(usize, usize, u32)>,
    styles: Vec<Arc<Style>>,
    /// Where inline boxes are, and their spans.
    objects: Vec<(usize, u32)>,
}

impl Eq for Shape {}

impl Hash for Shape {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.text.hash(state);
        self.runs.hash(state);
    }
}

/// A paragraph's lines, in CSS pixels.
struct Shaped {
    layout: Layout<u32>,
    shape: Option<Shape>,
}

impl Shaped {
    /// The narrowest and widest its lines can be, in points.
    fn widths(&self, scale: f64) -> (f64, f64) {
        let widths = self.layout.calculate_content_widths();
        (f64::from(widths.min) * scale, f64::from(widths.max) * scale)
    }

    /// Done with, for the next layout to use.
    fn keep(self, cx: &Context) {
        if let (Some(shapes), Some(shape)) = (cx.shapes, self.shape) {
            shapes.keep(shape, self.layout);
        }
    }
}

/// What every part of one section's layout shares.
pub(crate) struct Context<'a> {
    pub fonts: &'a mut Fonts,
    pub layout: &'a mut LayoutContext<u32>,
    pub content: &'a Arc<dyn Content>,
    /// Points per CSS pixel.
    pub scale: f64,
    /// The tallest an image may be: the page's text area.
    pub max_height: f64,
    pub images: HashMap<Arc<str>, Option<Arc<Image>>>,
    #[cfg_attr(not(feature = "math"), allow(dead_code))]
    pub glyphs: Glyphs,
    /// The address of the element whose background fills the page instead
    /// of its box, or 0; see [`canvas`].
    pub canvas: usize,
    /// Which document this is, for its pictures' cache keys.
    pub document: u64,
    /// Set once the layout is no use, to leave the rest out.
    pub stop: &'a AtomicBool,
    pub shapes: Option<&'a Shapes>,
}

/// The element whose background is the page's, as CSS propagates the root
/// element's background, or else the body's, to the canvas: the first of
/// the section's top two levels of lone blocks that has one.
pub(crate) fn canvas(nodes: &[Node]) -> Option<(&Element, Rgba)> {
    let mut nodes = nodes;
    for _ in 0..2 {
        let mut content = nodes.iter().filter(|node| match node {
            Node::Text(text) => !text.text.trim().is_empty(),
            _ => true,
        });
        let (Some(Node::Element(element)), None) = (content.next(), content.next()) else {
            return None;
        };
        if element.display != Display::Block {
            return None;
        }
        if let Some(background) = element.style.background {
            return Some((element, background));
        }
        let Body::Children(children) = &element.body else {
            return None;
        };
        nodes = children;
    }
    None
}

impl Context<'_> {
    /// The background an element's box paints: none for the canvas's.
    fn background(&self, element: &Element) -> Option<Rgba> {
        let canvas = std::ptr::from_ref(element) as usize == self.canvas;
        element.style.background.filter(|_| !canvas)
    }
}

impl Context<'_> {
    fn length(&self, length: Length, reference: f64) -> f64 {
        match length {
            Length::Auto => 0.,
            Length::Px(px) => f64::from(px) * self.scale,
            Length::Percent(percent) => reference * f64::from(percent) / 100.,
        }
    }

    fn px(&self, px: f32) -> f64 {
        f64::from(px) * self.scale
    }

    fn image(&mut self, source: &Arc<str>) -> Option<Arc<Image>> {
        if let Some(image) = self.images.get(source) {
            return image.clone();
        }
        let image = Image::open(self.content, source, self.document);
        self.images.insert(source.clone(), image.clone());
        image
    }

    /// An image's displayed size, by its style, shrunk to `available`
    /// points wide and the page's height.
    /// A picture's size in `available` points of width. A block picture's
    /// box already has its `width` and `max-width` (`boxed`): an explicit
    /// width fills the box. In `f64::MAX` points, to measure it, a
    /// percentage is of a width not known yet: the picture has its own size.
    fn image_size(
        &self,
        style: &Style,
        natural: (u32, u32),
        available: f64,
        boxed: bool,
    ) -> (f64, f64) {
        let natural_width = f64::from(natural.0) * self.scale;
        let natural_height = f64::from(natural.1) * self.scale;
        let ratio = natural_height / natural_width;
        let width = match style.width {
            Length::Auto => None,
            Length::Percent(_) if available == f64::MAX => None,
            _ if boxed => Some(available),
            length => Some(self.length(length, available)),
        };
        let height = match style.height {
            Length::Px(px) => Some(self.px(px)),
            _ => None,
        };
        let (mut width, mut height) = match (width, height) {
            (None, None) => (natural_width, natural_height),
            (Some(width), None) => (width, width * ratio),
            (None, Some(height)) => (height / ratio, height),
            (Some(width), Some(height)) => (width, height),
        };
        if let Length::Px(_) | Length::Percent(_) = style.max_width
            && !boxed
        {
            let max = self.length(style.max_width, available);
            if width > max {
                height *= max / width;
                width = max;
            }
        }
        if width > available && available > 0. {
            height *= available / width;
            width = available;
        }
        if height > self.max_height {
            width *= self.max_height / height;
            height = self.max_height;
        }
        (width.max(0.01), height.max(0.01))
    }
}

pub(crate) fn color(rgba: Rgba) -> Color {
    Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3])
}

/// Collapsed vertical margins waiting to be placed.
#[derive(Clone, Copy, Default)]
struct Margin {
    positive: f64,
    negative: f64,
}

impl Margin {
    fn add(&mut self, margin: f64) {
        if margin > 0. {
            self.positive = self.positive.max(margin);
        } else {
            self.negative = self.negative.min(margin);
        }
    }

    fn total(self) -> f64 {
        self.positive + self.negative
    }
}

/// The stretch of a section to lay out around a place in it.
pub(crate) struct Window {
    /// Blocks that end before this source offset are left out.
    pub from: u32,
    /// The place.
    pub near: u32,
    /// How far down the column to go past it.
    pub below: f64,
    /// Where it is in the column, once laid out.
    pub y: Option<f64>,
    /// Whether anything after it was left out.
    pub cut: bool,
    /// The anchors already looked through for it.
    looked: usize,
}

impl Window {
    pub fn new(from: u32, near: u32, below: f64) -> Self {
        Self {
            from,
            near,
            below,
            y: None,
            cut: false,
            looked: 0,
        }
    }

    /// The first of a block's children to lay out: the last block that
    /// starts by `from`.
    fn first(&self, nodes: &[Node]) -> usize {
        nodes
            .iter()
            .rposition(|node| {
                matches!(node, Node::Element(element) if element.display != Display::Inline)
                    && starts(node).is_some_and(|start| start <= self.from)
            })
            .unwrap_or(0)
    }
}

/// Where a node starts in the source, if it says.
fn starts(node: &Node) -> Option<u32> {
    match node {
        Node::Text(text) => Some(text.source.start),
        Node::Break => None,
        Node::Element(element) if element.source > 0 => Some(element.source),
        Node::Element(element) => match &element.body {
            Body::Children(children) => children.iter().find_map(starts),
            _ => None,
        },
    }
}

struct PendingMarker {
    marker: Marker,
    style: Arc<Style>,
    /// The start edge of the item's content.
    x: f64,
    rtl: bool,
}

/// Lays blocks out down a column.
#[derive(Default)]
pub(crate) struct Builder {
    pub flow: Flow,
    pub y: f64,
    margin: Margin,
    gap: Gap,
    /// The top of the boxes opened since the last slice.
    lead: f64,
    /// The first slice of each open `break-inside: avoid` box.
    avoid: Vec<usize>,
    markers: Vec<PendingMarker>,
    fragments: Vec<(Arc<str>, f64)>,
    /// The margins placed before the first content.
    leading: Option<Margin>,
    /// The first line's baseline, for a table cell's baseline alignment.
    first_baseline: Option<f64>,
    /// The link of the `<a>` the blocks being laid out are inside.
    link: Option<Arc<Target>>,
    /// Where the first slice's content starts, which ids waiting before it
    /// mark.
    first_top: Option<f64>,
    /// Lays out only this much, if set.
    pub window: Option<Window>,
}

struct OpenBox {
    first_slice: usize,
    top: Option<f64>,
    x: f64,
    width: f64,
    decoration: Option<usize>,
    bottom_edge: f64,
    avoid: bool,
}

impl Builder {
    pub fn new() -> Self {
        Self {
            lead: f64::INFINITY,
            ..Self::default()
        }
    }

    fn flush_margin(&mut self) {
        if self.leading.is_none() {
            self.leading = Some(self.margin);
        }
        self.y += self.margin.total();
        self.margin = Margin::default();
    }

    /// Adds an unbreakable slice and returns its index.
    fn push_slice(&mut self, top: f64, bottom: f64) -> usize {
        let index = self.flow.slices.len();
        let mut gap = std::mem::take(&mut self.gap);
        if self.avoid.iter().any(|&first| first < index) {
            gap = gap.max(Gap::Avoid);
        }
        self.flow.slices.push(Slice {
            top: top.min(self.lead),
            bottom,
            gap,
        });
        self.lead = f64::INFINITY;
        self.first_top.get_or_insert(top);
        for (id, x) in self.fragments.drain(..) {
            self.flow.fragments.push(Fragment {
                id,
                slice: index,
                x,
                y: top,
            });
        }
        index
    }

    /// Finishes the column: places what is still pending.
    pub fn finish(&mut self) {
        self.flush_margin();
        self.settle();
    }

    fn settle(&mut self) {
        let slice = self.flow.slices.len().saturating_sub(1);
        for (id, x) in self.fragments.drain(..) {
            self.flow.fragments.push(Fragment {
                id,
                slice,
                x,
                y: self.y,
            });
        }
        self.flow.items.sort_by_key(|item| item.slice);
    }

    fn open_box(&mut self, cx: &Context, element: &Element, x: f64, available: f64) -> OpenBox {
        let style = &element.style;
        match style.break_before {
            crate::tree::Break::Page => self.gap = self.gap.max(Gap::Page),
            crate::tree::Break::Avoid => self.gap = self.gap.max(Gap::Avoid),
            crate::tree::Break::Auto => {}
        }
        let (left, width) = horizontal(cx, style, available);
        let x = x + left;
        self.margin.add(cx.length(style.margin[0], available));
        let top_edge = cx.px(style.border[0].width) + cx.length(style.padding[0], available);
        let bottom_edge = cx.px(style.border[2].width) + cx.length(style.padding[2], available);
        let mut top = None;
        if top_edge > 0. {
            self.flush_margin();
            top = Some(self.y);
            self.lead = self.lead.min(self.y);
            self.y += top_edge;
        }
        if let Some(id) = &element.id {
            self.fragments.push((id.clone(), x));
        }
        let background = cx.background(element);
        let decorated = background.is_some() || style.border.iter().any(|b| b.width > 0.);
        let decoration = decorated.then(|| {
            self.flow.decorations.push(Decoration {
                source: element.source,
                rect: Rect::ZERO,
                borders: [0, 1, 2, 3].map(|side| {
                    let border = style.border[side];
                    (cx.px(border.width), color(border.color))
                }),
                background: background.map(color),
            });
            self.flow.decorations.len() - 1
        });
        let avoid = style.break_inside == crate::tree::BreakInside::Avoid;
        if avoid {
            self.avoid.push(self.flow.slices.len());
        }
        OpenBox {
            first_slice: self.flow.slices.len(),
            top,
            x,
            width,
            decoration,
            bottom_edge,
            avoid,
        }
    }

    fn close_box(&mut self, cx: &Context, element: &Element, open: OpenBox, available: f64) {
        let style = &element.style;
        let has_slices = self.flow.slices.len() > open.first_slice;
        if open.bottom_edge > 0. {
            self.flush_margin();
            self.y += open.bottom_edge;
        }
        let bottom = self.y;
        let top = open.top.unwrap_or_else(|| {
            if has_slices {
                self.flow.slices[open.first_slice].top
            } else {
                bottom - open.bottom_edge
            }
        });
        if has_slices {
            let last = self.flow.slices.last_mut().expect("has slices");
            last.bottom = last.bottom.max(bottom);
        } else if bottom > top + 0.001 {
            self.push_slice(top, bottom);
        }
        if let Some(index) = open.decoration {
            self.flow.decorations[index].rect = Rect::new(open.x, top, open.x + open.width, bottom);
        }
        if open.avoid {
            self.avoid.pop();
        }
        self.margin.add(cx.length(style.margin[2], available));
        match style.break_after {
            crate::tree::Break::Page => self.gap = self.gap.max(Gap::Page),
            crate::tree::Break::Avoid => self.gap = self.gap.max(Gap::Avoid),
            crate::tree::Break::Auto => {}
        }
    }

    /// Lays out the children of a block: runs of inline-level nodes as
    /// paragraphs, block-level ones as blocks.
    pub fn children(
        &mut self,
        cx: &mut Context,
        nodes: &[Node],
        x: f64,
        width: f64,
        style: &Arc<Style>,
    ) {
        let mut paragraph = Paragraph::new(style.clone(), width, self.link.clone());
        let first = self.window.as_ref().map_or(0, |window| window.first(nodes));
        if first > 0 {
            // These go with the first line, which is left out.
            self.markers.clear();
            self.fragments.clear();
        }
        for node in &nodes[first..] {
            let block = matches!(node, Node::Element(e) if e.display != Display::Inline);
            if block && (cx.stop.load(Ordering::Relaxed) || self.is_past_window()) {
                if let Some(window) = &mut self.window {
                    window.cut = true;
                }
                break;
            }
            self.node(cx, node, &mut paragraph, 0, x, width);
        }
        self.paragraph(cx, &mut paragraph, x);
    }

    /// Whether there is already enough below the window's place.
    fn is_past_window(&mut self) -> bool {
        let Some(window) = &mut self.window else {
            return false;
        };
        if window.y.is_none() {
            let anchors = &self.flow.anchors[window.looked..];
            window.looked = self.flow.anchors.len();
            window.y = anchors
                .iter()
                .find(|anchor| {
                    window.near == 0 || anchor.start <= window.near && window.near < anchor.end
                })
                .map(|anchor| anchor.y);
        }
        window.y.is_some_and(|y| self.y > y + window.below)
    }

    fn node(
        &mut self,
        cx: &mut Context,
        node: &Node,
        paragraph: &mut Paragraph,
        span: u32,
        x: f64,
        width: f64,
    ) {
        match node {
            Node::Text(text) => paragraph.push_text(&text.text, text.source.clone(), span),
            Node::Break => paragraph.push_break(span),
            Node::Element(element) if element.display == Display::Inline => {
                let span = paragraph.open_span(element, span);
                if let Some(id) = &element.id {
                    paragraph.fragments.push((id.clone(), paragraph.text.len()));
                }
                let style = &element.style;
                match &element.body {
                    Body::Children(children) => {
                        let start = cx.px(style.border[3].width)
                            + cx.length(style.padding[3], width)
                            + cx.length(style.margin[3], width);
                        let end = cx.px(style.border[1].width)
                            + cx.length(style.padding[1], width)
                            + cx.length(style.margin[1], width);
                        paragraph.push_spacer(start, span, element.source);
                        for child in children {
                            self.node(cx, child, paragraph, span, x, width);
                        }
                        paragraph.push_spacer(end, span, element.source);
                    }
                    Body::Image(image) => match cx.image(&image.source) {
                        Some(raster) => {
                            let (w, h) = cx.image_size(style, raster.size(), width, false);
                            paragraph.push_box(
                                w,
                                h,
                                None,
                                InlineKind::Image(raster, image.alt.clone()),
                                span,
                                element.source,
                            );
                        }
                        None => {
                            paragraph.push_text(&image.alt, element.source..element.source, span)
                        }
                    },
                    Body::Math(math) => match formula(cx, &math.tex, math.display, style) {
                        Some(laid) => paragraph.push_box(
                            laid.width,
                            laid.height + laid.depth,
                            Some(laid.height),
                            InlineKind::Formula(laid, math.tex.clone()),
                            span,
                            element.source,
                        ),
                        None => {
                            let span = paragraph.open_source_span(span);
                            paragraph.push_text(&math.tex, element.source..element.source + 1, span)
                        }
                    },
                }
            }
            Node::Element(element) => {
                // A block inside a paragraph ends it; the paragraph resumes
                // after the block with the same open spans, and the block
                // is inside their link.
                self.paragraph(cx, paragraph, x);
                let link = paragraph.spans[span as usize].link.clone();
                let outer = std::mem::replace(&mut self.link, link);
                self.block(cx, element, x, width);
                self.link = outer;
            }
        }
    }

    /// Lays out and clears what `paragraph` has gathered.
    fn paragraph(&mut self, cx: &mut Context, paragraph: &mut Paragraph, x: f64) {
        if !paragraph.has_content() {
            // Ids in an empty run still mark a place.
            let fragments = std::mem::take(&mut paragraph.fragments);
            for (id, _) in fragments {
                self.fragments.push((id, x));
            }
            paragraph.clear();
            return;
        }
        self.flush_margin();
        let Some(shaped) = paragraph.build(cx, true) else {
            paragraph.clear();
            return;
        };
        let layout = &shaped.layout;
        let scale = cx.scale;
        let style = paragraph.style.clone();
        let line_count = layout.len();
        let top = self.y;
        let mut fragments = std::mem::take(&mut paragraph.fragments);
        fragments.sort_by_key(|(_, at)| *at);
        let mut fragments = fragments.into_iter().peekable();
        for (index, line) in layout.lines().enumerate() {
            let metrics = line.metrics();
            let line_top = top + f64::from(metrics.block_min_coord) * scale;
            let line_bottom = top + f64::from(metrics.block_max_coord) * scale;
            let line_x = x + f64::from(metrics.offset) * scale;
            let range = line.text_range();
            while let Some((id, _)) = fragments.next_if(|(_, at)| *at < range.end.max(1)) {
                self.fragments.push((id, line_x));
            }
            let slice = self.push_slice(line_top, line_bottom);
            if index > 0 {
                let orphans = usize::from(style.orphans.max(1));
                let widows = usize::from(style.widows.max(1));
                if index < orphans || line_count - index < widows {
                    let gap = &mut self.flow.slices[slice].gap;
                    *gap = (*gap).max(Gap::Avoid);
                }
            }
            let baseline = top + f64::from(metrics.baseline) * scale;
            self.first_baseline.get_or_insert(baseline);
            let mut item = paragraph.line_item(cx, &line, x, top, slice);
            if index == 0 {
                self.draw_markers(cx, &mut item, baseline);
            }
            // A line of only synthetic text (an empty source range) is in
            // no file, so it is no place to return to.
            if let Some((start, end)) = paragraph.source_range(range.clone()) {
                self.flow.anchors.push(Anchor {
                    slice,
                    x: line_x,
                    y: line_top,
                    start,
                    end: end.max(start + 1),
                });
            }
            self.flow.items.push(item);
        }
        for (id, _) in fragments {
            self.fragments.push((id, x));
        }
        self.y = top + f64::from(layout.height()) * scale;
        shaped.keep(cx);
        paragraph.clear();
    }

    fn draw_markers(&mut self, cx: &mut Context, item: &mut Item, baseline: f64) {
        for pending in std::mem::take(&mut self.markers) {
            let (x0, x1) = draw_marker(cx, &pending, baseline, &mut item.ops);
            let place = item.parts.first().map_or(0, |part| part.0) | SYNTHETIC;
            let rect = Rect::new(x0, item.top, x1, item.bottom);
            item.parts.push((place, rect));
            // A marker is drawn on the line, even one with nothing else.
            item.drawn_bottom = item.bottom;
        }
    }

    /// Lays out a block-level element.
    pub fn block(&mut self, cx: &mut Context, element: &Element, x: f64, available: f64) {
        let outer = element
            .link
            .clone()
            .map(|link| self.link.replace(Arc::new(link)));
        self.block_inside_link(cx, element, x, available);
        if let Some(outer) = outer {
            self.link = outer;
        }
    }

    fn block_inside_link(&mut self, cx: &mut Context, element: &Element, x: f64, available: f64) {
        if let Display::Table { collapse } = element.display {
            self.table(cx, element, x, available, collapse);
            return;
        }
        let open = self.open_box(cx, element, x, available);
        let style = &element.style;
        let rtl = style.direction == Direction::Rtl;
        // Sides are physical, whatever the direction.
        let inset_left = cx.px(style.border[3].width) + cx.length(style.padding[3], available);
        let inset_right = cx.px(style.border[1].width) + cx.length(style.padding[1], available);
        let content_width = (open.width - inset_left - inset_right).max(1.);
        let content_x = open.x + inset_left;
        if let Display::ListItem(marker) = &element.display
            && *marker != Marker::None
        {
            self.markers.push(PendingMarker {
                marker: marker.clone(),
                style: style.clone(),
                x: if rtl {
                    content_x + content_width
                } else {
                    content_x
                },
                rtl,
            });
        }
        match &element.body {
            Body::Children(children) => {
                self.children(cx, children, content_x, content_width, style)
            }
            Body::Image(image) => match cx.image(&image.source) {
                Some(raster) => {
                    self.flush_margin();
                    let (w, h) = cx.image_size(style, raster.size(), content_width, true);
                    let left = match style.text_align {
                        TextAlign::Center => (content_width - w) / 2.,
                        TextAlign::Right => content_width - w,
                        TextAlign::End if !rtl => content_width - w,
                        TextAlign::Start | TextAlign::Justify if rtl => content_width - w,
                        _ => 0.,
                    };
                    let rect =
                        Rect::new(content_x + left, self.y, content_x + left + w, self.y + h);
                    let slice = self.push_slice(rect.y0, rect.y1);
                    let mut item = image_item(raster, rect, &image.alt, slice, element.source);
                    item.links
                        .extend(self.link.iter().map(|link| (rect, (**link).clone())));
                    self.draw_markers(
                        cx,
                        &mut item,
                        rect.y0 + f64::from(style.font_size) * cx.scale * 0.8,
                    );
                    self.flow.items.push(item);
                    self.flow.anchors.push(Anchor {
                        slice,
                        x: rect.x0,
                        y: rect.y0,
                        start: element.source,
                        end: element.source + 1,
                    });
                    self.y = rect.y1;
                }
                None => {
                    let mut paragraph =
                        Paragraph::new(style.clone(), content_width, self.link.clone());
                    paragraph.push_text(&image.alt, element.source..element.source, 0);
                    self.paragraph(cx, &mut paragraph, content_x);
                }
            },
            Body::Math(math) => match formula(cx, &math.tex, math.display, style) {
                Some(laid) => {
                    self.flush_margin();
                    let w = laid.width;
                    let left = match style.text_align {
                        TextAlign::Center => (content_width - w) / 2.,
                        TextAlign::Right => content_width - w,
                        TextAlign::End if !rtl => content_width - w,
                        TextAlign::Start | TextAlign::Justify if rtl => content_width - w,
                        _ => 0.,
                    }
                    .max(0.);
                    let rect = Rect::new(
                        content_x + left,
                        self.y,
                        content_x + left + w,
                        self.y + laid.height + laid.depth,
                    );
                    let slice = self.push_slice(rect.y0, rect.y1);
                    let shift = Affine::translate((rect.x0, rect.y0));
                    let mut ops = laid.ops.clone();
                    ops.iter_mut()
                        .for_each(|op| crate::flow::translate(op, shift));
                    let mut item = Item {
                        slice,
                        top: rect.y0,
                        bottom: rect.y1,
                        drawn_bottom: rect.y1,
                        ops,
                        lines: vec![Line {
                            glyphs: vec![(0..one_line(&math.tex).len(), rect)],
                            text: one_line(&math.tex),
                        }],
                        links: Vec::new(),
                        image_area: 0.,
                        parts: vec![(element.source, rect)],
                    };
                    item.lines.retain(|line| !line.text.is_empty());
                    item.links
                        .extend(self.link.iter().map(|link| (rect, (**link).clone())));
                    self.draw_markers(cx, &mut item, rect.y0 + laid.height);
                    self.flow.items.push(item);
                    self.flow.anchors.push(Anchor {
                        slice,
                        x: rect.x0,
                        y: rect.y0,
                        start: element.source,
                        end: element.source + 1,
                    });
                    self.y = rect.y1;
                }
                None => {
                    let mut paragraph =
                        Paragraph::new(style.clone(), content_width, self.link.clone());
                    let span = paragraph.open_source_span(0);
                    paragraph.push_text(&math.tex, element.source..element.source + 1, span);
                    self.paragraph(cx, &mut paragraph, content_x);
                }
            },
        }
        self.markers
            .retain(|marker| !Arc::ptr_eq(&marker.style, style));
        self.close_box(cx, element, open, available);
    }

    fn table(
        &mut self,
        cx: &mut Context,
        element: &Element,
        x: f64,
        available: f64,
        collapse: bool,
    ) {
        let open = self.open_box(cx, element, x, available);
        let style = &element.style;
        let Body::Children(children) = &element.body else {
            self.close_box(cx, element, open, available);
            return;
        };
        let grid = Grid::new(children);
        if grid.cells.is_empty() {
            self.close_box(cx, element, open, available);
            return;
        }
        let inset_left = cx.px(style.border[3].width) + cx.length(style.padding[3], available);
        let inset_right = cx.px(style.border[1].width) + cx.length(style.padding[1], available);
        let table_x = open.x + inset_left;
        let explicit = !matches!(style.width, Length::Auto);
        let space = (open.width - inset_left - inset_right).max(1.);

        // Collapsed borders: each grid edge drawn once, the wider winning.
        let edges = collapse.then(|| Edges::new(&grid, cx, style));

        let (min, max) = column_widths(cx, &grid, edges.as_ref(), space, space);
        let sum_min: f64 = min.iter().sum();
        let sum_max: f64 = max.iter().sum();
        let target = if explicit {
            cx.length(style.width, available)
                .max(sum_min)
                .min(space.max(sum_min))
        } else {
            sum_max.min(space).max(sum_min)
        };
        let target = target.min(space);
        let widths: Vec<f64> = if target >= sum_max {
            if explicit && sum_max > 0. {
                max.iter().map(|w| w * target / sum_max).collect()
            } else {
                max.clone()
            }
        } else if target >= sum_min && sum_max > sum_min {
            let t = (target - sum_min) / (sum_max - sum_min);
            min.iter()
                .zip(&max)
                .map(|(lo, hi)| lo + (hi - lo) * t)
                .collect()
        } else if sum_min > 0. {
            min.iter().map(|w| w * target / sum_min).collect()
        } else {
            vec![target / grid.columns as f64; grid.columns]
        };
        let mut column_x = vec![0f64; grid.columns + 1];
        for (index, width) in widths.iter().enumerate() {
            column_x[index + 1] = column_x[index] + width;
        }
        let table_width: f64 = column_x[grid.columns];
        // Center a table narrower than its box when the box was auto-centered.
        let table_x = table_x
            + if matches!(style.margin[3], Length::Auto) && matches!(style.margin[1], Length::Auto)
            {
                ((space - table_width) / 2.).max(0.)
            } else {
                0.
            };
        if let Some(index) = open.decoration {
            // The box is as wide as its table.
            let _ = index;
        }

        // Lay each cell's content out in its own column.
        let mut laid = Vec::with_capacity(grid.cells.len());
        let mut heights = vec![0f64; grid.rows.len()];
        for cell in &grid.cells {
            if cx.stop.load(Ordering::Relaxed) {
                return;
            }
            let insets = cell_insets(cx, cell, edges.as_ref(), space);
            let width = column_x[cell.column + cell.columns] - column_x[cell.column];
            let content_width = (width - insets[1] - insets[3]).max(1.);
            let mut builder = Builder::new();
            builder.link = self.link.clone();
            if let Body::Children(nodes) = &cell.element.body {
                builder.children(cx, nodes, 0., content_width, &cell.element.style);
            }
            builder.finish();
            let height = builder.y + insets[0] + insets[2];
            if cell.rows == 1 {
                heights[cell.row] = heights[cell.row].max(height);
            }
            // From the top of the cell's box.
            let baseline = insets[0] + builder.first_baseline.unwrap_or(builder.y);
            laid.push((builder.flow, height, insets, baseline));
        }
        // Baseline-aligned cells share their first row's baseline, which can
        // make the row taller.
        let mut baselines = vec![None::<f64>; grid.rows.len()];
        for (cell, (_, _, _, baseline)) in grid.cells.iter().zip(&laid) {
            if cell.element.style.cell_align == CellAlign::Baseline {
                let row = &mut baselines[cell.row];
                *row = Some(row.map_or(*baseline, |row| row.max(*baseline)));
            }
        }
        for (cell, (_, height, _, baseline)) in grid.cells.iter().zip(&laid) {
            if let (CellAlign::Baseline, 1, Some(row)) = (
                cell.element.style.cell_align,
                cell.rows,
                baselines[cell.row],
            ) {
                heights[cell.row] = heights[cell.row].max(row - baseline + height);
            }
        }
        for (cell, (_, height, _, _)) in grid.cells.iter().zip(&laid) {
            if cell.rows > 1 {
                let rows = cell.row..(cell.row + cell.rows).min(heights.len());
                let have: f64 = heights[rows.clone()].iter().sum();
                if *height > have {
                    heights[rows.end - 1] += height - have;
                }
            }
        }

        self.flush_margin();
        let mut row_y = vec![self.y; grid.rows.len() + 1];
        for (index, height) in heights.iter().enumerate() {
            row_y[index + 1] = row_y[index] + height;
        }
        let mut row_slices = Vec::with_capacity(grid.rows.len());
        let mut spanned_until = 0;
        for (index, row) in grid.rows.iter().enumerate() {
            let row_style = &row.style;
            match row_style.break_before {
                crate::tree::Break::Page => self.gap = self.gap.max(Gap::Page),
                crate::tree::Break::Avoid => self.gap = self.gap.max(Gap::Avoid),
                crate::tree::Break::Auto => {}
            }
            if index > 0 && index < spanned_until {
                self.gap = self.gap.max(Gap::Avoid);
            }
            let slice = self.push_slice(row_y[index], row_y[index + 1]);
            row_slices.push(slice);
            if let Some(background) = row_style.background {
                self.flow.decorations.push(Decoration {
                    source: row.source,
                    rect: Rect::new(
                        table_x,
                        row_y[index],
                        table_x + table_width,
                        row_y[index + 1],
                    ),
                    borders: [(0., Color::TRANSPARENT); 4],
                    background: Some(color(background)),
                });
            }
            for cell in &grid.cells {
                if cell.row == index {
                    spanned_until = spanned_until.max(cell.row + cell.rows);
                }
            }
            if let Some(id) = &row.id {
                self.flow.fragments.push(Fragment {
                    id: id.clone(),
                    slice,
                    x: table_x,
                    y: row_y[index],
                });
            }
            let header = matches!(row.display, Display::TableRow { header: true });
            self.gap = match row_style.break_after {
                crate::tree::Break::Page => Gap::Page,
                crate::tree::Break::Avoid => Gap::Avoid,
                crate::tree::Break::Auto if header => Gap::Avoid,
                crate::tree::Break::Auto => Gap::Auto,
            };
        }
        self.gap = Gap::Auto;
        for (cell, (flow, height, insets, baseline)) in grid.cells.iter().zip(laid) {
            let x0 = table_x + column_x[cell.column];
            let x1 = table_x + column_x[cell.column + cell.columns];
            let last_row = (cell.row + cell.rows).min(grid.rows.len());
            let y0 = row_y[cell.row];
            let y1 = row_y[last_row];
            let cell_style = &cell.element.style;
            let room = (y1 - y0 - height).max(0.);
            let shift = match cell_style.cell_align {
                CellAlign::Top => 0.,
                CellAlign::Middle => room / 2.,
                CellAlign::Bottom => room,
                CellAlign::Baseline => baselines[cell.row].map_or(0., |row| row - baseline),
            };
            let borders = match &edges {
                Some(edges) => edges.cell_borders(cell),
                None => [0, 1, 2, 3].map(|side| {
                    let border = cell_style.border[side];
                    (cx.px(border.width), color(border.color))
                }),
            };
            let rect = match &edges {
                // Collapsed borders are centered on the grid lines.
                Some(_) => Rect::new(
                    x0 - borders[3].0 / 2.,
                    y0 - borders[0].0 / 2.,
                    x1 + borders[1].0 / 2.,
                    y1 + borders[2].0 / 2.,
                ),
                None => Rect::new(x0, y0, x1, y1),
            };
            if cell_style.background.is_some() || borders.iter().any(|b| b.0 > 0.) {
                self.flow.decorations.push(Decoration {
                    source: cell.element.source,
                    rect,
                    borders,
                    background: cell_style.background.map(color),
                });
            }
            if let Some(id) = &cell.element.id {
                self.flow.fragments.push(Fragment {
                    id: id.clone(),
                    slice: row_slices[cell.row],
                    x: x0,
                    y: y0,
                });
            }
            // A cell spanning rows puts each line in the row it is in, so
            // a page break between the rows splits it.
            let rows = cell.row..last_row.max(cell.row + 1);
            let slice_of = |y: f64| {
                let row = rows.start + row_y[rows.clone()].partition_point(|&top| top <= y + 0.01);
                row_slices[row.saturating_sub(1).max(rows.start)]
            };
            self.flow
                .absorb(flow, x0 + insets[3], y0 + insets[0] + shift, slice_of);
        }
        self.y = row_y[grid.rows.len()];
        if let Some(index) = open.decoration {
            self.flow.decorations[index].rect.x1 = self.flow.decorations[index]
                .rect
                .x1
                .min(table_x + table_width + inset_right);
        }
        let mut open = open;
        if collapse {
            // The table's own border joined the cells'.
            if let Some(index) = open.decoration {
                self.flow.decorations[index].borders = [(0., Color::TRANSPARENT); 4];
            }
            open.bottom_edge = cx.length(style.padding[2], available);
        }
        open.width = table_width + inset_left + inset_right;
        self.close_box(cx, element, open, available);
    }

    /// Lays out a stretch of a section's top-level nodes, to be joined to
    /// the stretches around it with [`join`].
    pub fn chunk(cx: &mut Context, nodes: &[Node], spine: &Spine) -> Chunk {
        Self::stretch(cx, nodes, spine, None).0
    }

    /// Lays out what a window shows of a section's top-level nodes, and
    /// gives the window back with its place found.
    pub fn stretch(
        cx: &mut Context,
        nodes: &[Node],
        spine: &Spine,
        window: Option<Window>,
    ) -> (Chunk, Option<Window>) {
        let mut builder = Builder::new();
        builder.window = window;
        builder.link = spine.link.clone();
        builder.children(cx, nodes, spine.x, spine.width, &spine.style);
        builder.is_past_window();
        builder.flow.items.sort_by_key(|item| item.slice);
        let chunk = Chunk {
            pending: std::mem::take(&mut builder.fragments),
            first_top: builder.first_top,
            leading: builder.leading,
            trailing: builder.margin,
            gap: builder.gap,
            y: builder.y,
            flow: builder.flow,
        };
        (chunk, builder.window)
    }
}

/// The run of a section's nodes that holds its content, found by going
/// down through plain wrappers: block elements with nothing drawn and no
/// vertical padding, which only narrow the column.
pub(crate) struct Spine<'a> {
    pub nodes: &'a [Node],
    pub x: f64,
    pub width: f64,
    pub style: Arc<Style>,
    /// The wrappers' top margins, which collapse with the content's.
    margin: Margin,
    fragments: Vec<(Arc<str>, f64)>,
    /// The innermost wrapper's link, which its content is inside.
    link: Option<Arc<Target>>,
}

impl<'a> Spine<'a> {
    pub fn find(cx: &Context, nodes: &'a [Node], x: f64, width: f64) -> Self {
        let mut spine = Spine {
            nodes,
            x,
            width,
            style: Arc::new(Style::default()),
            margin: Margin::default(),
            fragments: Vec::new(),
            link: None,
        };
        loop {
            let mut content = spine.nodes.iter().filter(|node| match node {
                Node::Text(text) => !text.text.trim().is_empty(),
                _ => true,
            });
            let (Some(Node::Element(element)), None) = (content.next(), content.next()) else {
                return spine;
            };
            let style = &element.style;
            let plain = element.display == Display::Block
                && cx.background(element).is_none()
                && style.border.iter().all(|border| border.width <= 0.)
                && cx.length(style.padding[0], spine.width) == 0.
                && cx.length(style.padding[2], spine.width) == 0.
                && style.break_inside == crate::tree::BreakInside::Auto;
            let Body::Children(children) = &element.body else {
                return spine;
            };
            if !plain {
                return spine;
            }
            let (left, width) = horizontal(cx, style, spine.width);
            let inset_left = cx.length(style.padding[3], spine.width);
            let inset_right = cx.length(style.padding[1], spine.width);
            spine.margin.add(cx.length(style.margin[0], spine.width));
            spine.x += left + inset_left;
            spine.width = (width - inset_left - inset_right).max(1.);
            if let Some(id) = &element.id {
                spine.fragments.push((id.clone(), spine.x));
            }
            if let Some(link) = &element.link {
                spine.link = Some(Arc::new(link.clone()));
            }
            spine.style = style.clone();
            spine.nodes = children;
        }
    }
}

impl Chunk {
    /// Whether it has `height` of content above `y`.
    pub fn reaches(&self, y: f64, height: f64) -> bool {
        self.first_top.is_some_and(|top| y - top >= height)
    }
}

/// A stretch of a section laid out on its own from the top of a column.
pub(crate) struct Chunk {
    flow: Flow,
    /// The margins before its first content, or `None` if it has none.
    leading: Option<Margin>,
    /// The margins after its last content, still to collapse.
    trailing: Margin,
    gap: Gap,
    y: f64,
    /// Ids after its last content, which mark the next chunk's start.
    pending: Vec<(Arc<str>, f64)>,
    /// Where its first slice's content starts, as [`Builder::first_top`].
    first_top: Option<f64>,
}

/// Stacks stretches laid out separately, collapsing the margins between
/// them as if they had been laid out together.
pub(crate) fn join(chunks: Vec<Chunk>, spine: &Spine) -> Flow {
    let mut flow = Flow::default();
    let mut y = 0.;
    let mut trailing = spine.margin;
    let mut gap = Gap::Auto;
    // Ids waiting for content, as when laying out in one go: they mark
    // the next content's first slice.
    let mut pending = spine.fragments.clone();
    for chunk in chunks {
        let Some(leading) = chunk.leading else {
            trailing.positive = trailing.positive.max(chunk.trailing.positive);
            trailing.negative = trailing.negative.min(chunk.trailing.negative);
            gap = gap.max(chunk.gap);
            pending.extend(chunk.pending);
            continue;
        };
        let offset = {
            let collapsed = Margin {
                positive: trailing.positive.max(leading.positive),
                negative: trailing.negative.min(leading.negative),
            };
            y + collapsed.total() - leading.total()
        };
        let slice = flow.slices.len();
        // Where an id waiting before the chunk's first slice would have
        // gone had the chunks been laid out as one.
        let y_first = offset + chunk.first_top.unwrap_or(leading.total());
        for (id, x) in pending.drain(..) {
            flow.fragments.push(Fragment {
                id,
                slice,
                x,
                y: y_first,
            });
        }
        flow.append(chunk.flow, offset, gap);
        y = offset + chunk.y;
        trailing = chunk.trailing;
        gap = chunk.gap;
        pending = chunk.pending;
    }
    let slice = flow.slices.len().saturating_sub(1);
    for (id, x) in pending {
        flow.fragments.push(Fragment { id, slice, x, y });
    }
    flow
}

/// A block's offset from its containing block's start and its border-box
/// width.
fn horizontal(cx: &Context, style: &Style, available: f64) -> (f64, f64) {
    let margin_left = cx.length(style.margin[3], available);
    let margin_right = cx.length(style.margin[1], available);
    let insets = cx.px(style.border[1].width)
        + cx.px(style.border[3].width)
        + cx.length(style.padding[1], available)
        + cx.length(style.padding[3], available);
    let mut content = match style.width {
        Length::Auto => None,
        width => Some(cx.length(width, available)),
    };
    if let Length::Px(_) | Length::Percent(_) = style.max_width {
        let max = cx.length(style.max_width, available);
        let auto = available - margin_left - margin_right - insets;
        let current = content.unwrap_or(auto);
        if current > max {
            content = Some(max);
        }
    }
    match content {
        None => (
            margin_left,
            (available - margin_left - margin_right).max(insets + 1.),
        ),
        Some(content) => {
            let width = content + insets;
            let left = match (style.margin[3], style.margin[1]) {
                (Length::Auto, Length::Auto) => ((available - width) / 2.).max(0.),
                (Length::Auto, _) => (available - width - margin_right).max(0.),
                _ => margin_left,
            };
            (left, width)
        }
    }
}

fn image_item(raster: Arc<Image>, rect: Rect, alt: &str, slice: usize, source: u32) -> Item {
    let (pw, ph) = raster.size();
    let transform = Affine::translate((rect.x0, rect.y0))
        * Affine::scale_non_uniform(rect.width() / f64::from(pw), rect.height() / f64::from(ph));
    let lines = if alt.trim().is_empty() {
        Vec::new()
    } else {
        let text = one_line(alt);
        vec![Line {
            glyphs: vec![(0..text.len(), rect)],
            text,
        }]
    };
    Item {
        slice,
        top: rect.y0,
        bottom: rect.y1,
        drawn_bottom: rect.y1,
        ops: vec![Op::Image(ImageOp { raster, transform })],
        lines,
        links: Vec::new(),
        image_area: rect.area(),
        parts: vec![(source, rect)],
    }
}

/// Set in the place of a part whose text isn't in the file.
const SYNTHETIC: u32 = 1 << 31;

/// Draws a list marker and returns its left and right.
fn draw_marker(
    cx: &mut Context,
    pending: &PendingMarker,
    baseline: f64,
    ops: &mut Vec<Op>,
) -> (f64, f64) {
    let size = f64::from(pending.style.font_size) * cx.scale;
    let ink = color(pending.style.color);
    let gap = size * 0.5;
    // The marker's end edge, toward the content.
    let edge = if pending.rtl {
        pending.x + gap
    } else {
        pending.x - gap
    };
    let toward = |width: f64| if pending.rtl { edge } else { edge - width };
    let width = match &pending.marker {
        Marker::None => 0.,
        Marker::Disc | Marker::Circle => {
            let radius = size * 0.17;
            let center = (toward(radius * 2.) + radius, baseline - size * 0.3);
            let circle = feuillet_page::kurbo::Circle::new(center, radius);
            let path = feuillet_page::kurbo::Shape::to_path(&circle, 0.01);
            let paint = if pending.marker == Marker::Disc {
                PathPaint::Fill(Fill::NonZero)
            } else {
                PathPaint::Stroke(Stroke::new(size * 0.07))
            };
            ops.push(Op::Path(Box::new(PathOp {
                path,
                transform: Affine::IDENTITY,
                color: ink,
                paint,
            })));
            radius * 2.
        }
        Marker::Square => {
            let side = size * 0.32;
            let x = toward(side);
            ops.push(Op::Rect {
                rect: Rect::new(
                    x,
                    baseline - size * 0.3 - side / 2.,
                    x + side,
                    baseline - size * 0.3 + side / 2.,
                ),
                color: ink,
            });
            side
        }
        Marker::Task { checked } => {
            let side = size * 0.75;
            let x = toward(side);
            let rect = Rect::new(x, baseline - side * 0.9, x + side, baseline + side * 0.1);
            let stroke = size * 0.07;
            ops.push(Op::Path(Box::new(PathOp {
                path: feuillet_page::kurbo::Shape::to_path(&rect.inset(-stroke / 2.), 0.01),
                transform: Affine::IDENTITY,
                color: ink,
                paint: PathPaint::Stroke(Stroke::new(stroke)),
            })));
            if *checked {
                let mut check = BezPath::new();
                check.move_to((rect.x0 + side * 0.2, rect.y0 + side * 0.5));
                check.line_to((rect.x0 + side * 0.42, rect.y0 + side * 0.75));
                check.line_to((rect.x0 + side * 0.82, rect.y0 + side * 0.22));
                ops.push(Op::Path(Box::new(PathOp {
                    path: check,
                    transform: Affine::IDENTITY,
                    color: ink,
                    paint: PathPaint::Stroke(Stroke::new(size * 0.1)),
                })));
            }
            side
        }
        Marker::Text(text) => {
            let mut paragraph = Paragraph::new(pending.style.clone(), 0., None);
            let style = Style {
                white_space: WhiteSpace::Pre,
                text_indent: Length::Px(0.),
                ..(*pending.style).clone()
            };
            paragraph.style = Arc::new(style);
            paragraph.spans[0].style = paragraph.style.clone();
            paragraph.push_text(text, 0..0, 0);
            let Some(shaped) = paragraph.build(cx, false) else {
                return (edge, edge);
            };
            let Some(line) = shaped.layout.lines().next() else {
                return (edge, edge);
            };
            let width = f64::from(line.metrics().advance) * cx.scale;
            let top = baseline - f64::from(line.metrics().baseline) * cx.scale;
            let item = paragraph.line_item(cx, &line, toward(width), top, 0);
            ops.extend(item.ops);
            shaped.keep(cx);
            width
        }
    };
    // Room for what is drawn past the marker's own width.
    let past = size * 0.1;
    (toward(width) - past, toward(width) + width + past)
}

/// What an inline box in a paragraph is.
enum InlineKind {
    /// The margin, border and padding at an inline element's start or end.
    Spacer,
    Image(Arc<Image>, String),
    /// A formula and its LaTeX source.
    Formula(Arc<Formula>, String),
}

struct InlineObject {
    index: usize,
    width: f64,
    height: f64,
    /// From the top; `None` puts the bottom on the baseline.
    baseline: Option<f64>,
    kind: InlineKind,
    span: u32,
}

/// An inline element's computed style and what it inherits.
struct Span {
    style: Arc<Style>,
    link: Option<Arc<Target>>,
    /// The inline elements with backgrounds it is inside, outermost first.
    backgrounds: Vec<(u32, Rgba)>,
}

/// A run of inline content gathered for parley.
struct Paragraph {
    style: Arc<Style>,
    /// The width available, which its lines wrap at and percentages are of.
    width: f64,
    text: String,
    /// `(paragraph byte, source byte, end of that text's source)` where the
    /// mapping from paragraph text to source jumps.
    map: Vec<(u32, u32, u32)>,
    /// Text ranges and their spans.
    runs: Vec<(usize, usize, u32)>,
    spans: Vec<Span>,
    objects: Vec<InlineObject>,
    /// A collapsed space waiting for more content: its source and span.
    space: Option<(u32, u32)>,
    last_source: u32,
    fragments: Vec<(Arc<str>, usize)>,
}

impl Paragraph {
    fn new(style: Arc<Style>, width: f64, link: Option<Arc<Target>>) -> Self {
        // A block's `vertical-align` places it in a table row, not its text.
        let root = if style.vertical_align == VerticalAlign::Baseline {
            style.clone()
        } else {
            Arc::new(Style {
                vertical_align: VerticalAlign::Baseline,
                ..(*style).clone()
            })
        };
        Self {
            spans: vec![Span {
                style: root,
                link,
                backgrounds: Vec::new(),
            }],
            style,
            width,
            text: String::new(),
            map: Vec::new(),
            runs: Vec::new(),
            objects: Vec::new(),
            space: None,
            last_source: 0,
            fragments: Vec::new(),
        }
    }

    fn clear(&mut self) {
        self.text.clear();
        self.map.clear();
        self.runs.clear();
        self.objects.clear();
        self.space = None;
        self.fragments.clear();
    }

    fn has_content(&self) -> bool {
        !self.text.is_empty()
    }

    fn open_span(&mut self, element: &Element, parent: u32) -> u32 {
        let parent = &self.spans[parent as usize];
        let mut backgrounds = parent.backgrounds.clone();
        let id = self.spans.len() as u32;
        if let Some(background) = element.style.background {
            backgrounds.push((id, background));
        }
        // Text inside a raised or lowered element moves with it: a child
        // on the baseline sits on its parent's shifted one.
        let style = if element.style.vertical_align == VerticalAlign::Baseline
            && parent.style.vertical_align != VerticalAlign::Baseline
        {
            Arc::new(Style {
                vertical_align: parent.style.vertical_align,
                ..(*element.style).clone()
            })
        } else {
            element.style.clone()
        };
        let span = Span {
            style,
            link: element
                .link
                .clone()
                .map(Arc::new)
                .or_else(|| parent.link.clone()),
            backgrounds,
        };
        self.spans.push(span);
        id
    }

    /// A span for a formula shown as its LaTeX source: monospace, and
    /// kept as written.
    fn open_source_span(&mut self, parent: u32) -> u32 {
        let parent = &self.spans[parent as usize];
        let style = Style {
            font_family: Arc::new([crate::tree::Family::Generic(
                crate::tree::Generic::Monospace,
            )]),
            white_space: match parent.style.white_space {
                WhiteSpace::Normal | WhiteSpace::PreLine | WhiteSpace::PreWrap => {
                    WhiteSpace::PreWrap
                }
                WhiteSpace::NoWrap | WhiteSpace::Pre => WhiteSpace::Pre,
            },
            ..(*parent.style).clone()
        };
        let span = Span {
            style: Arc::new(style),
            link: parent.link.clone(),
            backgrounds: parent.backgrounds.clone(),
        };
        self.spans.push(span);
        self.spans.len() as u32 - 1
    }

    fn push_char(&mut self, c: char, source: u32, source_end: u32, span: u32) {
        let at = self.text.len();
        let expected = self
            .map
            .last()
            .map(|&(para, src, end)| (src + (at as u32 - para), end));
        if expected != Some((source, source_end)) {
            self.map.push((at as u32, source, source_end));
        }
        self.text.push(c);
        let end = self.text.len();
        match self.runs.last_mut() {
            Some(run) if run.2 == span && run.1 == at => run.1 = end,
            _ => self.runs.push((at, end, span)),
        }
        self.last_source = source;
    }

    fn flush_space(&mut self) {
        if let Some((source, span)) = self.space.take()
            && !self.text.is_empty()
            && !self.text.ends_with('\n')
        {
            self.push_char(' ', source, source + 1, span);
        }
    }

    fn push_text(&mut self, text: &str, source: std::ops::Range<u32>, span: u32) {
        let style = self.spans[span as usize].style.clone();
        let collapse = matches!(
            style.white_space,
            WhiteSpace::Normal | WhiteSpace::NoWrap | WhiteSpace::PreLine
        );
        let newlines = matches!(
            style.white_space,
            WhiteSpace::Pre | WhiteSpace::PreWrap | WhiteSpace::PreLine
        );
        let length = source.end.saturating_sub(source.start);
        let at = |n: usize| source.start + (n as u32).min(length);
        let mut chars = text.char_indices().peekable();
        while let Some((index, c)) = chars.next() {
            let src = at(index);
            let c = if c == '\r' {
                if chars.peek().is_some_and(|(_, next)| *next == '\n') {
                    continue;
                }
                '\n'
            } else {
                c
            };
            if c == '\n' && newlines {
                self.space = None;
                self.push_char('\n', src, source.end, span);
                continue;
            }
            if collapse && matches!(c, ' ' | '\t' | '\n' | '\x0c') {
                if self.space.is_none() {
                    self.space = Some((src, span));
                }
                continue;
            }
            self.flush_space();
            if c == '\t' {
                let column = self
                    .text
                    .rsplit('\n')
                    .next()
                    .map_or(0, |l| l.chars().count());
                for _ in 0..8 - column % 8 {
                    self.push_char(' ', src, source.end, span);
                }
                continue;
            }
            match style.text_transform {
                TextTransform::None => self.push_char(c, src, source.end, span),
                TextTransform::Uppercase => {
                    for upper in c.to_uppercase() {
                        self.push_char(upper, src, source.end, span);
                    }
                }
                TextTransform::Lowercase => {
                    for lower in c.to_lowercase() {
                        self.push_char(lower, src, source.end, span);
                    }
                }
                TextTransform::Capitalize => {
                    let starts_word = !self
                        .text
                        .chars()
                        .next_back()
                        .is_some_and(|previous| previous.is_alphanumeric() || previous == '\'');
                    if starts_word {
                        for upper in c.to_uppercase() {
                            self.push_char(upper, src, source.end, span);
                        }
                    } else {
                        self.push_char(c, src, source.end, span);
                    }
                }
            }
        }
    }

    fn push_break(&mut self, span: u32) {
        self.space = None;
        let source = self.last_source;
        self.push_char('\n', source, source, span);
    }

    fn push_box(
        &mut self,
        width: f64,
        height: f64,
        baseline: Option<f64>,
        kind: InlineKind,
        span: u32,
        source: u32,
    ) {
        self.flush_space();
        let index = self.text.len();
        self.push_char('\u{FFFC}', source, source + 1, span);
        self.objects.push(InlineObject {
            index,
            width,
            height,
            baseline,
            kind,
            span,
        });
    }

    fn push_spacer(&mut self, width: f64, span: u32, source: u32) {
        if width > 0. {
            let index = self.text.len();
            self.push_char('\u{FFFC}', source, source, span);
            self.objects.push(InlineObject {
                index,
                width,
                height: 0.,
                baseline: None,
                kind: InlineKind::Spacer,
                span,
            });
        }
    }

    /// The source bytes the text in `range` came from, leaving out text
    /// that isn't in the file; `None` if none of it is.
    fn source_range(&self, range: std::ops::Range<usize>) -> Option<(u32, u32)> {
        let (from, to) = (range.start as u32, range.end as u32);
        let first = self
            .map
            .partition_point(|&(para, _, _)| para <= from)
            .saturating_sub(1);
        let mut found: Option<(u32, u32)> = None;
        for (index, &(para, src, end)) in self.map.iter().enumerate().skip(first) {
            if para >= to {
                break;
            }
            let next = self
                .map
                .get(index + 1)
                .map_or(self.text.len() as u32, |entry| entry.0)
                .min(to);
            if src >= end || next <= from {
                continue;
            }
            let start = (src + from.saturating_sub(para)).min(end);
            let stop = (src + (next - para)).min(end);
            found = Some(match found {
                Some((first, _)) => (first, stop),
                None => (start, stop),
            });
        }
        found
    }

    /// Shapes the paragraph and breaks its lines, only where it says so
    /// unless they `wrap`, in CSS pixels: the shapes stay the same at every
    /// text size.
    fn build(&mut self, cx: &mut Context, wrap: bool) -> Option<Shaped> {
        if self.text.ends_with('\n')
            && self.text.len() > 1
            && !self.text[..self.text.len() - 1].ends_with('\n')
        {
            self.text.pop();
            for run in &mut self.runs {
                run.1 = run.1.min(self.text.len());
            }
            self.runs.retain(|run| run.0 < run.1);
        }
        if self.text.is_empty() {
            return None;
        }
        let scale = cx.scale;
        let shape = cx.shapes.map(|_| Shape {
            text: self.text.clone(),
            runs: self.runs.clone(),
            styles: self.spans.iter().map(|span| span.style.clone()).collect(),
            objects: self.objects.iter().map(|o| (o.index, o.span)).collect(),
        });
        let kept = cx
            .shapes
            .zip(shape.as_ref())
            .and_then(|(shapes, shape)| shapes.take(shape));
        let mut layout = match kept {
            Some(mut layout) => {
                let boxes = layout.inline_boxes().len();
                for index in 0..boxes {
                    layout.edit_inline_box(index, |placed| {
                        let object = &self.objects[placed.id as usize];
                        placed.width = (object.width / scale) as f32;
                        placed.height = (object.height / scale) as f32;
                        placed.baseline = object.baseline.map(|y| (y / scale) as f32);
                    });
                }
                layout
            }
            None => self.shape(cx),
        };
        let root = &self.spans[0].style;
        let indent = cx.length(root.text_indent, self.width) / scale;
        layout.set_text_indent(indent as f32, IndentOptions::default());
        layout.set_alignment(
            match root.text_align {
                TextAlign::Start | TextAlign::Justify => Alignment::Start,
                TextAlign::End => Alignment::End,
                TextAlign::Left => Alignment::Left,
                TextAlign::Right => Alignment::Right,
                TextAlign::Center => Alignment::Center,
            },
            AlignmentOptions::default(),
        );
        let width = wrap.then_some((self.width / scale + FIT) as f32);
        layout.break_all_lines(width);
        // Text shaped in the placeholder has no face; U+FFFC holds an
        // inline box's place.
        let faceless = layout.lines().any(|line| {
            line.items().any(|item| match item {
                PositionedLayoutItem::GlyphRun(run) => {
                    crate::fonts::is_placeholder(run.run().font())
                        && self.text.get(run.run().text_range()).is_some_and(|text| {
                            text.chars().any(|c| !c.is_whitespace() && c != '\u{FFFC}')
                        })
                }
                PositionedLayoutItem::InlineBox(_) => false,
            })
        });
        if faceless {
            cx.fonts
                .faceless
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        Some(Shaped { layout, shape })
    }

    /// The narrowest and widest its lines can be, in points; clears it.
    fn measure(&mut self, cx: &mut Context) -> (f64, f64) {
        let Some(mut shaped) = self.build(cx, false) else {
            return (0., 0.);
        };
        let (mut min, max) = shaped.widths(cx.scale);
        let shrinking = |object: &InlineObject| {
            matches!(object.kind, InlineKind::Image(..))
                && shrinks(&self.spans[object.span as usize].style)
        };
        if self.objects.iter().any(shrinking) {
            for index in 0..self.objects.len() {
                shaped.layout.edit_inline_box(index, |placed| {
                    if shrinking(&self.objects[placed.id as usize]) {
                        placed.width = 0.;
                    }
                });
            }
            min = shaped.widths(cx.scale).0;
        }
        shaped.keep(cx);
        self.clear();
        (min, max)
    }

    fn shape(&self, cx: &mut Context) -> Layout<u32> {
        let root = self.spans[0].style.clone();
        let fallbacks = cx.fonts.fallbacks.clone();
        let mut builder = cx
            .layout
            .ranged_builder(&mut cx.fonts.context, &self.text, 1., false);
        push_style(&mut builder, &fallbacks, &root, None, None);
        for &(start, end, span) in &self.runs {
            let style = &self.spans[span as usize].style;
            push_style(
                &mut builder,
                &fallbacks,
                style,
                Some(&root),
                Some(start..end),
            );
            builder.push(StyleProperty::Brush(span), start..end);
        }
        for (id, object) in self.objects.iter().enumerate() {
            let style = &self.spans[object.span as usize].style;
            builder.push_inline_box(InlineBox {
                id: id as u64,
                index: object.index,
                width: (object.width / cx.scale) as f32,
                height: (object.height / cx.scale) as f32,
                baseline: object.baseline.map(|y| (y / cx.scale) as f32),
                vertical_align: match style.vertical_align {
                    VerticalAlign::Middle => parley::VerticalAlign::MIDDLE,
                    VerticalAlign::Sub => parley::VerticalAlign::SUB,
                    VerticalAlign::Super => parley::VerticalAlign::SUPER,
                    VerticalAlign::Baseline => parley::VerticalAlign::BASELINE,
                },
            });
        }
        let rtl = root.direction == Direction::Rtl;
        builder.set_base_direction(if rtl {
            BaseDirection::Rtl
        } else {
            BaseDirection::Ltr
        });
        builder.build(&self.text)
    }

    /// One laid-out line as an item: its glyphs, decorations, inline boxes,
    /// text layer and links, with the paragraph's top left at `(x, top)`.
    fn line_item(
        &self,
        cx: &Context,
        line: &parley::Line<'_, u32>,
        x: f64,
        top: f64,
        slice: usize,
    ) -> Item {
        let scale = cx.scale;
        let metrics = line.metrics();
        let line_top = top + f64::from(metrics.block_min_coord) * scale;
        let line_bottom = top + f64::from(metrics.block_max_coord) * scale;
        let content_top = top + f64::from(metrics.content_block_min_coord) * scale;
        let content_bottom = top + f64::from(metrics.content_block_max_coord) * scale;
        let mut backgrounds: Vec<(u32, Rgba, Rect)> = Vec::new();
        let mut links: Vec<(Rect, Arc<Target>)> = Vec::new();
        let mut glyph_ops = Vec::new();
        let mut decorations = Vec::new();
        let mut image_area = 0.;
        let mut parts = self.words(line, scale, x, content_top, content_bottom);
        // How far up and down the line draws, for pages that cut it.
        let mut drawn = (f64::INFINITY, f64::NEG_INFINITY);
        let mut extend = |span: &Span, rect: Rect, link_rect: Rect| {
            for &(id, rgba) in &span.backgrounds {
                match backgrounds.iter_mut().find(|(other, _, _)| *other == id) {
                    Some((_, _, existing)) => *existing = existing.union(rect),
                    None => backgrounds.push((id, rgba, rect)),
                }
            }
            if let Some(link) = &span.link {
                match links.iter_mut().find(|(_, other)| Arc::ptr_eq(other, link)) {
                    Some((existing, _)) => *existing = existing.union(link_rect),
                    None => links.push((link_rect, link.clone())),
                }
            }
        };
        for item in line.items() {
            match item {
                PositionedLayoutItem::GlyphRun(glyph_run) => {
                    let run = glyph_run.run();
                    let span = &self.spans[glyph_run.style().brush as usize];
                    let style = &span.style;
                    let ink = color(style.color);
                    let metrics = run.font_metrics();
                    let [ascent, descent] =
                        [metrics.ascent, metrics.descent].map(|part| f64::from(part) * scale);
                    let baseline = top + f64::from(glyph_run.baseline()) * scale;
                    let left = x + f64::from(glyph_run.offset()) * scale;
                    let right = left + f64::from(glyph_run.advance()) * scale;
                    extend(
                        span,
                        Rect::new(left, baseline - ascent, right, baseline + descent),
                        Rect::new(left, line_top, right, line_bottom),
                    );
                    let glyphs: Vec<RunGlyph> = glyph_run
                        .positioned_glyphs()
                        .map(|glyph| RunGlyph {
                            id: glyph.id,
                            x: glyph.x * scale as f32,
                            y: glyph.y * scale as f32,
                        })
                        .collect();
                    if !glyphs.is_empty() && style.color[3] > 0 {
                        drawn.0 = drawn.0.min(baseline - ascent);
                        drawn.1 = drawn.1.max(baseline + descent);
                        glyph_ops.push(Op::Glyphs(Box::new(GlyphRun {
                            font: run.font().clone(),
                            size: run.font_size() * scale as f32,
                            coords: run
                                .normalized_coords()
                                .iter()
                                .map(|coord| coord.to_bits())
                                .collect(),
                            skew: run
                                .synthesis()
                                .skew()
                                .map_or(0., |degrees| degrees.to_radians().tan()),
                            transform: Affine::translate((x, top)),
                            color: ink,
                            glyphs,
                        })));
                    }
                    if style.underline {
                        let size = (f64::from(metrics.underline_size) * scale).max(0.5);
                        let y = baseline - (f64::from(metrics.underline_offset) * scale);
                        decorations.push(Op::Rect {
                            rect: Rect::new(left, y - size / 2., right, y + size / 2.),
                            color: ink,
                        });
                    }
                    if style.line_through {
                        let size = (f64::from(metrics.strikethrough_size) * scale).max(0.5);
                        let y = baseline - (f64::from(metrics.strikethrough_offset) * scale);
                        decorations.push(Op::Rect {
                            rect: Rect::new(left, y - size / 2., right, y + size / 2.),
                            color: ink,
                        });
                    }
                }
                PositionedLayoutItem::InlineBox(placed) => {
                    let object = &self.objects[placed.id as usize];
                    let span = &self.spans[object.span as usize];
                    let rect = Rect::new(
                        x + f64::from(placed.x) * scale,
                        top + f64::from(placed.y) * scale,
                        x + f64::from(placed.x + placed.width) * scale,
                        top + f64::from(placed.y + placed.height) * scale,
                    );
                    let line_rect = Rect::new(rect.x0, line_top, rect.x1, line_bottom);
                    if !matches!(object.kind, InlineKind::Spacer) {
                        drawn = (drawn.0.min(rect.y0), drawn.1.max(rect.y1));
                        parts.push((self.place(object.index), rect));
                    }
                    match &object.kind {
                        InlineKind::Spacer => extend(
                            span,
                            Rect::new(rect.x0, content_top, rect.x1, content_bottom),
                            line_rect,
                        ),
                        InlineKind::Image(raster, _) => {
                            extend(span, rect, line_rect.union(rect));
                            let (pw, ph) = raster.size();
                            glyph_ops.push(Op::Image(ImageOp {
                                raster: raster.clone(),
                                transform: Affine::translate((rect.x0, rect.y0))
                                    * Affine::scale_non_uniform(
                                        rect.width() / f64::from(pw),
                                        rect.height() / f64::from(ph),
                                    ),
                            }));
                            image_area += rect.area();
                        }
                        InlineKind::Formula(laid, _) => {
                            extend(span, rect, line_rect.union(rect));
                            let shift = Affine::translate((rect.x0, rect.y0));
                            for op in &laid.ops {
                                let mut op = op.clone();
                                crate::flow::translate(&mut op, shift);
                                glyph_ops.push(op);
                            }
                        }
                    }
                }
            }
        }
        let marks = decorations.iter().filter_map(|op| match op {
            Op::Rect { rect, .. } => Some(*rect),
            _ => None,
        });
        for mark in backgrounds.iter().map(|&(_, _, rect)| rect).chain(marks) {
            cover(&mut parts, mark);
        }
        let mut ops: Vec<Op> = backgrounds
            .into_iter()
            .map(|(_, rgba, rect)| Op::Rect {
                rect,
                color: color(rgba),
            })
            .collect();
        ops.extend(glyph_ops);
        ops.extend(decorations);
        // Underlines and backgrounds stay within the line box.
        let drawn_bottom = if drawn.0 < drawn.1 {
            drawn.1.min(line_bottom)
        } else {
            line_top
        };
        Item {
            slice,
            top: line_top,
            bottom: line_bottom,
            drawn_bottom,
            ops,
            lines: self
                .text_line(line, scale, x, content_top, content_bottom)
                .into_iter()
                .collect(),
            links: links
                .into_iter()
                .map(|(rect, target)| (rect, (*target).clone()))
                .collect(),
            image_area,
            parts,
        }
    }

    /// Where the text at a paragraph byte is in the source, marked
    /// [`SYNTHETIC`] for text that isn't in the file.
    fn place(&self, byte: usize) -> u32 {
        let byte = byte as u32;
        let entry = self
            .map
            .partition_point(|&(para, _, _)| para <= byte)
            .saturating_sub(1);
        let Some(&(para, source, end)) = self.map.get(entry) else {
            return SYNTHETIC;
        };
        let at = source + byte.saturating_sub(para);
        if source >= end {
            at | SYNTHETIC
        } else {
            at.min(end - 1)
        }
    }

    /// The line's words and where they start in the source. A word ends at
    /// white space, an inline box, or a dash, after which a line can break.
    /// Scripts without spaces have a part for each character.
    fn words(
        &self,
        line: &parley::Line<'_, u32>,
        scale: f64,
        x: f64,
        top: f64,
        bottom: f64,
    ) -> Vec<(u32, Rect)> {
        let metrics = line.metrics();
        let mut position = x + f64::from(metrics.offset + metrics.inline_min_coord) * scale;
        // Each with its first byte and the byte after it.
        let mut words: Vec<(usize, usize, f64, f64)> = Vec::new();
        for run in line.runs() {
            for cluster in run.visual_clusters() {
                let (x0, x1) = (position, position + f64::from(cluster.advance()) * scale);
                position = x1;
                let range = cluster.text_range();
                let text = &self.text[range.clone()];
                if text.chars().all(|c| c.is_whitespace() || c == '\u{FFFC}') {
                    continue;
                }
                let joins = |byte: usize| {
                    let (before, after) = self.text.split_at(byte);
                    !before.ends_with(['-', '\u{2010}', '\u{2013}', '\u{2014}'])
                        && !before.ends_with(unspaced)
                        && !after.starts_with(unspaced)
                };
                match words.last_mut() {
                    Some(word) if word.1 == range.start && joins(range.start) => {
                        (word.1, word.3) = (range.end, x1);
                    }
                    // Right to left.
                    Some(word) if word.0 == range.end && joins(range.end) => {
                        (word.0, word.3) = (range.start, x1);
                    }
                    _ => words.push((range.start, range.end, x0, x1)),
                }
            }
        }
        // Slanted and swash glyphs reach past their advance, into the space
        // around the word.
        let reach = (bottom - top) * 0.2;
        let edges: Vec<(f64, f64)> = words.iter().map(|word| (word.2, word.3)).collect();
        words
            .iter()
            .enumerate()
            .map(|(i, &(start, _, x0, x1))| {
                let before = i
                    .checked_sub(1)
                    .map_or(reach, |i| ((x0 - edges[i].1) / 2.).clamp(0., reach));
                let after = edges
                    .get(i + 1)
                    .map_or(reach, |next| ((next.0 - x1) / 2.).clamp(0., reach));
                (
                    self.place(start),
                    Rect::new(x0 - before, top, x1 + after, bottom),
                )
            })
            .collect()
    }

    /// The line's text layer: each cluster's text and box, in text order,
    /// with one space wherever the line shows white space.
    fn text_line(
        &self,
        line: &parley::Line<'_, u32>,
        scale: f64,
        x: f64,
        top: f64,
        bottom: f64,
    ) -> Option<Line> {
        let metrics = line.metrics();
        let mut position = x + f64::from(metrics.offset + metrics.inline_min_coord) * scale;
        let mut clusters: Vec<(std::ops::Range<usize>, f64, f64)> = Vec::new();
        for run in line.runs() {
            for cluster in run.visual_clusters() {
                let advance = f64::from(cluster.advance()) * scale;
                let range = cluster.text_range();
                if !range.is_empty() {
                    clusters.push((range, position, position + advance));
                }
                position += advance;
            }
        }
        clusters.sort_by_key(|(range, _, _)| range.start);
        let mut text = String::new();
        let mut glyphs = Vec::new();
        let mut previous_end: Option<usize> = None;
        let mut space = false;
        for (range, x0, x1) in clusters {
            let piece = &self.text[range.clone()];
            if piece.chars().all(|c| c.is_whitespace()) {
                space = true;
                continue;
            }
            let object_text;
            let piece = if piece == "\u{FFFC}" {
                match self
                    .objects
                    .iter()
                    .find(|object| object.index == range.start)
                    .map(|object| &object.kind)
                {
                    Some(InlineKind::Image(_, text) | InlineKind::Formula(_, text))
                        if !text.trim().is_empty() =>
                    {
                        object_text = one_line(text);
                        &object_text
                    }
                    Some(_) => continue,
                    None => piece,
                }
            } else {
                piece
            };
            if let Some(end) = previous_end
                && (space || self.text[end..range.start.max(end)].contains(char::is_whitespace))
                && !text.is_empty()
            {
                text.push(' ');
            }
            space = false;
            let start = text.len();
            text.push_str(piece);
            glyphs.push((start..text.len(), Rect::new(x0, top, x1.max(x0), bottom)));
            previous_end = Some(range.end);
        }
        (!glyphs.is_empty()).then_some(Line { text, glyphs })
    }
}

/// Text written over several lines as one line of searchable text: its
/// runs of white space each one space.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Room past a line's width, in CSS pixels, so rounding doesn't break a line
/// that just fits.
const FIT: f64 = 0.005;

/// Pushes the parley properties of `style` that differ from `root` (all of
/// them when `root` is `None`), on `range` or as defaults.
fn push_style(
    builder: &mut RangedBuilder<'_, u32>,
    fallbacks: &[Arc<str>],
    style: &Style,
    root: Option<&Style>,
    range: Option<std::ops::Range<usize>>,
) {
    let mut push = |property: StyleProperty<'static, u32>| match &range {
        Some(range) => builder.push(property, range.clone()),
        None => builder.push_default(property),
    };
    let differs = |f: &dyn Fn(&Style) -> bool| root.is_none_or(|root| !f(root));
    if differs(&|root| root.font_family == style.font_family) {
        push(StyleProperty::FontFamily(families(
            fallbacks,
            &style.font_family,
        )));
    }
    if differs(&|root| root.font_size == style.font_size) {
        push(StyleProperty::FontSize(style.font_size));
    }
    if differs(&|root| root.font_weight == style.font_weight) {
        push(StyleProperty::FontWeight(parley::FontWeight::new(
            f32::from(style.font_weight.clamp(1, 1000)),
        )));
    }
    if differs(&|root| root.font_style == style.font_style) {
        push(StyleProperty::FontStyle(font_style(style.font_style)));
    }
    if differs(&|root| root.line_height == style.line_height) {
        push(StyleProperty::LineHeight(match style.line_height {
            LineHeight::Normal => parley::LineHeight::NORMAL,
            LineHeight::Factor(factor) => parley::LineHeight::FontSizeRelative(factor),
            LineHeight::Px(px) => parley::LineHeight::Absolute(px),
        }));
    }
    if differs(&|root| root.letter_spacing == style.letter_spacing) {
        push(StyleProperty::LetterSpacing(style.letter_spacing));
    }
    if differs(&|root| root.word_spacing == style.word_spacing) {
        push(StyleProperty::WordSpacing(style.word_spacing));
    }
    if differs(&|root| root.language == style.language) {
        push(StyleProperty::Locale(
            style
                .language
                .as_deref()
                .and_then(|tag| parley::Language::parse(tag).ok()),
        ));
    }
    if differs(&|root| root.white_space == style.white_space) {
        let (wrap, collapse) = match style.white_space {
            WhiteSpace::Normal | WhiteSpace::PreLine => {
                (TextWrapMode::Wrap, WhiteSpaceCollapse::Collapse)
            }
            WhiteSpace::NoWrap => (TextWrapMode::NoWrap, WhiteSpaceCollapse::Collapse),
            WhiteSpace::Pre => (TextWrapMode::NoWrap, WhiteSpaceCollapse::Preserve),
            WhiteSpace::PreWrap => (TextWrapMode::Wrap, WhiteSpaceCollapse::Preserve),
        };
        push(StyleProperty::TextWrapMode(wrap));
        push(StyleProperty::WhiteSpaceCollapse(collapse));
    }
    if differs(&|root| root.vertical_align == style.vertical_align) {
        push(StyleProperty::VerticalAlign(match style.vertical_align {
            VerticalAlign::Sub => parley::VerticalAlign::SUB,
            VerticalAlign::Super => parley::VerticalAlign::SUPER,
            VerticalAlign::Baseline | VerticalAlign::Middle => parley::VerticalAlign::BASELINE,
        }));
    }
    if root.is_none() {
        push(StyleProperty::OverflowWrap(OverflowWrap::BreakWord));
        push(StyleProperty::Brush(0));
    }
}

/// A table's rows and cells placed on its grid.
struct Grid<'a> {
    rows: Vec<&'a Element>,
    cells: Vec<GridCell<'a>>,
    columns: usize,
    /// The cell covering each slot, row by row, each row only as long as
    /// its last covered slot.
    owners: Vec<Vec<Option<u32>>>,
}

struct GridCell<'a> {
    element: &'a Element,
    row: usize,
    column: usize,
    rows: usize,
    columns: usize,
}

/// The most columns a table has, as HTML caps `colspan`; cells past it
/// are left out.
const MAX_COLUMNS: usize = 1000;
/// The most slots `rowspan`s may cover in all; past it, cells span one row.
const MAX_SLOTS: usize = 1 << 21;

impl<'a> Grid<'a> {
    fn new(children: &'a [Node]) -> Self {
        let rows: Vec<&Element> = children
            .iter()
            .filter_map(|node| match node {
                Node::Element(element) if matches!(element.display, Display::TableRow { .. }) => {
                    Some(element)
                }
                _ => None,
            })
            .collect();
        let mut owners: Vec<Vec<Option<u32>>> = vec![Vec::new(); rows.len()];
        let mut cells = Vec::new();
        let mut slots = 0;
        for (row_index, row) in rows.iter().enumerate() {
            let Body::Children(children) = &row.body else {
                continue;
            };
            let mut column = 0;
            for node in children {
                let Node::Element(element) = node else {
                    continue;
                };
                let (columns, spanned_rows) = match element.display {
                    Display::TableCell { columns, rows } => {
                        (usize::from(columns.max(1)), usize::from(rows.max(1)))
                    }
                    _ => (1, 1),
                };
                while owners[row_index].get(column).is_some_and(Option::is_some) {
                    column += 1;
                }
                if column >= MAX_COLUMNS {
                    break;
                }
                let columns = columns.min(MAX_COLUMNS - column);
                let mut spanned_rows = spanned_rows.min(rows.len() - row_index);
                if spanned_rows > 1 {
                    slots += spanned_rows * (column + columns);
                    if slots > MAX_SLOTS {
                        spanned_rows = 1;
                    }
                }
                let index = cells.len() as u32;
                for slot_row in owners.iter_mut().skip(row_index).take(spanned_rows) {
                    if slot_row.len() < column + columns {
                        slot_row.resize(column + columns, None);
                    }
                    for slot in &mut slot_row[column..column + columns] {
                        *slot = Some(index);
                    }
                }
                cells.push(GridCell {
                    element,
                    row: row_index,
                    column,
                    rows: spanned_rows,
                    columns,
                });
                column += columns;
            }
        }
        let columns = owners.iter().map(Vec::len).max().unwrap_or(0);
        Self {
            rows,
            cells,
            columns,
            owners,
        }
    }

    /// The cell covering a slot, if any.
    fn owner(&self, row: usize, column: usize) -> Option<usize> {
        self.owners
            .get(row)?
            .get(column)
            .copied()
            .flatten()
            .map(|cell| cell as usize)
    }
}

/// Collapsed borders: each grid edge drawn once, the wider winning, worked
/// out for the edges a cell asks about.
struct Edges<'g, 'a> {
    grid: &'g Grid<'a>,
    /// The table's own borders, top, right, bottom, left.
    table: [(f64, Color); 4],
    scale: f64,
}

impl<'g, 'a> Edges<'g, 'a> {
    fn new(grid: &'g Grid<'a>, cx: &Context, table: &Style) -> Self {
        Self {
            grid,
            table: [0, 1, 2, 3].map(|side| {
                let border = table.border[side];
                (cx.px(border.width), color(border.color))
            }),
            scale: cx.scale,
        }
    }

    fn border(&self, cell: usize, side: usize) -> (f64, Color) {
        let border = self.grid.cells[cell].element.style.border[side];
        (f64::from(border.width) * self.scale, color(border.color))
    }

    fn wider(a: (f64, Color), b: (f64, Color)) -> (f64, Color) {
        if b.0 > a.0 { b } else { a }
    }

    /// The edge above `row` (below the last row at `rows`) at `column`.
    fn horizontal(&self, row: usize, column: usize) -> (f64, Color) {
        let rows = self.grid.rows.len();
        let up = (row > 0)
            .then(|| self.grid.owner(row - 1, column))
            .flatten();
        let down = (row < rows).then(|| self.grid.owner(row, column)).flatten();
        if up.is_some() && up == down {
            return (0., Color::TRANSPARENT);
        }
        let outer = (row == 0)
            .then_some(self.table[0])
            .or_else(|| (row == rows).then_some(self.table[2]));
        [
            up.map(|cell| self.border(cell, 2)),
            down.map(|cell| self.border(cell, 0)),
            outer,
        ]
        .into_iter()
        .flatten()
        .reduce(Self::wider)
        .unwrap_or((0., Color::TRANSPARENT))
    }

    /// The edge left of `column` (right of the last at `columns`) in `row`.
    fn vertical(&self, row: usize, column: usize) -> (f64, Color) {
        let columns = self.grid.columns;
        let left = (column > 0)
            .then(|| self.grid.owner(row, column - 1))
            .flatten();
        let right = (column < columns)
            .then(|| self.grid.owner(row, column))
            .flatten();
        if left.is_some() && left == right {
            return (0., Color::TRANSPARENT);
        }
        let outer = (column == 0)
            .then_some(self.table[3])
            .or_else(|| (column == columns).then_some(self.table[1]));
        [
            left.map(|cell| self.border(cell, 1)),
            right.map(|cell| self.border(cell, 3)),
            outer,
        ]
        .into_iter()
        .flatten()
        .reduce(Self::wider)
        .unwrap_or((0., Color::TRANSPARENT))
    }

    /// The widest of a cell's edges on each side, top, right, bottom, left.
    fn around(&self, cell: &GridCell) -> [(f64, Color); 4] {
        let last_row = cell.row + cell.rows;
        let last_column = cell.column + cell.columns;
        let widest = |edges: &mut dyn Iterator<Item = (f64, Color)>| {
            edges.fold((0., Color::TRANSPARENT), Self::wider)
        };
        [
            widest(&mut (cell.column..last_column).map(|c| self.horizontal(cell.row, c))),
            widest(&mut (cell.row..last_row).map(|r| self.vertical(r, last_column))),
            widest(&mut (cell.column..last_column).map(|c| self.horizontal(last_row, c))),
            widest(&mut (cell.row..last_row).map(|r| self.vertical(r, cell.column))),
        ]
    }

    /// The borders a cell draws: its top and left edges always, its right
    /// and bottom ones at the table's edge, so each edge is drawn once.
    fn cell_borders(&self, cell: &GridCell) -> [(f64, Color); 4] {
        let none = (0., Color::TRANSPARENT);
        let [top, right, bottom, left] = self.around(cell);
        let bottom = if cell.row + cell.rows == self.grid.rows.len() {
            bottom
        } else {
            none
        };
        let right = if cell.column + cell.columns == self.grid.columns {
            right
        } else {
            none
        };
        [top, right, bottom, left]
    }

    /// Half of each edge around a cell: the part inside it.
    fn half(&self, cell: &GridCell) -> [f64; 4] {
        self.around(cell).map(|(width, _)| width / 2.)
    }
}

fn cell_insets(cx: &Context, cell: &GridCell, edges: Option<&Edges>, space: f64) -> [f64; 4] {
    let style = &cell.element.style;
    let borders = match edges {
        Some(edges) => edges.half(cell),
        None => [0, 1, 2, 3].map(|side| cx.px(style.border[side].width)),
    };
    [0, 1, 2, 3].map(|side| borders[side] + cx.length(style.padding[side], space))
}

/// The minimum and maximum widths of a table's columns, from its cells'.
/// Percentages of the table's width are of `table`, or of 0 before that is
/// known; `space` is the most it can be.
fn column_widths(
    cx: &mut Context,
    grid: &Grid,
    edges: Option<&Edges>,
    space: f64,
    table: f64,
) -> (Vec<f64>, Vec<f64>) {
    let mut min = vec![0f64; grid.columns];
    let mut max = vec![0f64; grid.columns];
    let mut measured = Vec::with_capacity(grid.cells.len());
    for cell in &grid.cells {
        if cx.stop.load(Ordering::Relaxed) {
            return (min, max);
        }
        let insets = cell_insets(cx, cell, edges, table);
        let (mut low, mut high) = match &cell.element.body {
            Body::Children(nodes) => intrinsic(cx, nodes, &cell.element.style, space),
            _ => (0., 0.),
        };
        if let Length::Px(_) | Length::Percent(_) = cell.element.style.width {
            let width = cx.length(cell.element.style.width, table);
            low = low.max(width);
            high = high.max(width).max(low);
        }
        low += insets[1] + insets[3];
        high += insets[1] + insets[3];
        measured.push((low, high.max(low)));
    }
    let mut order: Vec<usize> = (0..grid.cells.len()).collect();
    order.sort_by_key(|&index| grid.cells[index].columns);
    for index in order {
        let cell = &grid.cells[index];
        let (low, high) = measured[index];
        let columns = cell.column..cell.column + cell.columns;
        let have_min: f64 = min[columns.clone()].iter().sum();
        let have_max: f64 = max[columns.clone()].iter().sum();
        let count = cell.columns as f64;
        if low > have_min {
            let extra = (low - have_min) / count;
            min[columns.clone()].iter_mut().for_each(|w| *w += extra);
        }
        if high > have_max {
            let extra = (high - have_max) / count;
            max[columns.clone()].iter_mut().for_each(|w| *w += extra);
        }
    }
    for (low, high) in min.iter().zip(max.iter_mut()) {
        *high = high.max(*low);
    }
    (min, max)
}

/// The minimum and maximum content widths of a block's children, which have
/// `space` at most.
fn intrinsic(cx: &mut Context, nodes: &[Node], style: &Arc<Style>, space: f64) -> (f64, f64) {
    let mut widths = (0., 0.);
    let mut paragraph = Paragraph::new(style.clone(), space, None);
    for node in nodes {
        measure(cx, node, &mut paragraph, 0, &mut widths);
    }
    widen(&mut widths, paragraph.measure(cx));
    widths
}

fn widen(widths: &mut (f64, f64), (low, high): (f64, f64)) {
    widths.0 = widths.0.max(low);
    widths.1 = widths.1.max(high);
}

/// Measures a node: a block ends the paragraph, which resumes after it, as
/// when they are laid out.
fn measure(
    cx: &mut Context,
    node: &Node,
    paragraph: &mut Paragraph,
    span: u32,
    widths: &mut (f64, f64),
) {
    match node {
        Node::Text(text) => paragraph.push_text(&text.text, text.source.clone(), span),
        Node::Break => paragraph.push_break(span),
        Node::Element(element) if element.display == Display::Inline => {
            let span = paragraph.open_span(element, span);
            match &element.body {
                Body::Children(children) => {
                    for child in children {
                        measure(cx, child, paragraph, span, widths);
                    }
                }
                Body::Image(image) => match cx.image(&image.source) {
                    Some(raster) => {
                        let (w, h) = cx.image_size(&element.style, raster.size(), f64::MAX, false);
                        paragraph.push_box(
                            w,
                            h,
                            None,
                            InlineKind::Image(raster, image.alt.clone()),
                            span,
                            element.source,
                        );
                    }
                    None => paragraph.push_text(&image.alt, 0..0, span),
                },
                Body::Math(math) => match formula(cx, &math.tex, math.display, &element.style) {
                    Some(laid) => paragraph.push_box(
                        laid.width,
                        laid.height + laid.depth,
                        Some(laid.height),
                        InlineKind::Formula(laid, math.tex.clone()),
                        span,
                        element.source,
                    ),
                    None => {
                        let span = paragraph.open_source_span(span);
                        paragraph.push_text(&math.tex, 0..0, span)
                    }
                },
            }
        }
        Node::Element(element) => {
            widen(widths, paragraph.measure(cx));
            widen(widths, block_widths(cx, element, paragraph.width));
        }
    }
}

/// A block's minimum and maximum widths, with its margins.
fn block_widths(cx: &mut Context, element: &Element, space: f64) -> (f64, f64) {
    let style = &element.style;
    let mut shrinkable = false;
    let (mut low, mut high) = match (&element.body, &element.display) {
        (Body::Image(image), _) => match cx.image(&image.source) {
            Some(raster) => {
                shrinkable = shrinks(style);
                let (w, _) = cx.image_size(style, raster.size(), f64::MAX, false);
                (w, w)
            }
            None => {
                let mut paragraph = Paragraph::new(style.clone(), space, None);
                paragraph.push_text(&image.alt, 0..0, 0);
                paragraph.measure(cx)
            }
        },
        (Body::Children(children), Display::Table { collapse }) => {
            let grid = Grid::new(children);
            let edges = collapse.then(|| Edges::new(&grid, cx, style));
            let (min, max) = column_widths(cx, &grid, edges.as_ref(), space, 0.);
            (min.iter().sum(), max.iter().sum())
        }
        (Body::Children(children), _) => intrinsic(cx, children, style, space),
        (Body::Math(math), _) => match formula(cx, &math.tex, math.display, style) {
            Some(laid) => (laid.width, laid.width),
            None => {
                let mut paragraph = Paragraph::new(style.clone(), space, None);
                let span = paragraph.open_source_span(0);
                paragraph.push_text(&math.tex, 0..0, span);
                paragraph.measure(cx)
            }
        },
    };
    if let Length::Px(px) = style.width {
        low = low.max(cx.px(px));
        high = low;
    }
    if let Length::Px(px) = style.max_width {
        low = low.min(cx.px(px));
        high = high.min(cx.px(px));
    }
    if shrinkable {
        low = 0.;
    }
    let extra = cx.length(style.margin[1], 0.)
        + cx.length(style.margin[3], 0.)
        + cx.px(style.border[1].width)
        + cx.px(style.border[3].width)
        + cx.length(style.padding[1], 0.)
        + cx.length(style.padding[3], 0.);
    (low + extra, high + extra)
}

/// Whether a picture shrinks with its column: its width, or the most that
/// can be, is a percentage.
fn shrinks(style: &Style) -> bool {
    matches!(style.width, Length::Percent(_)) || matches!(style.max_width, Length::Percent(_))
}

/// Whether a character is of a script that breaks lines without spaces:
/// Chinese, Japanese, Thai, Lao, Burmese and Khmer.
fn unspaced(c: char) -> bool {
    matches!(c,
        '\u{E00}'..='\u{EFF}' | '\u{1000}'..='\u{109F}' | '\u{1780}'..='\u{17FF}'
        | '\u{3000}'..='\u{30FF}' | '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}'
        | '\u{F900}'..='\u{FAFF}' | '\u{FF00}'..='\u{FFEF}' | '\u{20000}'..='\u{3FFFF}')
}

/// Widens a line's parts to take in all of a background or an underline
/// behind them, with the spaces between words and the padding at its ends.
fn cover(parts: &mut [(u32, Rect)], mark: Rect) {
    let mut over: Vec<&mut Rect> = parts
        .iter_mut()
        .map(|(_, rect)| rect)
        .filter(|rect| rect.x0 < mark.x1 && rect.x1 > mark.x0)
        .collect();
    over.sort_by(|a, b| a.x0.total_cmp(&b.x0));
    let starts: Vec<f64> = over.iter().skip(1).map(|rect| rect.x0).collect();
    let ends = starts.into_iter().chain([mark.x1]);
    if let Some(first) = over.first_mut() {
        first.x0 = first.x0.min(mark.x0);
    }
    for (rect, end) in over.into_iter().zip(ends) {
        rect.x1 = rect.x1.max(end);
        rect.y0 = rect.y0.min(mark.y0);
        rect.y1 = rect.y1.max(mark.y1);
    }
}
