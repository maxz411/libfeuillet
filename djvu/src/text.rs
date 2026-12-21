//! Hidden text layer (`TXTa` and `TXTz`) parser.
//!
//! Implemented from the LizardTech DjVu v3 Reference (§8.3.5).

use std::ops::Range;

use crate::bzz::decode_bzz;
use crate::error::{Error, Result};
use crate::iff::{PageInfo, Rotation};

/// Axis-aligned integer rectangle in top-left display pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    #[inline]
    pub const fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

/// Hierarchical zone kind in a DjVu hidden text layer (§8.3.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextZoneKind {
    Page,
    Column,
    Region,
    Paragraph,
    Line,
    Word,
    Char,
}

impl TextZoneKind {
    fn from_byte(b: u8) -> Result<Self> {
        match b {
            1 => Ok(TextZoneKind::Page),
            2 => Ok(TextZoneKind::Column),
            3 => Ok(TextZoneKind::Region),
            4 => Ok(TextZoneKind::Paragraph),
            5 => Ok(TextZoneKind::Line),
            6 => Ok(TextZoneKind::Word),
            7 => Ok(TextZoneKind::Char),
            other => Err(Error::InvalidText(format!(
                "unknown text zone type {other}"
            ))),
        }
    }

    /// Whether subsequent siblings stack vertically downward from previous lower-left
    /// (`Page`, `Paragraph`, `Line`) vs horizontally rightward from previous lower-right
    /// (`Column`, `Region`, `Word`, `Char`).
    fn stacks_vertically(self) -> bool {
        matches!(
            self,
            TextZoneKind::Page | TextZoneKind::Paragraph | TextZoneKind::Line
        )
    }
}

/// A node in the page's hierarchical hidden text tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextZone {
    pub kind: TextZoneKind,
    /// Bounding box in top-left display-oriented page pixel coordinates.
    pub rect: Rect,
    /// Byte range into `PageText::text` covered by this zone.
    pub text_range: Range<usize>,
    /// Child zones in reading order.
    pub children: Vec<TextZone>,
}

/// A flat text span (word or line) borrowed from `PageText`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextSpan<'a> {
    pub text: &'a str,
    pub rect: Rect,
    pub byte_range: (usize, usize),
}

/// Decoded hidden text layer for a single page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageText {
    /// Full UTF-8 text of the page (note: may contain DjVu layout separators such as `\x1d`, `\x1e`, `\x1f`).
    pub text: String,
    /// Root zone of the hierarchical bounding-box tree (if zones are present).
    pub root: Option<TextZone>,
}

impl PageText {
    /// Returns all zones of kind `Line` in reading order.
    pub fn lines(&self) -> Vec<TextSpan<'_>> {
        let mut out = Vec::new();
        if let Some(root) = &self.root {
            collect_spans(&self.text, root, TextZoneKind::Line, &mut out);
        }
        out
    }

    /// Returns all zones of kind `Word` in reading order.
    pub fn words(&self) -> Vec<TextSpan<'_>> {
        let mut out = Vec::new();
        if let Some(root) = &self.root {
            collect_spans(&self.text, root, TextZoneKind::Word, &mut out);
        }
        out
    }
}

fn collect_spans<'a>(
    full_text: &'a str,
    zone: &TextZone,
    kind: TextZoneKind,
    out: &mut Vec<TextSpan<'a>>,
) {
    if zone.kind == kind {
        let slice = full_text.get(zone.text_range.clone()).unwrap_or("");
        out.push(TextSpan {
            text: slice,
            rect: zone.rect,
            byte_range: (zone.text_range.start, zone.text_range.end),
        });
    }
    for child in &zone.children {
        collect_spans(full_text, child, kind, out);
    }
}

/// Raw bottom-left unrotated bounding box `[xmin..xmax, ymin..ymax]`.
#[derive(Clone, Copy)]
struct RawBox {
    xmin: i32,
    ymin: i32,
    xmax: i32,
    ymax: i32,
}

