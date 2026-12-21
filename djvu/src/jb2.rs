//! JB2 bitonal shape-matching decoder (`Sjbz` and shared `Djbz` dictionaries).
//!
//! Implemented from the LizardTech DjVu v3 Reference (Appendix 2).

use std::sync::Arc;

use crate::error::{Error, Result};
use crate::zp::ZpDecoder;

const MAX_NUM_VALUE: i32 = 262_142;
/// How far from the image a symbol may be placed: 2^24 pixels, past any page.
const POSITION_LIMIT: i64 = 1 << 24;
const MIN_NUM_VALUE: i32 = -262_143;
const MAX_NUMCODER_NODES: usize = 2_000_000;

/// Bit-packed 1-bit-per-pixel glyph stored in a flat arena.
#[derive(Debug, Clone, Copy)]
pub(crate) struct GlyphEntry {
    pub width: u32,
    pub height: u32,
    /// Byte stride per row (`width.div_ceil(8)`).
    pub stride: u32,
    /// Start offset in `GlyphArena::bits`.
    pub offset: usize,
}

/// Compact arena storing bit-packed glyph bitmaps (MSB-first within each byte, top-to-bottom rows).
#[derive(Debug, Clone, Default)]
pub(crate) struct GlyphArena {
    pub glyphs: Vec<GlyphEntry>,
    pub bits: Vec<u8>,
}

impl GlyphArena {
    pub fn push_from_bytes(&mut self, width: u32, height: u32, pixels: &[u8], trim: bool) -> u32 {
        if width == 0 || height == 0 {
            let idx = self.glyphs.len() as u32;
            self.glyphs.push(GlyphEntry {
                width: 0,
                height: 0,
                stride: 0,
                offset: self.bits.len(),
            });
            return idx;
        }
        let w = width as usize;
        let h = height as usize;

        let (x0, y0, x1, y1) = if trim {
            let mut min_x = w;
            let mut min_y = h;
            let mut max_x = 0usize;
            let mut max_y = 0usize;
            for y in 0..h {
                let row = &pixels[y * w..(y + 1) * w];
                for (x, &p) in row.iter().enumerate() {
                    if p != 0 {
                        if x < min_x {
                            min_x = x;
                        }
                        if x + 1 > max_x {
                            max_x = x + 1;
                        }
                        if y < min_y {
                            min_y = y;
                        }
                        if y + 1 > max_y {
                            max_y = y + 1;
                        }
                    }
                }
            }
            if min_x >= max_x || min_y >= max_y {
                let idx = self.glyphs.len() as u32;
                self.glyphs.push(GlyphEntry {
                    width: 0,
                    height: 0,
                    stride: 0,
                    offset: self.bits.len(),
                });
                return idx;
            }
            (min_x, min_y, max_x, max_y)
        } else {
            (0, 0, w, h)
        };

        let tw = x1 - x0;
        let th = y1 - y0;
        let stride = tw.div_ceil(8);
        let offset = self.bits.len();
        self.bits.resize(offset + stride * th, 0);

        for dy in 0..th {
            let src = &pixels[(y0 + dy) * w + x0..(y0 + dy) * w + x1];
            let dst = &mut self.bits[offset + dy * stride..offset + (dy + 1) * stride];
            for (dx, &p) in src.iter().enumerate() {
                if p != 0 {
                    dst[dx >> 3] |= 0x80 >> (dx & 7);
                }
            }
        }

        let idx = self.glyphs.len() as u32;
        self.glyphs.push(GlyphEntry {
            width: tw as u32,
            height: th as u32,
            stride: stride as u32,
            offset,
        });
        idx
    }

    #[allow(dead_code)]
    #[inline]
    pub fn get_pixel(&self, entry: GlyphEntry, x: i32, y: i32) -> u8 {
        if x < 0 || y < 0 || x >= entry.width as i32 || y >= entry.height as i32 {
            return 0;
        }
        let ux = x as usize;
        let uy = y as usize;
        let byte = self.bits[entry.offset + uy * entry.stride as usize + (ux >> 3)];
        (byte >> (7 - (ux & 7))) & 1
    }
}

/// Decoded shared JB2 shape dictionary (`Djbz`), cacheable across pages.
#[derive(Debug, Clone)]
pub struct Jb2Dictionary {
    /// The dictionary this one inherits its first `inherited` symbols from, shared
    /// rather than copied.
    parent: Option<Arc<Jb2Dictionary>>,
    inherited: usize,
    /// The symbols this dictionary adds, numbered from `inherited`.
    local: GlyphArena,
}

impl Jb2Dictionary {
    /// Returns the number of symbols in this dictionary.
    #[inline]
    pub fn len(&self) -> usize {
        self.inherited + self.local.glyphs.len()
    }

    /// Returns whether this dictionary contains no symbols.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Symbol `index` and the arena holding its bits.
    pub(crate) fn glyph(&self, mut index: usize) -> Option<(&GlyphArena, GlyphEntry)> {
        let mut dict = self;
        while index < dict.inherited {
            dict = dict.parent.as_deref()?;
        }
        index -= dict.inherited;
        Some((&dict.local, *dict.local.glyphs.get(index)?))
    }

    /// Bytes this dictionary holds itself, leaving out what it inherits.
    pub(crate) fn own_bytes(&self) -> usize {
        self.local.bits.len() + self.local.glyphs.len() * std::mem::size_of::<GlyphEntry>()
    }
}

/// One placed symbol blit on a JB2 page (top-left origin pixel coordinates).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Jb2Blit {
    /// Top-left x coordinate in unrotated page space (may be negative or past edge).
    pub x: i32,
    /// Top-left y coordinate in unrotated page space (0 = top row of image).
    pub y: i32,
    /// Index into either the shared dictionary (if `< shared_count`) or local arena.
    pub glyph_index: u32,
    /// If true, `glyph_index` indexes `Jb2Mask::non_lib_arena` rather than the symbol library.
    pub is_non_lib: bool,
    /// Whether this blit copies a symbol decoded earlier rather than one its own record
    /// decoded.
    pub copy: bool,
}

