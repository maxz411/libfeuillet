//! A laid-out document as a [`Source`].

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use feuillet_page::kurbo::{Affine, Point, Rect, Size, Vec2};
use feuillet_page::peniko::{Color, FontData};
use feuillet_page::{
    Action, Destination, DisplayList, Format, LayoutOptions, Link, Location, Op, OutlineEntry,
    Part, PartKey, PartKind, Source, TextLayer,
};

use crate::flow::{Decoration, Flow, PageRange, translate};
use crate::fonts::Fonts;
use crate::layout::Shapes;
use crate::tree::{Section, Target};
use crate::{Content, Heading};

/// One section laid out and cut into pages.
pub(crate) struct SectionPages {
    pub flow: Flow,
    pub pages: Vec<PageRange>,
    /// The size of each page, or with `continuous` the width and the
    /// height of a page laid out with margins.
    pub size: Size,
    /// Where the column's top left sits on a page.
    pub origin: Point,
    /// The pages tile the column, each as tall as its share of it, with
    /// the top margin only on the first and the bottom one only on the last.
    pub continuous: bool,
    /// The bottom margin, which with `continuous` only the last page has.
    pub bottom: f64,
    /// The page each anchor is on, by anchor index.
    pub anchor_pages: Vec<usize>,
    /// Anchor indices sorted by source offset.
    pub by_source: Vec<usize>,
    pub fragments: HashMap<Arc<str>, (usize, Point)>,
    /// A fixed-layout page, clipped to its size.
    pub fixed: bool,
    /// Fills the whole page: the root's or body's background.
    pub background: Option<Color>,
}

impl SectionPages {
    pub fn new(
        flow: Flow,
        pages: Vec<PageRange>,
        size: Size,
        origin: Point,
        fixed: bool,
        continuous: bool,
        bottom: f64,
    ) -> Self {
        let page_of = |slice: usize, y: f64| {
            if continuous {
                return pages[1..].partition_point(|page| page.start <= y + 0.01);
            }
            let first = pages.partition_point(|page| page.slices.end <= slice);
            (first..pages.len())
                .find(|&index| {
                    let page = &pages[index];
                    page.slices.start <= slice && (!page.clip || y < page.end - 0.01)
                })
                .unwrap_or(pages.len() - 1)
        };
        let anchor_pages: Vec<usize> = flow
            .anchors
            .iter()
            .map(|anchor| page_of(anchor.slice, anchor.y))
            .collect();
        let by_source = flow.by_source();
        let fragment_pages: Vec<usize> = flow
            .fragments
            .iter()
            .map(|fragment| page_of(fragment.slice, fragment.y))
            .collect();
        let mut pages = Self {
            flow,
            pages,
            size,
            origin,
            continuous,
            bottom,
            anchor_pages,
            by_source,
            fragments: HashMap::new(),
            fixed,
            background: None,
        };
        for (fragment, &page) in pages.flow.fragments.iter().zip(&fragment_pages) {
            let point = pages.point(page, fragment.x, fragment.y);
            pages
                .fragments
                .entry(fragment.id.clone())
                .or_insert((page, point));
        }
        // A reflowing section with nothing to show (an empty navigation
        // document, a page of only white space) takes no page; links to it go
        // to the next section's first page.
        if !fixed && pages.flow.items.is_empty() && pages.flow.decorations.is_empty() {
            pages.pages.clear();
            pages.fragments.clear();
        }
        pages
    }

    /// A section left out of the layout, which has no pages.
    pub fn empty() -> Self {
        let flow = Flow::default();
        let pages = flow.paginate(0.);
        Self::new(flow, pages, Size::ZERO, Point::ZERO, false, false, 0.)
    }

    /// The height of the pages from a place in the source on, but for what
    /// its own page has before it, and the same without the last page, which
    /// more of the section could change.
    pub fn heights_from(&self, offset: u32) -> (f64, f64) {
        let (page, above) = match self.flow.anchor_at(&self.by_source, offset) {
            Some(anchor) if !self.pages.is_empty() => {
                let page = self.anchor_pages[anchor];
                (page, self.point(page, 0., self.flow.anchors[anchor].y).y)
            }
            _ => (0, 0.),
        };
        let heights = (page..self.pages.len()).map(|p| self.size(p).height);
        let (height, last) = heights.fold((0., 0.), |(sum, _), height| (sum + height, height));
        (height - above, height - last - above)
    }

    /// How far down a page the column's share of it starts.
    fn top(&self, page: usize) -> f64 {
        if self.continuous && page > 0 {
            0.
        } else {
            self.origin.y
        }
    }

