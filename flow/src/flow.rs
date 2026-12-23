//! A section laid out as one endless column, and that column cut into pages.

use std::ops::Range;
use std::sync::Arc;

use feuillet_page::kurbo::{Affine, Rect, Vec2};
use feuillet_page::peniko::Color;
use feuillet_page::{Op, TextGlyph, TextLine};

use crate::tree::Target;

/// What may happen between two slices.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Gap {
    #[default]
    Auto,
    /// Break here only when no `Auto` gap fits.
    Avoid,
    /// Always break here.
    Page,
}

/// An unbreakable stretch of the column: a line, an image, a table row.
/// `top` and `bottom` include the padding and borders of boxes that open
/// just before it or close just after it, so a page holding the slice holds
/// them too.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Slice {
    pub top: f64,
    pub bottom: f64,
    /// The gap before this slice.
    pub gap: Gap,
}

/// Something drawn in one slice, in column coordinates.
pub(crate) struct Item {
    pub slice: usize,
    /// Its extent: a line's line box, a block picture's or formula's box.
    /// Pagination, places, ids and the text layer all go by it.
    pub top: f64,
    pub bottom: f64,
    /// Where its drawing ends, for whether a page cut through something
    /// taller than a page has anything left to show.
    pub drawn_bottom: f64,
    pub ops: Vec<Op>,
    pub lines: Vec<Line>,
    pub links: Vec<(Rect, Target)>,
    pub image_area: f64,
    /// Its words, pictures and markers by [`place`](feuillet_page::PartKey).
    pub parts: Vec<(u32, Rect)>,
}

/// A line of the text layer, in column coordinates.
pub(crate) struct Line {
    pub text: String,
    pub glyphs: Vec<(Range<usize>, Rect)>,
}

/// A box's background and borders.
pub(crate) struct Decoration {
    /// The offset of the element it belongs to.
    pub source: u32,
    pub rect: Rect,
    /// Top, right, bottom, left.
    pub borders: [(f64, Color); 4],
    pub background: Option<Color>,
}

/// A place in the content that a location points at.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Anchor {
    pub slice: usize,
    pub x: f64,
    pub y: f64,
    /// The source bytes it covers: a line's text, or an image's element.
    pub start: u32,
    pub end: u32,
}

#[derive(Clone, Debug)]
pub(crate) struct Fragment {
    pub id: Arc<str>,
    pub slice: usize,
    pub x: f64,
    pub y: f64,
}

#[derive(Default)]
pub(crate) struct Flow {
    pub slices: Vec<Slice>,
    pub items: Vec<Item>,
    pub decorations: Vec<Decoration>,
    pub anchors: Vec<Anchor>,
    pub fragments: Vec<Fragment>,
}

/// One page's share of a column.
#[derive(Clone, Debug)]
pub(crate) struct PageRange {
    /// The column's y at the top of the page's text area.
    pub start: f64,
    /// The column's y at the bottom of what the page shows.
    pub end: f64,
    pub slices: Range<usize>,
    /// A slice was cut, so the page clips.
    pub clip: bool,
}

const EPSILON: f64 = 0.01;

impl Flow {
    /// Moves another flow's content into this one at an offset, each of its
    /// slices into the slice `slice_of` gives for the moved top of that
    /// slice's first item; a slice grows to hold its items, so a page that
    /// shows a line shows all of it.
    pub fn absorb(&mut self, other: Flow, dx: f64, dy: f64, slice_of: impl Fn(f64) -> usize) {
        let shift = Affine::translate((dx, dy));
        // Each of the other flow's slices goes where its first item does,
        // so a line's place and its drawing land on the same page.
        let mut moved = vec![None; other.slices.len()];
        let mut place = |local: usize, y: f64| match moved.get_mut(local) {
            Some(Some(slice)) => *slice,
            Some(entry) => *entry.insert(slice_of(y)),
            None => slice_of(y),
        };
        for mut item in other.items {
            item.top += dy;
            item.bottom += dy;
            item.drawn_bottom += dy;
            item.slice = place(item.slice, item.top);
            if let Some(slice) = self.slices.get_mut(item.slice) {
                slice.bottom = slice.bottom.max(item.bottom);
            }
            for op in &mut item.ops {
                translate(op, shift);
            }
            for line in &mut item.lines {
                for (_, rect) in &mut line.glyphs {
                    *rect = *rect + Vec2::new(dx, dy);
                }
            }
            for (rect, _) in &mut item.links {
                *rect = *rect + Vec2::new(dx, dy);
            }
            for (_, rect) in &mut item.parts {
                *rect = *rect + Vec2::new(dx, dy);
            }
            self.items.push(item);
        }
        for mut decoration in other.decorations {
            decoration.rect = decoration.rect + Vec2::new(dx, dy);
            self.decorations.push(decoration);
        }
        for mut anchor in other.anchors {
            anchor.x += dx;
            anchor.y += dy;
            anchor.slice = place(anchor.slice, anchor.y);
            self.anchors.push(anchor);
        }
        for mut fragment in other.fragments {
            fragment.x += dx;
            fragment.y += dy;
            fragment.slice = place(fragment.slice, fragment.y);
            self.fragments.push(fragment);
        }
    }