/// Decoded JB2 bitonal foreground mask (`Sjbz`).
///
/// Designed to be compact and cacheable in a caller-owned LRU: stores the glyph
/// bitmaps and blit list rather than a full uncompressed 600 dpi raster, and
/// rasterizes arbitrary regions at any reduction factor on demand.
#[derive(Debug, Clone)]
pub struct Jb2Mask {
    width: u32,
    height: u32,
    shared: Option<Arc<Jb2Dictionary>>,
    shared_count: usize,
    local_lib: GlyphArena,
    non_lib: GlyphArena,
    blits: Vec<Jb2Blit>,
    /// Bytes of dictionaries only this mask holds (a page's own `Djbz`).
    own_dict_bytes: usize,
}

impl Jb2Mask {
    /// Raw (unrotated) mask width in pixels.
    #[inline]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Raw (unrotated) mask height in pixels.
    #[inline]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Number of symbol blits in this mask (matches `FGbz` blit index ordering).
    #[inline]
    pub fn blit_count(&self) -> usize {
        self.blits.len()
    }

    /// Approximate heap memory usage in bytes (useful for LRU cache accounting).
    pub fn approx_memory_bytes(&self) -> usize {
        self.local_lib.bits.len()
            + self.local_lib.glyphs.len() * std::mem::size_of::<GlyphEntry>()
            + self.non_lib.bits.len()
            + self.non_lib.glyphs.len() * std::mem::size_of::<GlyphEntry>()
            + self.blits.len() * std::mem::size_of::<Jb2Blit>()
            + self.own_dict_bytes
    }

    /// Counts `bytes` of dictionary that only this mask holds in its memory use.
    pub(crate) fn hold_dictionary(&mut self, bytes: usize) {
        self.own_dict_bytes += bytes;
    }

    /// The pixels that blits copying an earlier symbol cover within a `width` x `height`
    /// canvas, summed over those blits. Every other blit drew a shape its own record
    /// decoded, which already cost its area.
    pub(crate) fn copied_pixels(&self, width: u32, height: u32) -> u64 {
        let (w, h) = (i64::from(width), i64::from(height));
        self.blits
            .iter()
            .filter(|blit| blit.copy)
            .filter_map(|&blit| {
                let (_, g) = self.resolve_glyph(blit)?;
                let x0 = i64::from(blit.x).clamp(0, w);
                let y0 = i64::from(blit.y).clamp(0, h);
                let x1 = (i64::from(blit.x) + i64::from(g.width)).clamp(0, w);
                let y1 = (i64::from(blit.y) + i64::from(g.height)).clamp(0, h);
                Some(((x1 - x0) * (y1 - y0)) as u64)
            })
            .sum()
    }

    #[inline]
    pub(crate) fn resolve_glyph(&self, blit: Jb2Blit) -> Option<(&GlyphArena, GlyphEntry)> {
        if blit.is_non_lib {
            let entry = *self.non_lib.glyphs.get(blit.glyph_index as usize)?;
            Some((&self.non_lib, entry))
        } else {
            let idx = blit.glyph_index as usize;
            if idx < self.shared_count {
                self.shared.as_ref()?.glyph(idx)
            } else {
                let entry = *self.local_lib.glyphs.get(idx - self.shared_count)?;
                Some((&self.local_lib, entry))
            }
        }
    }

    /// Rasterizes a raw-coordinate sub-rectangle `[rx0..rx1, ry0..ry1)` (top-left origin)
    /// into a tightly packed 1-bit-per-pixel mask (`u64` words per row, MSB-first bit 63..0).
    /// Returns `(row_words, bits)`.
    pub(crate) fn rasterize_region_bits(
        &self,
        rx0: i32,
        ry0: i32,
        rw: usize,
        rh: usize,
    ) -> (usize, Vec<u64>) {
        let row_words = rw.div_ceil(64);
        let mut bits = vec![0u64; row_words * rh];
        if rw == 0 || rh == 0 {
            return (row_words, bits);
        }
        let rx1 = rx0 + rw as i32;
        let ry1 = ry0 + rh as i32;

        for &blit in &self.blits {
            let Some((arena, g)) = self.resolve_glyph(blit) else {
                continue;
            };
            if g.width == 0 || g.height == 0 {
                continue;
            }
            let gx0 = blit.x;
            let gy0 = blit.y;
            let gx1 = gx0 + g.width as i32;
            let gy1 = gy0 + g.height as i32;
            if gx1 <= rx0 || gx0 >= rx1 || gy1 <= ry0 || gy0 >= ry1 {
                continue;
            }

            let ix0 = gx0.max(rx0);
            let iy0 = gy0.max(ry0);
            let ix1 = gx1.min(rx1);
            let iy1 = gy1.min(ry1);

            let src_x0 = (ix0 - gx0) as usize;
            let src_y0 = (iy0 - gy0) as usize;
            let dst_x0 = (ix0 - rx0) as usize;
            let dst_y0 = (iy0 - ry0) as usize;
            let copy_w = (ix1 - ix0) as usize;
            let copy_h = (iy1 - iy0) as usize;
            let stride = g.stride as usize;

            for row in 0..copy_h {
                let src_row = &arena.bits
                    [g.offset + (src_y0 + row) * stride..g.offset + (src_y0 + row + 1) * stride];
                let dst_row = &mut bits[(dst_y0 + row) * row_words..(dst_y0 + row + 1) * row_words];

                if src_x0 == 0 && copy_w == g.width as usize {
                    // Fast path: whole glyph row, process byte-by-byte into u64 words!
                    let mut dx = dst_x0;
                    let mut rem = copy_w;
                    for &byte in src_row {
                        if byte == 0 {
                            let step = rem.min(8);
                            dx += step;
                            rem -= step;
                            continue;
                        }
                        let masked = if rem < 8 {
                            byte & (0xFFu8 << (8 - rem))
                        } else {
                            byte
                        };
                        let widx = dx >> 6;
                        let bit_off = dx & 63;
                        if bit_off <= 56 {
                            dst_row[widx] |= (masked as u64) << (56 - bit_off);
                        } else {
                            let hi_shift = bit_off - 56;
                            dst_row[widx] |= (masked as u64) >> hi_shift;
                            if widx + 1 < row_words {
                                dst_row[widx + 1] |= (masked as u64) << (64 - hi_shift);
                            }
                        }
                        let step = rem.min(8);
                        dx += step;
                        rem -= step;
                    }
                } else {
                    for dx_rel in 0..copy_w {
                        let sx = src_x0 + dx_rel;
                        if ((src_row[sx >> 3] >> (7 - (sx & 7))) & 1) != 0 {
                            let dx = dst_x0 + dx_rel;
                            dst_row[dx >> 6] |= 1u64 << (63 - (dx & 63));
                        }
                    }
                }
            }
        }
        (row_words, bits)
    }