    /// A page's size: with `continuous`, as tall as its share of the column
    /// and the margins it has.
    fn size(&self, page: usize) -> Size {
        if !self.continuous {
            return self.size;
        }
        let range = &self.pages[page];
        let mut height = self.top(page) + range.end - range.start;
        if page + 1 == self.pages.len() {
            height += self.bottom;
        }
        Size::new(self.size.width, height)
    }

    /// Where a page shows a box, in the page's points, and its borders there.
    fn placed(&self, page: usize, decoration: &Decoration) -> Option<(Rect, [(f64, Color); 4])> {
        let range = &self.pages[page];
        let dy = self.top(page) - range.start;
        let rect = decoration.rect;
        // Half of a collapsed table's border hangs past its first and last
        // rows. A cut right at a row leaves its borders whole, on the row's
        // page.
        let [above, below] = if self.continuous {
            [0.01; 2]
        } else {
            [0, 2].map(|side| decoration.borders[side].0 / 2. + 0.01)
        };
        if rect.y1 <= range.start + below || rect.y0 >= range.end - above || rect.is_zero_area() {
            return None;
        }
        let cut_top = !self.continuous && rect.y0 < range.start - above;
        let cut_bottom = !self.continuous && rect.y1 > range.end + below;
        let top = if cut_top { range.start } else { rect.y0 };
        let bottom = if cut_bottom { range.end } else { rect.y1 };
        let mut borders = decoration.borders;
        if cut_top {
            borders[0].0 = 0.;
        }
        if cut_bottom {
            borders[2].0 = 0.;
        }
        Some((Rect::new(rect.x0, top + dy, rect.x1, bottom + dy), borders))
    }

    fn point(&self, page: usize, x: f64, y: f64) -> Point {
        Point::new(x, (y - self.pages[page].start).max(0.) + self.top(page))
    }
}

pub(crate) struct FlowSource {
    pub content: Arc<dyn Content>,
    pub format: Format,
    pub options: LayoutOptions,
    pub host_fonts: Vec<FontData>,
    /// Kept by relayouts, so pictures already decoded are found again.
    pub document: u64,
    pub sections: Vec<SectionPages>,
    /// The global index of each section's first page, and the page count
    /// at the end.
    pub starts: Vec<usize>,
    pub outline: Vec<OutlineEntry>,
    pub reflows: bool,
    near: Mutex<Near>,
    shapes: Shapes,
}

/// What laying out near a place reads again each time.
#[derive(Default)]
struct Near {
    fonts: Option<Fonts>,
    sections: Vec<(usize, Arc<Section>)>,
}

/// Holds a few sections already parsed.
struct Parsed<'a> {
    content: &'a dyn Content,
    near: &'a Mutex<Near>,
}

impl Parsed<'_> {
    fn section(&self, index: usize) -> Arc<Section> {
        const KEPT: usize = 4;
        if let Ok(near) = self.near.lock()
            && let Some((_, section)) = near.sections.iter().find(|(i, _)| *i == index)
        {
            return section.clone();
        }
        let section = self.content.section(index);
        if let Ok(mut near) = self.near.lock() {
            if near.sections.len() >= KEPT {
                near.sections.remove(0);
            }
            near.sections.push((index, section.clone()));
        }
        section
    }
}

impl FlowSource {
    pub fn new(
        content: Arc<dyn Content>,
        options: LayoutOptions,
        host_fonts: Vec<FontData>,
        sections: Vec<SectionPages>,
        document: u64,
    ) -> Self {
        let mut source = Self::without_contents(content, options, host_fonts, sections, document);
        source.outline = source.headings(&source.content.contents());
        source
    }

    fn without_contents(
        content: Arc<dyn Content>,
        options: LayoutOptions,
        host_fonts: Vec<FontData>,
        sections: Vec<SectionPages>,
        document: u64,
    ) -> Self {
        let reflows = sections.iter().any(|section| !section.fixed);
        let mut sections = sections;
        if sections.iter().all(|section| section.pages.is_empty()) {
            // A document always has a page, if only a blank one.
            let first = &mut sections[0];
            first.pages = if first.continuous {
                first.flow.tile(first.size.height)
            } else {
                first.flow.paginate(first.size.height)
            };
        }
        let mut starts = Vec::with_capacity(sections.len() + 1);
        let mut total = 0;
        for section in &sections {
            starts.push(total);
            total += section.pages.len();
        }
        starts.push(total);
        Self {
            format: content.format(),
            content,
            options,
            host_fonts,
            document,
            sections,
            starts,
            outline: Vec::new(),
            reflows,
            near: Mutex::default(),
            shapes: Shapes::default(),
        }
    }