impl RawBox {
    /// Converts unrotated bottom-left DjVu coordinates to rotated top-left display `Rect`,
    /// in `i64` and clamped back into `i32`, so no box overflows.
    fn to_display_rect(self, info: PageInfo) -> Rect {
        let w = i64::from(info.width);
        let h = i64::from(info.height);
        // Unrotated top-left: x in [xmin, xmax], y in [h - ymax, h - ymin].
        let x0 = i64::from(self.xmin);
        let x1 = i64::from(self.xmax);
        let y0 = h - i64::from(self.ymax);
        let y1 = h - i64::from(self.ymin);
        let (dx0, dy0, dx1, dy1) = match info.rotation {
            Rotation::Rot0 => (x0, y0, x1, y1),
            // 90° CW: (x, y) -> (h - y, x)
            Rotation::Rot90Cw => (h - y1, x0, h - y0, x1),
            // 180°: (x, y) -> (w - x, h - y)
            Rotation::Rot180 => (w - x1, h - y1, w - x0, h - y0),
            // 90° CCW: (x, y) -> (y, w - x)
            Rotation::Rot90Ccw => (y0, w - x1, y1, w - x0),
        };
        let clamp = |v: i64| v.clamp(i64::from(i32::MIN), i64::from(i32::MAX));
        let (dx0, dy0) = (clamp(dx0), clamp(dy0));
        Rect {
            x: dx0 as i32,
            y: dy0 as i32,
            width: (clamp(dx1) - dx0).max(0) as u32,
            height: (clamp(dy1) - dy0).max(0) as u32,
        }
    }
}

/// Parses a `TXTa` (uncompressed) or `TXTz` (BZZ-compressed) chunk.
pub(crate) fn parse_text_chunk(
    data: &[u8],
    compressed: bool,
    info: PageInfo,
    max_bzz_output: usize,
    max_zones: usize,
) -> Result<PageText> {
    let owned;
    let raw = if compressed {
        owned = decode_bzz(data, max_bzz_output)?;
        &owned[..]
    } else {
        data
    };

    if raw.len() < 3 {
        return Err(Error::InvalidText("text chunk shorter than 3 bytes".into()));
    }
    let text_len = ((raw[0] as usize) << 16) | ((raw[1] as usize) << 8) | (raw[2] as usize);
    let text_end = 3usize
        .checked_add(text_len)
        .ok_or_else(|| Error::InvalidText("text length overflow".into()))?;
    if text_end > raw.len() {
        return Err(Error::InvalidText("truncated UTF-8 text body".into()));
    }
    let text = String::from_utf8_lossy(&raw[3..text_end]).into_owned();
    let text_byte_len = text.len();

    if text_end >= raw.len() {
        return Ok(PageText { text, root: None });
    }
    let version = raw[text_end];
    if version != 1 {
        return Err(Error::InvalidText(format!(
            "unsupported text zone version {version}"
        )));
    }
    let mut pos = text_end + 1;
    if pos >= raw.len() {
        return Ok(PageText { text, root: None });
    }

    let mut zones_parsed = 0usize;
    let (_root_box, root) = parse_zone_recursive(
        raw,
        &mut pos,
        None,
        None,
        0,
        text_byte_len,
        &text,
        info,
        max_zones,
        &mut zones_parsed,
        0,
    )?;

    Ok(PageText {
        text,
        root: Some(root),
    })
}

const MAX_ZONE_DEPTH: usize = 32;