    /// Rasterizes a raw-coordinate sub-rectangle `[rx0..rx0+rw, ry0..ry0+rh)` into a pre-allocated
    /// buffer storing the blit index + 1 (`0` = background) for `FGbz` colored masks.
    pub(crate) fn rasterize_region_blit_ids_into(
        &self,
        rx0: i32,
        ry0: i32,
        rw: usize,
        rh: usize,
        ids: &mut [u32],
    ) {
        let len = rw * rh;
        ids[..len].fill(0);
        if rw == 0 || rh == 0 {
            return;
        }
        let rx1 = rx0 + rw as i32;
        let ry1 = ry0 + rh as i32;

        for (blit_idx, &blit) in self.blits.iter().enumerate() {
            let Some((arena, g)) = self.resolve_glyph(blit) else {
                continue;
            };
            if g.width == 0 || g.height == 0 {
                continue;
            }
            let gx0 = blit.x;
            let gy0 = blit.y;
            let gx1 = gx0 + g.width as i32;
            let gy1 = gy0 + g.height as i32;
            if gx1 <= rx0 || gx0 >= rx1 || gy1 <= ry0 || gy0 >= ry1 {
                continue;
            }
            let ix0 = gx0.max(rx0);
            let iy0 = gy0.max(ry0);
            let ix1 = gx1.min(rx1);
            let iy1 = gy1.min(ry1);

            let src_x0 = (ix0 - gx0) as usize;
            let src_y0 = (iy0 - gy0) as usize;
            let dst_x0 = (ix0 - rx0) as usize;
            let dst_y0 = (iy0 - ry0) as usize;
            let copy_w = (ix1 - ix0) as usize;
            let copy_h = (iy1 - iy0) as usize;
            let stride = g.stride as usize;
            let tag = (blit_idx as u32).saturating_add(1);

            for row in 0..copy_h {
                let src_row = &arena.bits
                    [g.offset + (src_y0 + row) * stride..g.offset + (src_y0 + row + 1) * stride];
                let dst_row =
                    &mut ids[(dst_y0 + row) * rw + dst_x0..(dst_y0 + row) * rw + dst_x0 + copy_w];
                for (dx_rel, cell) in dst_row.iter_mut().enumerate() {
                    let sx = src_x0 + dx_rel;
                    if ((src_row[sx >> 3] >> (7 - (sx & 7))) & 1) != 0 {
                        *cell = tag;
                    }
                }
            }
        }
    }
}

/// Arena-based binary decision tree for JB2's multivalue Z'-Coder integer contexts.
#[derive(Clone, Copy, Default)]
struct NumNode {
    ctx: u8,
    left: u32,
    right: u32,
}

const NUM_INT_CONTEXTS: usize = 16;

// Context slot indices matching DjVu v3 Reference Table 7 + §11.4.10.1.
const CTX_RECORD_TYPE: usize = 0;
const CTX_IMAGE_SIZE: usize = 1;
const CTX_MATCH_INDEX: usize = 2;
const CTX_SYM_WIDTH: usize = 3;
const CTX_SYM_HEIGHT: usize = 4;
const CTX_SYM_WIDTH_DIFF: usize = 5;
const CTX_SYM_HEIGHT_DIFF: usize = 6;
const CTX_ABS_COL: usize = 7;
const CTX_ABS_ROW: usize = 8;
const CTX_SAME_LINE_COL: usize = 9;
const CTX_SAME_LINE_ROW: usize = 10;
const CTX_NEW_LINE_COL: usize = 11;
const CTX_NEW_LINE_ROW: usize = 12;
const CTX_COMMENT_LEN: usize = 13;
const CTX_COMMENT_OCTET: usize = 14;
const CTX_DICT_SIZE: usize = 15;

struct NumCoder {
    /// 1-based node indices (`0` = not yet allocated).
    nodes: Vec<NumNode>,
    roots: [u32; NUM_INT_CONTEXTS],
}

impl NumCoder {
    fn new() -> Self {
        let mut nc = Self {
            nodes: Vec::with_capacity(2048),
            roots: [0; NUM_INT_CONTEXTS],
        };
        nc.reset();
        nc
    }

    fn reset(&mut self) {
        self.nodes.clear();
        // Sentinel node at index 0 so 0 means "unallocated".
        self.nodes.push(NumNode::default());
        self.roots = [0; NUM_INT_CONTEXTS];
    }