    /// What a page draws, with or without its backgrounds and borders.
    fn list(&self, page: usize, boxes: bool) -> DisplayList {
        let (section, local) = self.section_of(page);
        let pages = &self.sections[section];
        let range = &pages.pages[local];
        let top = pages.top(local);
        let size = pages.size(local);
        let dy = top - range.start;
        let shift = Affine::translate((0., dy));
        let mut ops = Vec::new();
        // What carries on past a continuous piece is drawn past its edges, so
        // it covers their pixels whole. Nothing shows off the page.
        if boxes && let Some(color) = pages.background {
            let past = if pages.continuous { 16. } else { 0. };
            ops.push(Op::Rect {
                rect: Rect::new(0., -past, size.width, size.height + past),
                color,
            });
        }
        let clip = pages.fixed || range.clip && !pages.continuous;
        if clip {
            let bottom = if pages.fixed {
                size.height
            } else {
                top + range.end - range.start
            };
            ops.push(Op::PushClip(Rect::new(0., top, size.width, bottom)));
        }
        for decoration in &pages.flow.decorations {
            let Some((rect, [t, r, b, l])) =
                boxes.then(|| pages.placed(local, decoration)).flatten()
            else {
                continue;
            };
            if let Some(background) = decoration.background {
                ops.push(Op::Rect {
                    rect,
                    color: background,
                });
            }
            let mut side = |width: f64, color: Color, rect: Rect| {
                if width > 0. && color.components[3] > 0. {
                    ops.push(Op::Rect { rect, color });
                }
            };
            side(
                t.0,
                t.1,
                Rect::new(rect.x0, rect.y0, rect.x1, rect.y0 + t.0),
            );
            side(
                b.0,
                b.1,
                Rect::new(rect.x0, rect.y1 - b.0, rect.x1, rect.y1),
            );
            side(
                l.0,
                l.1,
                Rect::new(rect.x0, rect.y0, rect.x0 + l.0, rect.y1),
            );
            side(
                r.0,
                r.1,
                Rect::new(rect.x1 - r.0, rect.y0, rect.x1, rect.y1),
            );
        }
        for item in pages.flow.items_in(&range.slices) {
            // What overhangs a cut in a continuous column is drawn on both
            // sides of it.
            let overhang = if pages.continuous {
                item.overhang()
            } else {
                0.
            };
            if !range.reaches(item, overhang) {
                continue;
            }
            for op in &item.ops {
                let mut op = op.clone();
                translate(&mut op, shift);
                ops.push(op);
            }
        }
        if clip {
            ops.push(Op::PopClip);
        }
        DisplayList { ops }
    }

    fn section_of(&self, page: usize) -> (usize, usize) {
        let section = self.starts.partition_point(|&start| start <= page) - 1;
        let section = section.min(self.sections.len() - 1);
        (section, page - self.starts[section])
    }

    fn headings(&self, headings: &[Heading]) -> Vec<OutlineEntry> {
        let mut entries = Vec::new();
        for heading in headings {
            let children = self.headings(&heading.children);
            let title = heading
                .title
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if title.is_empty() {
                entries.extend(children);
                continue;
            }
            entries.push(OutlineEntry {
                title,
                destination: heading.target.as_ref().and_then(|t| self.target(t)),
                children,
            });
        }
        entries
    }

    fn target(&self, target: &Target) -> Option<Destination> {
        let Target::Internal { section, id } = target else {
            return None;
        };
        let index = *section as usize;
        let pages = self.sections.get(index)?;
        if let Some(id) = id
            && let Some(&(page, point)) = pages.fragments.get(id)
        {
            return Some(Destination {
                page: self.starts[index] + page,
                point: Some(point),
            });
        }
        Some(Destination {
            page: self.first_page(index),
            point: None,
        })
    }

    /// A section's first page, or the next shown one's for a section that
    /// takes none.
    fn first_page(&self, section: usize) -> usize {
        self.starts[section].min(self.page_count() - 1)
    }

    fn end(&self) -> Destination {
        let page = self.page_count() - 1;
        Destination {
            page,
            point: Some(Point::new(0., self.page_size(page).height)),
        }
    }
}

/// How far down a fixed page an offset in it is.
fn fraction_down(offset: u32) -> f64 {
    f64::from(offset.min(65535)) / 65536.
}

impl Source for FlowSource {
    fn format(&self) -> Format {
        self.format
    }

    fn page_count(&self) -> usize {
        *self.starts.last().expect("starts has an end")
    }

    fn page_size(&self, page: usize) -> Size {
        let (section, local) = self.section_of(page);
        self.sections[section].size(local)
    }