    /// Puts another column's content after this one's, `dy` lower, with
    /// at least `gap` before its first slice.
    pub fn append(&mut self, other: Flow, dy: f64, gap: Gap) {
        let base = self.slices.len();
        let shift = Affine::translate((0., dy));
        for (index, mut slice) in other.slices.into_iter().enumerate() {
            slice.top += dy;
            slice.bottom += dy;
            if index == 0 {
                slice.gap = slice.gap.max(gap);
            }
            self.slices.push(slice);
        }
        for mut item in other.items {
            item.slice += base;
            item.top += dy;
            item.bottom += dy;
            item.drawn_bottom += dy;
            for op in &mut item.ops {
                translate(op, shift);
            }
            for line in &mut item.lines {
                for (_, rect) in &mut line.glyphs {
                    *rect = *rect + Vec2::new(0., dy);
                }
            }
            for (rect, _) in &mut item.links {
                *rect = *rect + Vec2::new(0., dy);
            }
            for (_, rect) in &mut item.parts {
                *rect = *rect + Vec2::new(0., dy);
            }
            self.items.push(item);
        }
        for mut decoration in other.decorations {
            decoration.rect = decoration.rect + Vec2::new(0., dy);
            self.decorations.push(decoration);
        }
        for mut anchor in other.anchors {
            anchor.slice += base;
            anchor.y += dy;
            self.anchors.push(anchor);
        }
        for mut fragment in other.fragments {
            fragment.slice += base;
            fragment.y += dy;
            self.fragments.push(fragment);
        }
    }

    /// Cuts the column into pieces of about `height` that tile it: each
    /// starts where the one before ends, on a whole point. A cut falls just
    /// above a line or picture where that cuts through no other, else through
    /// whatever is there.
    pub fn tile(&self, height: f64) -> Vec<PageRange> {
        let slices = self.slices.iter();
        let top = slices.clone().map(|slice| slice.top).fold(0., f64::min);
        let top = top.floor();
        let end = slices.map(|slice| slice.bottom).fold(0., f64::max);
        let end = end.ceil().max(top + 1.);
        // A corrupt length can't ask for endless pieces.
        let height = height.max((end - top) / 10_000.);
        let mut extents: Vec<(f64, f64)> = self
            .items
            .iter()
            .map(|item| (item.top, item.bottom))
            .filter(|(top, bottom)| bottom - top <= height)
            .collect();
        extents.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut lowest = f64::NEG_INFINITY;
        let mut places = Vec::new();
        for (top, bottom) in extents {
            if top >= lowest - EPSILON {
                places.push(top.floor());
            }
            lowest = lowest.max(bottom);
        }
        let mut pieces = Vec::new();
        let mut start = top;
        loop {
            let limit = start + height;
            let cut = if limit >= end {
                end
            } else {
                let fitting = places.partition_point(|&place| place <= limit);
                places[..fitting]
                    .last()
                    .copied()
                    .filter(|&place| place > start)
                    .unwrap_or(limit.floor())
            };
            pieces.push(PageRange {
                start,
                end: cut,
                slices: 0..self.slices.len(),
                clip: true,
            });
            if cut >= end {
                return pieces;
            }
            start = cut;
        }
    }