    #[inline]
    fn alloc_node(&mut self) -> Result<u32> {
        if self.nodes.len() >= MAX_NUMCODER_NODES {
            return Err(Error::LimitExceeded("JB2 numcoder contexts"));
        }
        let id = self.nodes.len() as u32;
        self.nodes.push(NumNode::default());
        Ok(id)
    }

    #[inline]
    fn step_node(&mut self, cur: u32, go_right: bool) -> Result<u32> {
        let next = if go_right {
            self.nodes[cur as usize].right
        } else {
            self.nodes[cur as usize].left
        };
        if next != 0 {
            return Ok(next);
        }
        let id = self.alloc_node()?;
        if go_right {
            self.nodes[cur as usize].right = id;
        } else {
            self.nodes[cur as usize].left = id;
        }
        Ok(id)
    }

    fn decode(&mut self, zp: &mut ZpDecoder<'_>, ctx_id: usize, lo: i32, hi: i32) -> Result<i32> {
        if lo > hi {
            return Err(Error::InvalidJb2(format!(
                "invalid numcoder range {lo}..={hi}"
            )));
        }
        if lo == hi {
            return Ok(lo);
        }
        let mut node = self.roots[ctx_id];
        if node == 0 {
            node = self.alloc_node()?;
            self.roots[ctx_id] = node;
        }

        // Phase 1: sign (0 => negative, 1 => non-negative).
        let negative = if lo >= 0 {
            false
        } else if hi < 0 {
            true
        } else {
            let bit = zp.decode(&mut self.nodes[node as usize].ctx);
            bit == 0
        };
        // Branch left for negative, right for non-negative (Figure 1, §11.2.5).
        node = self.step_node(node, !negative)?;

        let (v_lo, v_hi): (u32, u32) = if negative {
            let max_neg = hi.min(-1);
            ((-max_neg - 1) as u32, (-lo - 1) as u32)
        } else {
            (lo.max(0) as u32, hi as u32)
        };

        // Phase 2: range selection (k = 0..=17).
        // Decoded 0 => in range (enter Phase 3), 1 => not in range (advance to k+1).
        let mut k: u32 = 0;
        let (r_lo, r_hi) = loop {
            if k > 18 {
                return Err(Error::InvalidJb2("integer out of JB2 range".into()));
            }
            let r_lo = (1u32 << k) - 1;
            let r_hi = (1u32 << (k + 1)) - 2;
            let in_range = if v_lo > r_hi {
                false
            } else if v_hi <= r_hi {
                true
            } else {
                zp.decode(&mut self.nodes[node as usize].ctx) == 0
            };
            if in_range {
                node = self.step_node(node, false)?;
                break (r_lo, r_hi);
            } else {
                node = self.step_node(node, true)?;
                k += 1;
            }
        };

        // Phase 3: complete binary tree within [r_lo, r_hi].
        let mut cur_lo = r_lo;
        let mut cur_hi = r_hi;
        while cur_lo < cur_hi {
            let mid = cur_lo + ((cur_hi - cur_lo) >> 1);
            let go_right = if v_hi <= mid {
                false
            } else if v_lo > mid {
                true
            } else {
                zp.decode(&mut self.nodes[node as usize].ctx) != 0
            };
            if go_right {
                cur_lo = mid + 1;
            } else {
                cur_hi = mid;
            }
            if cur_lo < cur_hi {
                node = self.step_node(node, go_right)?;
            }
        }

        let v = cur_lo as i32;
        Ok(if negative { -v - 1 } else { v })
    }
}

/// Limits applied to JB2 decoding to protect against hostile inputs.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Jb2Limits {
    pub max_page_pixels: u64,
    pub max_symbols: usize,
    pub max_blits: usize,
}

/// Decodes a shared JB2 dictionary (`Djbz` chunk).
pub(crate) fn decode_djbz(
    data: &[u8],
    parent_dict: Option<Arc<Jb2Dictionary>>,
    limits: Jb2Limits,
) -> Result<Jb2Dictionary> {
    let mask = decode_jb2_inner(data, parent_dict, true, limits)?;
    // The stream inherits only the first `shared_count` symbols of its parent and numbers
    // its own from there.
    Ok(Jb2Dictionary {
        inherited: if mask.shared.is_some() {
            mask.shared_count
        } else {
            0
        },
        parent: mask.shared,
        local: mask.local_lib,
    })
}

/// Decodes a page JB2 mask (`Sjbz` chunk).
pub(crate) fn decode_sjbz(
    data: &[u8],
    shared_dict: Option<Arc<Jb2Dictionary>>,
    limits: Jb2Limits,
) -> Result<Jb2Mask> {
    decode_jb2_inner(data, shared_dict, false, limits)
}

#[inline]
fn median3(a: i32, b: i32, c: i32) -> i32 {
    if a >= b {
        if b >= c {
            b
        } else if a <= c {
            a
        } else {
            c
        }
    } else if a >= c {
        a
    } else if b <= c {
        b
    } else {
        c
    }
}

