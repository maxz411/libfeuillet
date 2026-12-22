//! A laid-out document as a [`Source`].

use std::collections::HashMap;
use std::sync::Arc;

use feuillet_page::kurbo::{Affine, Point, Rect, Size, Vec2};
use feuillet_page::peniko::{Color, FontData};
use feuillet_page::{
    Action, Destination, DisplayList, Format, LayoutOptions, Link, Location, Op, OutlineEntry,
    Source, TextLayer,
};

use crate::flow::{Flow, PageRange, translate};
use crate::tree::Target;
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
        let mut by_source: Vec<usize> = (0..flow.anchors.len()).collect();
        by_source.sort_by_key(|&index| (flow.anchors[index].start, index));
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
}

impl FlowSource {
    pub fn new(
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
        let mut source = Self {
            format: content.format(),
            content,
            options,
            host_fonts,
            document,
            sections,
            starts,
            outline: Vec::new(),
            reflows,
        };
        source.outline = source.headings(&source.content.contents());
        source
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
        if let Some(color) = pages.background {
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
            let rect = decoration.rect;
            // Half of a collapsed table's border hangs past its first and last
            // rows. A cut right at a row keeps its borders on the row's page.
            let [above, below] = if pages.continuous {
                [0.; 2]
            } else {
                [0, 2].map(|side| decoration.borders[side].0 / 2.)
            };
            if rect.y1 <= range.start + below + 0.01
                || rect.y0 >= range.end - above - 0.01
                || rect.is_zero_area()
            {
                continue;
            }
            let (top, bottom) = if pages.continuous {
                (rect.y0, rect.y1)
            } else {
                (rect.y0.max(range.start), rect.y1.min(range.end))
            };
            let cut_top = rect.y0 < top - above - 0.01;
            let cut_bottom = rect.y1 > bottom + below + 0.01;
            let rect = Rect::new(rect.x0, top + dy, rect.x1, bottom + dy);
            if let Some(background) = decoration.background {
                ops.push(Op::Rect {
                    rect,
                    color: background,
                });
            }
            let [t, r, b, l] = decoration.borders;
            let mut side = |width: f64, color: Color, side: Rect| {
                if width > 0. && color.components[3] > 0. {
                    ops.push(Op::Rect { rect: side, color });
                }
            };
            if !cut_top {
                side(
                    t.0,
                    t.1,
                    Rect::new(rect.x0, rect.y0, rect.x1, rect.y0 + t.0),
                );
            }
            if !cut_bottom {
                side(
                    b.0,
                    b.1,
                    Rect::new(rect.x0, rect.y1 - b.0, rect.x1, rect.y1),
                );
            }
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
            let down = f64::from(location.offset.min(65535)) / 65536.;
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
        let offset = location.offset;
        let sorted = &pages.by_source;
        // The anchor holding the offset, else the first after it.
        let after = sorted.partition_point(|&i| anchors[i].start <= offset);
        let holding = sorted[..after]
            .iter()
            .rev()
            .take(64)
            .find(|&&i| anchors[i].end > offset)
            .copied();
        let chosen = holding.or_else(|| sorted.get(after).copied());
        let Some(chosen) = chosen else {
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
        self.reflows.then(|| {
            crate::lay_out(
                self.content.clone(),
                options,
                &self.host_fonts,
                crate::fonts::Fonts::new(&self.content.fonts(), &self.host_fonts),
                self.document,
            )
        })
    }
}