    /// The anchor holding a source offset, else the first after it.
    pub fn anchor_at(&self, by_source: &[usize], offset: u32) -> Option<usize> {
        let after = by_source.partition_point(|&i| self.anchors[i].start <= offset);
        by_source[..after]
            .iter()
            .rev()
            .take(64)
            .find(|&&i| self.anchors[i].end > offset)
            .or_else(|| by_source.get(after))
            .copied()
    }

    /// Anchor indices sorted by source offset.
    pub fn by_source(&self) -> Vec<usize> {
        let mut by_source: Vec<usize> = (0..self.anchors.len()).collect();
        by_source.sort_by_key(|&index| (self.anchors[index].start, index));
        by_source
    }

    /// Starts a page with what holds a source offset.
    pub fn break_at(&mut self, offset: u32) {
        if let Some(index) = self.anchor_at(&self.by_source(), offset) {
            let slice = self.anchors[index].slice;
            // Not after only empty boxes, which would be a blank page.
            if self.items.first().is_some_and(|item| item.slice < slice) {
                self.slices[slice].gap = Gap::Page;
            }
        }
    }

    /// Cuts the column into pages `height` points tall.
    pub fn paginate(&self, height: f64) -> Vec<PageRange> {
        let slices = &self.slices;
        let mut pages = Vec::new();
        if slices.is_empty() {
            pages.push(PageRange {
                start: 0.,
                end: 0.,
                slices: 0..0,
                clip: false,
            });
            return pages;
        }
        // The section's first page keeps the top margin of its content.
        let mut start = slices[0].top.min(0.);
        let mut first = 0;
        // The lowest bottom of a run of slices: a negative margin can pull a
        // later slice above an earlier one.
        let bottom = |run: Range<usize>| {
            slices[run]
                .iter()
                .map(|slice| slice.bottom)
                .fold(f64::NEG_INFINITY, f64::max)
        };
        while first < slices.len() {
            // Space before a slice that would leave a whole page empty (a huge
            // margin) is skipped, not paged through.
            if slices[first].top > start + height {
                start = slices[first].top;
            }
            let limit = start + height + EPSILON;
            let cut_before = start > slices[first].top + EPSILON;
            let mut end = first;
            while end < slices.len()
                && slices[end].bottom <= limit
                && (end == first || slices[end].gap != Gap::Page)
            {
                end += 1;
            }
            if end == slices.len() {
                pages.push(PageRange {
                    start,
                    end: bottom(first..end),
                    slices: first..end,
                    clip: cut_before,
                });
                break;
            }
            if end == first {
                // A slice taller than the page (a tall table row): show what
                // fits, cut at the lowest place no item crosses, and the rest
                // on the next page if anything is drawn there. Only where no
                // such place exists, as for something taller than a page, is
                // an item cut through.
                let items = self.items_in(&(first..first + 1));
                let limit = start + height;
                let crossed = |at: f64| {
                    items.iter().any(|item| {
                        item.bottom - item.top <= height + EPSILON
                            && item.top < at - EPSILON
                            && item.bottom > at + EPSILON
                    })
                };
                let mut places: Vec<f64> = items
                    .iter()
                    .map(|item| item.top)
                    .filter(|&top| top > start + EPSILON && top < limit)
                    .collect();
                places.push(limit);
                places.sort_by(|a, b| b.total_cmp(a));
                // With no free place, the tallest thing that fits a page but
                // not what is left of this one (a page-tall picture) moves
                // whole to the next, even through a line beside it, unless
                // that would cut something taller that fits here.
                let extent = |item: &Item| item.bottom - item.top;
                let cut = places
                    .into_iter()
                    .find(|&at| !crossed(at))
                    .or_else(|| {
                        let moved = items
                            .iter()
                            .filter(|item| {
                                extent(item) <= height + EPSILON
                                    && item.top > start + EPSILON
                                    && item.top < limit - EPSILON
                                    && item.bottom > limit + EPSILON
                            })
                            .max_by(|a, b| extent(a).total_cmp(&extent(b)))?;
                        let at = moved.top;
                        let cuts_taller = items.iter().any(|item| {
                            extent(item) > extent(moved)
                                && item.top < at - EPSILON
                                && item.bottom > at + EPSILON
                                && item.bottom <= limit + EPSILON
                        });
                        (!cuts_taller).then_some(at)
                    })
                    .unwrap_or(limit);
                pages.push(PageRange {
                    start,
                    end: cut,
                    slices: first..first + 1,
                    clip: true,
                });
                start = cut;
                // The rest of the slice starts at its next drawn item; empty
                // space before it is skipped.
                let rest = self
                    .items_in(&(first..first + 1))
                    .iter()
                    .filter(|item| item.drawn_bottom > start + EPSILON)
                    .map(|item| item.top)
                    .reduce(f64::min);
                if let Some(top) = rest {
                    start = start.max(top);
                } else {
                    first += 1;
                    match slices.get(first) {
                        Some(slice) => start = slice.top,
                        None => break,
                    }
                }
                continue;
            }
            let next = if slices[end].gap == Gap::Page {
                end
            } else {
                (first + 1..=end)
                    .rev()
                    .find(|&gap| slices[gap].gap == Gap::Auto)
                    .or_else(|| {
                        (first + 1..=end)
                            .rev()
                            .find(|&gap| slices[gap].gap == Gap::Avoid)
                    })
                    .unwrap_or(end)
            };
            pages.push(PageRange {
                start,
                end: bottom(first..next),
                slices: first..next,
                clip: cut_before,
            });
            first = next;
            start = slices[next].top;
        }
        pages
    }