    fn drawing(&self, page: usize) -> DisplayList {
        self.list(page, true)
    }

    fn ink(&self, page: usize) -> DisplayList {
        self.list(page, false)
    }

    fn parts(&self, page: usize) -> Vec<Part> {
        let (section, local) = self.section_of(page);
        let pages = &self.sections[section];
        let range = &pages.pages[local];
        let dy = Vec2::new(0., pages.top(local) - range.start);
        let part = |place, bounds, kind| Part {
            key: PartKey {
                section: section as u32,
                place,
            },
            bounds,
            kind,
        };
        let mut parts = Vec::new();
        if let Some(color) = pages.background {
            parts.push(part(
                u32::MAX,
                pages.size(local).to_rect(),
                PartKind::Box {
                    background: Some(color),
                    borders: [(0., Color::TRANSPARENT); 4],
                },
            ));
        }
        for decoration in &pages.flow.decorations {
            if let Some((rect, borders)) = pages.placed(local, decoration) {
                let kind = PartKind::Box {
                    background: decoration.background,
                    borders,
                };
                parts.push(part(decoration.source, rect, kind));
            }
        }
        for item in pages.flow.items_in(&range.slices) {
            if range.shows(item) {
                parts.extend(
                    item.parts
                        .iter()
                        .map(|&(place, rect)| part(place, rect + dy, PartKind::Ink)),
                );
            }
        }
        parts
    }

    fn text(&self, page: usize) -> TextLayer {
        let (section, local) = self.section_of(page);
        let pages = &self.sections[section];
        let range = &pages.pages[local];
        let dy = pages.top(local) - range.start;
        let mut layer = TextLayer::default();
        let mut image_area = 0.;
        for item in pages.flow.items_in(&range.slices) {
            if !range.shows(item) {
                continue;
            }
            image_area += item.image_area;
            if range.owns(item) {
                layer
                    .lines
                    .extend(item.lines.iter().filter_map(|line| line.to_text_line(dy)));
            }
        }
        layer.image_fraction = (image_area / pages.size(local).area()).min(1.);
        layer
    }

    fn links(&self, page: usize) -> Vec<Link> {
        let (section, local) = self.section_of(page);
        let pages = &self.sections[section];
        let range = &pages.pages[local];
        let top = pages.top(local);
        let size = pages.size(local);
        let dy = top - range.start;
        // What the page shows of the column, clipped as it is drawn.
        let bounds = if range.clip {
            Rect::new(0., top, size.width, top + range.end - range.start)
        } else {
            Rect::from_origin_size(Point::ZERO, size)
        };
        let mut links = Vec::new();
        for item in pages.flow.items_in(&range.slices) {
            if !range.shows(item) {
                continue;
            }
            for (rect, target) in &item.links {
                let rect = (*rect + Vec2::new(0., dy)).intersect(bounds);
                if rect.is_zero_area() {
                    continue;
                }
                let action = match target {
                    Target::External(url) => Action::Open(url.to_string()),
                    internal => match self.target(internal) {
                        Some(destination) => Action::GoTo(destination),
                        None => continue,
                    },
                };
                links.push(Link { rect, action });
            }
        }
        links
    }

    fn outline(&self) -> Vec<OutlineEntry> {
        self.outline.clone()
    }

    fn locate(&self, page: usize, y: f64) -> Location {
        let (section, local) = self.section_of(page);
        let pages = &self.sections[section];
        let range = &pages.pages[local];
        let y = y.clamp(0., pages.size(local).height);
        if pages.fixed {
            // A fixed-layout page is a picture of a page: how far down it,
            // as for the other fixed-page formats.
            return Location {
                section: section as u32,
                offset: Location::on_page(0, y, pages.size.height).offset,
            };
        }
        let column_y = y - pages.top(local) + range.start;
        let on_page = pages
            .flow
            .anchors
            .iter()
            .enumerate()
            .filter(|(index, anchor)| {
                // The line just below a continuous piece's cut follows on
                // from its last.
                let next = range.end..range.end + 1.;
                pages.anchor_pages[*index] == local || pages.continuous && next.contains(&anchor.y)
            });
        // The highest anchor at or below the point, else the lowest above
        // it: a table row's cells hold anchors at the same heights, one cell
        // after another.
        let mut below: Option<&crate::flow::Anchor> = None;
        let mut last: Option<&crate::flow::Anchor> = None;
        for (_, anchor) in on_page {
            if anchor.y >= column_y - 0.01 {
                if below.is_none_or(|best| anchor.y < best.y) {
                    below = Some(anchor);
                }
            } else if last.is_none_or(|best| anchor.y >= best.y) {
                last = Some(anchor);
            }
        }
        let offset = match below.or(last) {
            Some(anchor) => anchor.start,
            // A page with nothing to locate: the last anchor before it.
            None => pages
                .flow
                .anchors
                .iter()
                .enumerate()
                .filter(|(index, _)| pages.anchor_pages[*index] < local)
                .map(|(_, anchor)| anchor.start)
                .next_back()
                .unwrap_or(0),
        };
        Location {
            section: section as u32,
            offset,
        }
    }