#[allow(clippy::too_many_arguments)]
fn parse_zone_recursive(
    raw: &[u8],
    pos: &mut usize,
    parent_box: Option<RawBox>,
    prev_box: Option<RawBox>,
    base_text_start: usize,
    parent_text_end: usize,
    full_text: &str,
    info: PageInfo,
    max_zones: usize,
    zones_parsed: &mut usize,
    depth: usize,
) -> Result<(RawBox, TextZone)> {
    if depth > MAX_ZONE_DEPTH {
        return Err(Error::LimitExceeded("text zone nesting depth"));
    }
    if *zones_parsed >= max_zones {
        return Err(Error::LimitExceeded("text zone count"));
    }
    if raw.len().saturating_sub(*pos) < 17 {
        return Err(Error::InvalidText("truncated text zone record".into()));
    }
    *zones_parsed += 1;

    let z = &raw[*pos..*pos + 17];
    *pos += 17;

    let kind = TextZoneKind::from_byte(z[0])?;
    let x_off = u16::from_be_bytes([z[1], z[2]]) as i32 - 0x8000;
    let y_off = u16::from_be_bytes([z[3], z[4]]) as i32 - 0x8000;
    let width = (u16::from_be_bytes([z[5], z[6]]) as i32 - 0x8000).max(0);
    let height = (u16::from_be_bytes([z[7], z[8]]) as i32 - 0x8000).max(0);
    let text_off = u16::from_be_bytes([z[9], z[10]]) as i32 - 0x8000;
    let len_text = ((z[11] as usize) << 16) | ((z[12] as usize) << 8) | (z[13] as usize);
    let n_children = ((z[14] as usize) << 16) | ((z[15] as usize) << 8) | (z[16] as usize);

    let rbox = match (parent_box, prev_box) {
        (None, None) => RawBox {
            xmin: x_off,
            ymin: y_off,
            xmax: x_off.saturating_add(width),
            ymax: y_off.saturating_add(height),
        },
        (Some(parent), None) => {
            let xmin = parent.xmin.saturating_add(x_off);
            let ymax = parent.ymax.saturating_sub(y_off);
            RawBox {
                xmin,
                ymin: ymax.saturating_sub(height),
                xmax: xmin.saturating_add(width),
                ymax,
            }
        }
        (_, Some(prev)) => {
            if kind.stacks_vertically() {
                let xmin = prev.xmin.saturating_add(x_off);
                let ymax = prev.ymin.saturating_sub(y_off);
                RawBox {
                    xmin,
                    ymin: ymax.saturating_sub(height),
                    xmax: xmin.saturating_add(width),
                    ymax,
                }
            } else {
                let xmin = prev.xmax.saturating_add(x_off);
                let ymin = prev.ymin.saturating_add(y_off);
                RawBox {
                    xmin,
                    ymin,
                    xmax: xmin.saturating_add(width),
                    ymax: ymin.saturating_add(height),
                }
            }
        }
    };

    // A zone's text follows its previous sibling's (or starts its parent's) and stays
    // inside its parent's, so sibling ranges never overlap and every byte of text belongs
    // to at most one zone on each level, whatever offsets the file gives.
    let start_raw = base_text_start.saturating_add(text_off.max(0) as usize);
    let start = clamp_char_boundary(full_text, start_raw.min(parent_text_end));
    let end = clamp_char_boundary(
        full_text,
        start.saturating_add(len_text).min(parent_text_end),
    )
    .max(start);

    let mut children = Vec::with_capacity(n_children.min(1024));
    let mut child_prev: Option<RawBox> = None;
    let mut child_text_pos = start;

    for _ in 0..n_children {
        let (cbox, child) = parse_zone_recursive(
            raw,
            pos,
            Some(rbox),
            child_prev,
            child_text_pos,
            end,
            full_text,
            info,
            max_zones,
            zones_parsed,
            depth + 1,
        )?;
        child_text_pos = child.text_range.end;
        child_prev = Some(cbox);
        children.push(child);
    }

    Ok((
        rbox,
        TextZone {
            kind,
            rect: rbox.to_display_rect(info),
            text_range: start..end,
            children,
        },
    ))
}

/// Snaps `idx` down to the nearest UTF-8 character boundary in `s`.
fn clamp_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}