    /// The items of a page's slices, in paint order.
    pub fn items_in(&self, slices: &Range<usize>) -> &[Item] {
        let from = self.items.partition_point(|item| item.slice < slices.start);
        let to = self.items.partition_point(|item| item.slice < slices.end);
        &self.items[from..to]
    }
}

/// Moves an operation by `shift`, a translation.
pub(crate) fn translate(op: &mut Op, shift: Affine) {
    let offset = shift.translation();
    match op {
        Op::Glyphs(run) => run.transform = shift * run.transform,
        Op::Rect { rect, .. } => *rect = *rect + offset,
        Op::Path(path) => path.transform = shift * path.transform,
        Op::Image(image) => image.transform = shift * image.transform,
        Op::PushClip(rect) => *rect = *rect + offset,
        Op::PopClip => {}
    }
}

impl Item {
    /// How far its glyphs may be drawn past its extent: within an em.
    pub fn overhang(&self) -> f64 {
        let sizes = self.ops.iter().map(|op| match op {
            Op::Glyphs(run) => f64::from(run.size),
            _ => 0.,
        });
        sizes.fold(0., f64::max)
    }
}

impl PageRange {
    /// Whether a page shows any of an item: drawing, text and links agree.
    pub fn shows(&self, item: &Item) -> bool {
        self.reaches(item, 0.)
    }

    /// Whether an item drawn up to `overhang` past its extent is on the page.
    pub fn reaches(&self, item: &Item, overhang: f64) -> bool {
        item.bottom + overhang > self.start + EPSILON && item.top - overhang < self.end - EPSILON
    }

    /// Whether the text of an item the page shows is this page's: on a page
    /// that cuts through an item, the page holding the middle of its extent.
    /// (Its links are clipped as it is drawn.)
    pub fn owns(&self, item: &Item) -> bool {
        let middle = (item.top + item.bottom) / 2.;
        !self.clip || (middle >= self.start && middle < self.end)
    }
}

impl Line {
    /// The text layer's line, `dy` lower.
    pub fn to_text_line(&self, dy: f64) -> Option<TextLine> {
        if self.text.is_empty() || self.glyphs.is_empty() {
            return None;
        }
        let glyphs: Vec<TextGlyph> = self
            .glyphs
            .iter()
            .map(|(bytes, rect)| TextGlyph {
                bytes: bytes.clone(),
                bounds: *rect + Vec2::new(0., dy),
            })
            .collect();
        let bounds = glyphs
            .iter()
            .map(|glyph| glyph.bounds)
            .reduce(|a, b| a.union(b))?;
        Some(TextLine {
            text: self.text.clone(),
            glyphs,
            bounds,
        })
    }
}