    fn resolve(&self, location: Location) -> Destination {
        let index = location.section as usize;
        let Some(pages) = self.sections.get(index) else {
            return self.end();
        };
        if pages.fixed && !pages.pages.is_empty() {
            let down = fraction_down(location.offset);
            return Destination {
                page: self.starts[index],
                point: Some(Point::new(0., down * pages.size.height)),
            };
        }
        let anchors = &pages.flow.anchors;
        if anchors.is_empty() {
            return Destination {
                page: self.first_page(index),
                point: None,
            };
        }
        let sorted = &pages.by_source;
        let Some(chosen) = pages.flow.anchor_at(sorted, location.offset) else {
            if index + 1 == self.sections.len() {
                return self.end();
            }
            let last = *sorted.last().expect("anchors exist");
            let page = pages.anchor_pages[last];
            let anchor = anchors[last];
            return Destination {
                page: self.starts[index] + page,
                point: Some(pages.point(page, anchor.x, anchor.y)),
            };
        };
        let anchor = anchors[chosen];
        let page = pages.anchor_pages[chosen];
        Destination {
            page: self.starts[index] + page,
            point: Some(pages.point(page, anchor.x, anchor.y)),
        }
    }

    fn layout(&self) -> Option<LayoutOptions> {
        self.reflows.then_some(self.options)
    }

    fn relaid(&self, options: &LayoutOptions) -> Option<Arc<dyn Source>> {
        self.relaid_unless(options, &AtomicBool::new(false))
    }

    fn relaid_unless(&self, options: &LayoutOptions, stop: &AtomicBool) -> Option<Arc<dyn Source>> {
        if !self.reflows {
            return None;
        }
        crate::lay_out(
            self.content.clone(),
            options,
            &self.host_fonts,
            Fonts::new(&self.content.fonts(), &self.host_fonts),
            self.document,
            stop,
        )
    }

    fn relaid_near(
        &self,
        options: &LayoutOptions,
        near: Location,
        above: f64,
        below: f64,
    ) -> Option<Arc<dyn Source>> {
        let options = &options.normalized();
        let first = near.section as usize;
        if !self.reflows || first >= self.sections.len() {
            return None;
        }
        let fonts = {
            let mut kept = self.near.lock().ok()?;
            kept.fonts
                .get_or_insert_with(|| Fonts::new(&self.content.fonts(), &self.host_fonts))
                .clone()
        };
        let parsed = Parsed {
            content: &*self.content,
            near: &self.near,
        };
        self.shapes.turn();
        let mut state = (fonts, parley::LayoutContext::new());
        // The first section laid out has at least a line before the place,
        // where a page may have to end.
        let above = above.max(0.) + 1.;
        let mut below = below.max(0.);
        let sections: Vec<_> = (0..self.sections.len())
            .map(|index| {
                if index < first || below <= 0. && index > first {
                    return SectionPages::empty();
                }
                let (offset, above) = if index == first {
                    (near.offset, above)
                } else {
                    (0, 0.)
                };
                let section = crate::lay_out_section(
                    &self.content,
                    parsed.section(index),
                    options,
                    &mut state.0,
                    &mut state.1,
                    index,
                    self.document,
                    &AtomicBool::new(false),
                    Some(crate::Near {
                        offset,
                        above,
                        below,
                        shapes: &self.shapes,
                    }),
                );
                below -= if section.fixed {
                    // Shown as wide as the others in a column, else whole.
                    let page = options.page;
                    if options.continuous {
                        let height = section.size.height * page.width / section.size.width;
                        height * (1. - fraction_down(offset))
                    } else {
                        page.height
                    }
                } else if index == first {
                    section.heights_from(offset).0
                } else {
                    (0..section.pages.len())
                        .map(|p| section.size(p).height)
                        .sum()
                };
                section
            })
            .collect();
        if sections.iter().all(|section| section.pages.is_empty()) {
            return None;
        }
        Some(Arc::new(FlowSource::without_contents(
            self.content.clone(),
            *options,
            self.host_fonts.clone(),
            sections,
            self.document,
        )))
    }
}