fn decode_direct_bitmap(
    zp: &mut ZpDecoder<'_>,
    ctx: &mut [u8; 1024],
    w: usize,
    h: usize,
    scratch: &mut Vec<u8>,
    padded: &mut Vec<u8>,
) {
    scratch.clear();
    if w == 0 || h == 0 {
        return;
    }
    // Padded buffer: 2 zero rows above, 2 zero cols on left, 2 zero cols on right.
    // Eliminates all boundary branches inside the inner pixel loop.
    let stride = w + 4;
    padded.clear();
    padded.resize((h + 2) * stride, 0);

    for y in 0..h {
        let py = y + 2;
        let row_y2_off = (py - 2) * stride;
        let row_y1_off = (py - 1) * stride;
        let row_y0_off = py * stride;

        // Prime sliding shift registers from the 2 left padding zeros + first pixels.
        let mut r2: usize = padded[row_y2_off + 2] as usize;
        let mut r1: usize =
            ((padded[row_y1_off + 2] as usize) << 1) | (padded[row_y1_off + 3] as usize);
        let mut r0: usize = 0;

        for x in 0..w {
            let px = x + 2;
            r2 = ((r2 << 1) | padded[row_y2_off + px + 1] as usize) & 0x07;
            r1 = ((r1 << 1) | padded[row_y1_off + px + 2] as usize) & 0x1F;
            let cidx = (r2 << 7) | (r1 << 2) | (r0 & 0x03);
            let p = zp.decode(&mut ctx[cidx]);
            padded[row_y0_off + px] = p;
            r0 = ((r0 << 1) | p as usize) & 0x03;
        }
    }

    scratch.reserve(w * h);
    for y in 0..h {
        let start = (y + 2) * stride + 2;
        scratch.extend_from_slice(&padded[start..start + w]);
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_refinement_bitmap(
    zp: &mut ZpDecoder<'_>,
    ctx: &mut [u8; 2048],
    w: usize,
    h: usize,
    ref_arena: &GlyphArena,
    ref_entry: GlyphEntry,
    scratch: &mut Vec<u8>,
    padded: &mut Vec<u8>,
    ref_padded: &mut Vec<u8>,
) {
    scratch.clear();
    if w == 0 || h == 0 {
        return;
    }

    // Center alignment per §11.5.10 (top-down coordinates):
    //   cx(W) = (W - 1) / 2
    //   cy_top(H) = H / 2  (lowermost of two central rows when even)
    let cur_cx = ((w - 1) / 2) as i32;
    let cur_cy = (h / 2) as i32;
    let ref_cx = if ref_entry.width > 0 {
        ((ref_entry.width - 1) / 2) as i32
    } else {
        0
    };
    let ref_cy = (ref_entry.height / 2) as i32;
    let dx_ref = ref_cx - cur_cx;
    let dy_ref = ref_cy - cur_cy;

    // Unpack aligned reference window `(w + 2) x (h + 2)` with 1-pixel border once,
    // replacing 7 `get_pixel` calls per pixel with 3 sliding shift registers.
    let rstride = w + 2;
    ref_padded.clear();
    ref_padded.resize((h + 2) * rstride, 0);

    let rw = ref_entry.width as i32;
    let rh = ref_entry.height as i32;
    if rw > 0 && rh > 0 {
        let gstride = ref_entry.stride as usize;
        // For ref_padded coord `(rx, ry)` where `rx = x + 1`, `ry = y + 1`:
        // corresponding ref bitmap pixel is `(mx, my) = (rx - 1 + dx_ref, ry - 1 + dy_ref)`.
        let y_start = (1 - dy_ref).max(0) as usize;
        let y_end = ((rh + 1 - dy_ref).min((h + 2) as i32)).max(0) as usize;
        let x_start = (1 - dx_ref).max(0) as usize;
        let x_end = ((rw + 1 - dx_ref).min((w + 2) as i32)).max(0) as usize;

        for ry in y_start..y_end {
            let my = (ry as i32 - 1 + dy_ref) as usize;
            let src_row = &ref_arena.bits
                [ref_entry.offset + my * gstride..ref_entry.offset + (my + 1) * gstride];
            let dst_row = &mut ref_padded[ry * rstride..(ry + 1) * rstride];
            for (rx, cell) in dst_row.iter_mut().enumerate().take(x_end).skip(x_start) {
                let mx = (rx as i32 - 1 + dx_ref) as usize;
                *cell = (src_row[mx >> 3] >> (7 - (mx & 7))) & 1;
            }
        }
    }

    // Padded current bitmap: 1 zero row above, 1 zero col on left, 1 zero col on right.
    let cstride = w + 2;
    padded.clear();
    padded.resize((h + 1) * cstride, 0);

    for y in 0..h {
        let cy_row = (y + 1) * cstride;
        let cy_prev = y * cstride;
        let ry_top = y * rstride;
        let ry_mid = (y + 1) * rstride;
        let ry_bot = (y + 2) * rstride;

        let mut c_top: usize = padded[cy_prev + 1] as usize;
        let mut c_left: usize = 0;

        // Sliding 3-bit windows for reference middle row (6,7,8) and bottom row (9,10,11).
        let mut r_mid: usize =
            ((ref_padded[ry_mid] as usize) << 1) | ref_padded[ry_mid + 1] as usize;
        let mut r_bot: usize =
            ((ref_padded[ry_bot] as usize) << 1) | ref_padded[ry_bot + 1] as usize;

        for x in 0..w {
            let px = x + 1;
            c_top = ((c_top << 1) | padded[cy_prev + px + 1] as usize) & 0x07;
            let r5 = ref_padded[ry_top + px] as usize;
            r_mid = ((r_mid << 1) | ref_padded[ry_mid + px + 1] as usize) & 0x07;
            r_bot = ((r_bot << 1) | ref_padded[ry_bot + px + 1] as usize) & 0x07;

            let cidx = (c_top << 8) | (c_left << 7) | (r5 << 6) | (r_mid << 3) | r_bot;
            let p = zp.decode(&mut ctx[cidx]);
            padded[cy_row + px] = p;
            c_left = p as usize;
        }
    }

    scratch.reserve(w * h);
    for y in 0..h {
        let start = (y + 1) * cstride + 1;
        scratch.extend_from_slice(&padded[start..start + w]);
    }
}

fn decode_jb2_inner(
    data: &[u8],
    shared_dict: Option<Arc<Jb2Dictionary>>,
    is_dictionary: bool,
    limits: Jb2Limits,
) -> Result<Jb2Mask> {
    let mut zp = ZpDecoder::new(data);
    let mut num = NumCoder::new();
    let mut direct_ctx = [0u8; 1024];
    let mut refine_ctx = [0u8; 2048];
    let mut offset_type_ctx: u8 = 0;
    let mut eventual_ref_ctx: u8 = 0;

    let mut shared_count: usize = 0;
    let mut used_shared: Option<Arc<Jb2Dictionary>> = None;
    let mut local_lib = GlyphArena::default();
    let mut non_lib = GlyphArena::default();
    let mut blits: Vec<Jb2Blit> = Vec::new();
    let mut scratch: Vec<u8> = Vec::new();
    let mut padded: Vec<u8> = Vec::new();
    let mut ref_padded: Vec<u8> = Vec::new();

    // Expect optional REQUIRED_DICT (9) followed by START_OF_DATA (0).
    let mut rec_type = num.decode(&mut zp, CTX_RECORD_TYPE, 0, 11)?;
    if rec_type == 9 {
        let req_size = num.decode(&mut zp, CTX_DICT_SIZE, 0, MAX_NUM_VALUE)? as usize;
        let dict = shared_dict.ok_or_else(|| {
            Error::InvalidJb2(format!(
                "JB2 stream requires shared dictionary of {req_size} symbols, none provided"
            ))
        })?;
        if dict.len() < req_size {
            return Err(Error::InvalidJb2(format!(
                "shared dictionary has {} symbols, JB2 requires {req_size}",
                dict.len()
            )));
        }
        shared_count = req_size;
        used_shared = Some(dict);
        rec_type = num.decode(&mut zp, CTX_RECORD_TYPE, 0, 11)?;
    }
    if rec_type != 0 {
        return Err(Error::InvalidJb2(format!(
            "expected START_OF_DATA (0), got record type {rec_type}"
        )));
    }

    let img_w = num.decode(&mut zp, CTX_IMAGE_SIZE, 0, MAX_NUM_VALUE)? as u32;
    let img_h = num.decode(&mut zp, CTX_IMAGE_SIZE, 0, MAX_NUM_VALUE)? as u32;
    if !is_dictionary && (img_w as u64).saturating_mul(img_h as u64) > limits.max_page_pixels {
        return Err(Error::LimitExceeded("JB2 image pixel count"));
    }
    let _eventual_ref = zp.decode(&mut eventual_ref_ctx);

    // Relative symbol positioning state (1-based bottom-up pixel coordinates per §11.5.8).
    // Before the first symbol, the virtual "first symbol" has bottom-left at the
    // upper-left pixel of the image: (col = 1, row = img_h).
    let mut first_left: i32 = 1;
    let mut first_bottom: i32 = img_h as i32;
    let mut last_right: i32 = 1;
    let mut baseline = [img_h as i32; 3];
    let mut baseline_slot: usize = 0;
    let mut line_sym_count: usize = 0;

    // Positions are worked out in `i64` and kept within `POSITION_LIMIT` of the image, far
    // outside any page, so the arithmetic on them and on the glyph rectangles they
    // anchor can't overflow `i32` however the deltas add up.
    let place = |v: i64| v.clamp(-POSITION_LIMIT, POSITION_LIMIT) as i32;
    let mut decode_relative_pos =
        |zp: &mut ZpDecoder<'_>, num: &mut NumCoder, w: i32, h: i32| -> Result<(i32, i32)> {
            let offset_type = zp.decode(&mut offset_type_ctx);
            let (w, h) = (i64::from(w), i64::from(h));
            let (left, top, bottom, right) = if offset_type != 0 {
                // FIRST (new line): relative to (first_left, first_bottom).
                let dx = num.decode(zp, CTX_NEW_LINE_COL, MIN_NUM_VALUE, MAX_NUM_VALUE)?;
                let dy = num.decode(zp, CTX_NEW_LINE_ROW, MIN_NUM_VALUE, MAX_NUM_VALUE)?;
                let left = place(i64::from(first_left) + i64::from(dx));
                let top = place(i64::from(first_bottom) + i64::from(dy));
                let bottom = place(i64::from(top) - h + 1);
                let right = place(i64::from(left) + w - 1);
                first_left = left;
                first_bottom = bottom;
                last_right = right;
                baseline = [bottom, bottom, bottom];
                baseline_slot = 1;
                line_sym_count = 1;
                (left, top, bottom, right)
            } else {
                // PREVIOUS (same line): x relative to last_right, y relative to baseline median.
                let dx = num.decode(zp, CTX_SAME_LINE_COL, MIN_NUM_VALUE, MAX_NUM_VALUE)?;
                let dy = num.decode(zp, CTX_SAME_LINE_ROW, MIN_NUM_VALUE, MAX_NUM_VALUE)?;
                let base_y = if line_sym_count < 3 {
                    first_bottom
                } else {
                    median3(baseline[0], baseline[1], baseline[2])
                };
                let left = place(i64::from(last_right) + i64::from(dx));
                let bottom = place(i64::from(base_y) + i64::from(dy));
                let top = place(i64::from(bottom) + h - 1);
                let right = place(i64::from(left) + w - 1);
                last_right = right;
                baseline[baseline_slot] = bottom;
                baseline_slot = (baseline_slot + 1) % 3;
                line_sym_count = line_sym_count.saturating_add(1);
                (left, top, bottom, right)
            };
            let _ = (bottom, right);
            // Convert 1-based bottom-up (left, top) to 0-based top-down (x, y).
            let x0 = left - 1;
            let y0 = img_h as i32 - top;
            Ok((x0, y0))
        };

    let mut total_symbol_pixels: u64 = 0;
    let max_symbol_pixels = limits.max_page_pixels.saturating_mul(4).max(64_000_000);

    loop {
        if zp.is_exhausted() {
            return Err(Error::UnexpectedEof);
        }
        let rec = num.decode(&mut zp, CTX_RECORD_TYPE, 0, 11)?;
        let total_lib = shared_count + local_lib.glyphs.len();

        match rec {
            // New symbol direct: 1=image+lib, 2=lib only, 3=image only
            1..=3 => {
                let add_img = rec == 1 || rec == 3;
                let add_lib = rec == 1 || rec == 2;
                if add_lib && total_lib >= limits.max_symbols {
                    return Err(Error::LimitExceeded("JB2 symbol count"));
                }
                if add_img && blits.len() >= limits.max_blits {
                    return Err(Error::LimitExceeded("JB2 blit count"));
                }
                let sw = num.decode(&mut zp, CTX_SYM_WIDTH, 0, MAX_NUM_VALUE)? as u32;
                let sh = num.decode(&mut zp, CTX_SYM_HEIGHT, 0, MAX_NUM_VALUE)? as u32;
                let px = (sw as u64).saturating_mul(sh as u64);
                total_symbol_pixels = total_symbol_pixels.saturating_add(px);
                if px > limits.max_page_pixels || total_symbol_pixels > max_symbol_pixels {
                    return Err(Error::LimitExceeded("JB2 decoded bitmap pixels"));
                }
                decode_direct_bitmap(
                    &mut zp,
                    &mut direct_ctx,
                    sw as usize,
                    sh as usize,
                    &mut scratch,
                    &mut padded,
                );

                if add_img {
                    let (x, y) = decode_relative_pos(&mut zp, &mut num, sw as i32, sh as i32)?;
                    if add_lib {
                        // Store untrimmed for blit if empty borders exist, or store trimmed in lib.
                        // Wait: if borders are trimmed, adjusting (x, y) by the trim offset lets
                        // the blit reuse the exact same trimmed glyph in the library with zero duplication!
                        let (trim_dx, trim_dy, gidx) =
                            push_trimmed_with_offset(&mut local_lib, sw, sh, &scratch);
                        blits.push(Jb2Blit {
                            x: x + trim_dx,
                            y: y + trim_dy,
                            glyph_index: (shared_count + gidx as usize) as u32,
                            is_non_lib: false,
                            copy: false,
                        });
                    } else {
                        let (trim_dx, trim_dy, gidx) =
                            push_trimmed_with_offset(&mut non_lib, sw, sh, &scratch);
                        blits.push(Jb2Blit {
                            x: x + trim_dx,
                            y: y + trim_dy,
                            glyph_index: gidx,
                            is_non_lib: true,
                            copy: false,
                        });
                    }
                } else if add_lib {
                    local_lib.push_from_bytes(sw, sh, &scratch, true);
                }
            }

            // Matched symbol with refinement: 4=image+lib, 5=lib only, 6=image only
            4..=6 => {
                let add_img = rec == 4 || rec == 6;
                let add_lib = rec == 4 || rec == 5;
                if total_lib == 0 {
                    return Err(Error::InvalidJb2(
                        "refinement references empty library".into(),
                    ));
                }
                if add_lib && total_lib >= limits.max_symbols {
                    return Err(Error::LimitExceeded("JB2 symbol count"));
                }
                if add_img && blits.len() >= limits.max_blits {
                    return Err(Error::LimitExceeded("JB2 blit count"));
                }
                let match_idx =
                    num.decode(&mut zp, CTX_MATCH_INDEX, 0, (total_lib - 1) as i32)? as usize;
                let dw = num.decode(&mut zp, CTX_SYM_WIDTH_DIFF, MIN_NUM_VALUE, MAX_NUM_VALUE)?;
                let dh = num.decode(&mut zp, CTX_SYM_HEIGHT_DIFF, MIN_NUM_VALUE, MAX_NUM_VALUE)?;

                let (ref_entry, shared_arena) = if match_idx < shared_count {
                    let (arena, entry) = used_shared
                        .as_ref()
                        .and_then(|dict| dict.glyph(match_idx))
                        .ok_or_else(|| Error::InvalidJb2("missing shared symbol".into()))?;
                    (entry, Some(arena))
                } else {
                    (local_lib.glyphs[match_idx - shared_count], None)
                };

                let sw_i = ref_entry.width as i32 + dw;
                let sh_i = ref_entry.height as i32 + dh;
                if sw_i < 0 || sh_i < 0 || sw_i > MAX_NUM_VALUE || sh_i > MAX_NUM_VALUE {
                    return Err(Error::InvalidJb2(format!(
                        "invalid refined symbol size {sw_i}x{sh_i}"
                    )));
                }
                let sw = sw_i as u32;
                let sh = sh_i as u32;
                let px = (sw as u64).saturating_mul(sh as u64);
                total_symbol_pixels = total_symbol_pixels.saturating_add(px);
                if px > limits.max_page_pixels || total_symbol_pixels > max_symbol_pixels {
                    return Err(Error::LimitExceeded("JB2 decoded bitmap pixels"));
                }

                if let Some(arena) = shared_arena {
                    decode_refinement_bitmap(
                        &mut zp,
                        &mut refine_ctx,
                        sw as usize,
                        sh as usize,
                        arena,
                        ref_entry,
                        &mut scratch,
                        &mut padded,
                        &mut ref_padded,
                    );
                } else {
                    decode_refinement_bitmap(
                        &mut zp,
                        &mut refine_ctx,
                        sw as usize,
                        sh as usize,
                        &local_lib,
                        ref_entry,
                        &mut scratch,
                        &mut padded,
                        &mut ref_padded,
                    );
                }

                if add_img {
                    let (x, y) = decode_relative_pos(&mut zp, &mut num, sw as i32, sh as i32)?;
                    if add_lib {
                        let (trim_dx, trim_dy, gidx) =
                            push_trimmed_with_offset(&mut local_lib, sw, sh, &scratch);
                        blits.push(Jb2Blit {
                            x: x + trim_dx,
                            y: y + trim_dy,
                            glyph_index: (shared_count + gidx as usize) as u32,
                            is_non_lib: false,
                            copy: false,
                        });
                    } else {
                        let (trim_dx, trim_dy, gidx) =
                            push_trimmed_with_offset(&mut non_lib, sw, sh, &scratch);
                        blits.push(Jb2Blit {
                            x: x + trim_dx,
                            y: y + trim_dy,
                            glyph_index: gidx,
                            is_non_lib: true,
                            copy: false,
                        });
                    }
                } else if add_lib {
                    local_lib.push_from_bytes(sw, sh, &scratch, true);
                }
            }

            // Matched symbol copy to image without refinement
            7 => {
                if total_lib == 0 {
                    return Err(Error::InvalidJb2("copy references empty library".into()));
                }
                if blits.len() >= limits.max_blits {
                    return Err(Error::LimitExceeded("JB2 blit count"));
                }
                let match_idx =
                    num.decode(&mut zp, CTX_MATCH_INDEX, 0, (total_lib - 1) as i32)? as usize;
                let entry = if match_idx < shared_count {
                    used_shared
                        .as_ref()
                        .and_then(|dict| dict.glyph(match_idx))
                        .ok_or_else(|| Error::InvalidJb2("missing shared symbol".into()))?
                        .1
                } else {
                    local_lib.glyphs[match_idx - shared_count]
                };
                let (x, y) = decode_relative_pos(
                    &mut zp,
                    &mut num,
                    entry.width as i32,
                    entry.height as i32,
                )?;
                blits.push(Jb2Blit {
                    x,
                    y,
                    glyph_index: match_idx as u32,
                    is_non_lib: false,
                    copy: true,
                });
            }

            // Non-symbol data (absolute location, not added to library)
            8 => {
                if blits.len() >= limits.max_blits {
                    return Err(Error::LimitExceeded("JB2 blit count"));
                }
                let sw = num.decode(&mut zp, CTX_SYM_WIDTH, 0, MAX_NUM_VALUE)? as u32;
                let sh = num.decode(&mut zp, CTX_SYM_HEIGHT, 0, MAX_NUM_VALUE)? as u32;
                let px = (sw as u64).saturating_mul(sh as u64);
                total_symbol_pixels = total_symbol_pixels.saturating_add(px);
                if px > limits.max_page_pixels || total_symbol_pixels > max_symbol_pixels {
                    return Err(Error::LimitExceeded("JB2 decoded bitmap pixels"));
                }
                decode_direct_bitmap(
                    &mut zp,
                    &mut direct_ctx,
                    sw as usize,
                    sh as usize,
                    &mut scratch,
                    &mut padded,
                );
                let col = num.decode(&mut zp, CTX_ABS_COL, 1, (img_w as i32).max(1))?;
                let row = num.decode(&mut zp, CTX_ABS_ROW, 1, (img_h as i32).max(1))?;
                let x = col - 1;
                let y = img_h as i32 - row;
                let (trim_dx, trim_dy, gidx) =
                    push_trimmed_with_offset(&mut non_lib, sw, sh, &scratch);
                blits.push(Jb2Blit {
                    x: x + trim_dx,
                    y: y + trim_dy,
                    glyph_index: gidx,
                    is_non_lib: true,
                    copy: false,
                });
            }

            // NUMCODER_RESET
            9 => {
                num.reset();
            }

            // Comment
            10 => {
                let len = num.decode(&mut zp, CTX_COMMENT_LEN, 0, MAX_NUM_VALUE)? as usize;
                if len > 1024 * 1024 {
                    return Err(Error::LimitExceeded("JB2 comment length"));
                }
                for _ in 0..len {
                    let _ = num.decode(&mut zp, CTX_COMMENT_OCTET, 0, 255)?;
                }
            }

            // END_OF_DATA
            11 => break,

            // Unexpected START_OF_DATA inside stream
            0 => {
                return Err(Error::InvalidJb2("unexpected nested START_OF_DATA".into()));
            }

            other => {
                return Err(Error::InvalidJb2(format!(
                    "unknown JB2 record type {other}"
                )));
            }
        }
    }

    Ok(Jb2Mask {
        width: img_w,
        height: img_h,
        shared: used_shared,
        shared_count,
        local_lib,
        non_lib,
        blits,
        own_dict_bytes: 0,
    })
}

/// Trims empty edge rows/columns and returns `(dx, dy, glyph_index)` where `(dx, dy)`
/// is the top-left offset of the trimmed bitmap inside the original `(width, height)` box.
fn push_trimmed_with_offset(
    arena: &mut GlyphArena,
    width: u32,
    height: u32,
    pixels: &[u8],
) -> (i32, i32, u32) {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 {
        let idx = arena.push_from_bytes(0, 0, &[], false);
        return (0, 0, idx);
    }
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    for y in 0..h {
        let row = &pixels[y * w..(y + 1) * w];
        for (x, &p) in row.iter().enumerate() {
            if p != 0 {
                if x < min_x {
                    min_x = x;
                }
                if x + 1 > max_x {
                    max_x = x + 1;
                }
                if y < min_y {
                    min_y = y;
                }
                if y + 1 > max_y {
                    max_y = y + 1;
                }
            }
        }
    }
    if min_x >= max_x || min_y >= max_y {
        let idx = arena.push_from_bytes(0, 0, &[], false);
        return (0, 0, idx);
    }
    let idx = arena.push_from_bytes(width, height, pixels, true);
    (min_x as i32, min_y as i32, idx)
}
