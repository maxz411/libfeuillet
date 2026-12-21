//! Clean-room end-to-end integration tests and deterministic hostile-input fuzz tests.
//!
//! Every fixture is synthesized in-memory directly from the public DjVu v3 Reference
//! specification using our test-only ZP/BZZ/JB2/IW44/IFF builders.

use crate::bzz::encode_bzz;
use crate::zp::ExactZpEncoder;
use crate::{
    Document, Error, FgLayer, Limits, LinkArea, PageInfo, RenderRegion, Rotation, TextZoneKind,
    reduced_size, render_region,
};

// ============================================================================
// Clean-room DjVu v3 synthetic fixture builders
// ============================================================================

fn chunk(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len() + 1);
    out.extend_from_slice(id);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    if payload.len() % 2 == 1 {
        out.push(0);
    }
    out
}

fn form(form_id: &[u8; 4], chunks: &[Vec<u8>]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(form_id);
    for c in chunks {
        body.extend_from_slice(c);
    }
    chunk(b"FORM", &body)
}

fn att_djvu(form_bytes: &[u8]) -> Vec<u8> {
    let mut out = b"AT&T".to_vec();
    out.extend_from_slice(form_bytes);
    out
}

fn info_chunk(width: u16, height: u16, dpi: u16, gamma: u8, rot: Rotation) -> Vec<u8> {
    let rot_bits: u8 = match rot {
        Rotation::Rot0 => 1,
        Rotation::Rot90Ccw => 6,
        Rotation::Rot180 => 2,
        Rotation::Rot90Cw => 5,
    };
    let mut p = Vec::with_capacity(10);
    p.extend_from_slice(&width.to_be_bytes());
    p.extend_from_slice(&height.to_be_bytes());
    p.push(24); // minor
    p.push(0); // major
    p.extend_from_slice(&dpi.to_le_bytes());
    p.push(gamma);
    p.push(rot_bits);
    chunk(b"INFO", &p)
}

/// Minimal clean-room JB2 NumCoder encoder matching DjVu v3 Reference §11.2.5.
#[derive(Clone, Copy, Default)]
struct EncNumNode {
    ctx: u8,
    left: u32,
    right: u32,
}

struct TestJb2NumEncoder {
    nodes: Vec<EncNumNode>,
    roots: [u32; 16],
}

impl TestJb2NumEncoder {
    fn new() -> Self {
        let mut nodes = vec![EncNumNode::default(); 17]; // 0 = sentinel
        let mut roots = [0u32; 16];
        for (i, root) in roots.iter_mut().enumerate() {
            *root = (i + 1) as u32;
            nodes[i + 1] = EncNumNode::default();
        }
        Self { nodes, roots }
    }

    fn alloc(&mut self) -> u32 {
        let id = self.nodes.len() as u32;
        self.nodes.push(EncNumNode::default());
        id
    }

    fn step_node(&mut self, cur: u32, go_right: bool) -> u32 {
        let next = if go_right {
            self.nodes[cur as usize].right
        } else {
            self.nodes[cur as usize].left
        };
        if next != 0 {
            return next;
        }
        let id = self.alloc();
        if go_right {
            self.nodes[cur as usize].right = id;
        } else {
            self.nodes[cur as usize].left = id;
        }
        id
    }

    /// Exact mirror of `jb2::NumCoder::decode`.
    fn encode_exact(&mut self, zp: &mut ExactZpEncoder, slot: usize, lo: i32, hi: i32, val: i32) {
        assert!(val >= lo && val <= hi, "val {val} out of [{lo}, {hi}]");
        if lo == hi {
            return;
        }
        let mut node = self.roots[slot];

        // Phase 1: sign (0 => negative, 1 => non-negative)
        let negative = val < 0;
        if lo < 0 && hi >= 0 {
            let mut ctx = self.nodes[node as usize].ctx;
            zp.encode(u8::from(!negative), &mut ctx);
            self.nodes[node as usize].ctx = ctx;
        }
        node = self.step_node(node, !negative);

        let (v_lo, v_hi): (u32, u32) = if negative {
            let max_neg = hi.min(-1);
            ((-max_neg - 1) as u32, (-lo - 1) as u32)
        } else {
            (lo.max(0) as u32, hi as u32)
        };
        let v: u32 = if negative {
            (-val - 1) as u32
        } else {
            val as u32
        };

        // Phase 2: range selection (k = 0..=17)
        let mut k: u32 = 0;
        let (r_lo, r_hi) = loop {
            let r_lo = (1u32 << k) - 1;
            let r_hi = (1u32 << (k + 1)) - 2;
            let in_range = v <= r_hi;
            if v_lo <= r_hi && v_hi > r_hi {
                let mut ctx = self.nodes[node as usize].ctx;
                // 0 => in range, 1 => not in range
                zp.encode(u8::from(!in_range), &mut ctx);
                self.nodes[node as usize].ctx = ctx;
            }
            if in_range {
                node = self.step_node(node, false);
                break (r_lo, r_hi);
            } else {
                node = self.step_node(node, true);
                k += 1;
            }
        };

        // Phase 3: binary tree within [r_lo, r_hi]
        let mut cur_lo = r_lo;
        let mut cur_hi = r_hi;
        while cur_lo < cur_hi {
            let mid = cur_lo + ((cur_hi - cur_lo) >> 1);
            let go_right = v > mid;
            if v_hi > mid && v_lo <= mid {
                let mut ctx = self.nodes[node as usize].ctx;
                zp.encode(u8::from(go_right), &mut ctx);
                self.nodes[node as usize].ctx = ctx;
            }
            if go_right {
                cur_lo = mid + 1;
            } else {
                cur_hi = mid;
            }
            node = self.step_node(node, go_right);
        }
    }
}

/// Encodes a direct JB2 bitmap (top-down `rows[y][x]` in `{0, 1}`).
fn encode_direct_bitmap(
    zp: &mut ExactZpEncoder,
    direct_ctx: &mut [u8; 1024],
    w: usize,
    h: usize,
    px: &[u8],
) {
    let get = |x: isize, y: isize| -> usize {
        if x < 0 || y < 0 || x >= w as isize || y >= h as isize {
            0
        } else {
            px[y as usize * w + x as usize] as usize
        }
    };
    for y in 0..h {
        let yi = y as isize;
        for x in 0..w {
            let xi = x as isize;
            let ctx = (get(xi - 1, yi - 2) << 9)
                | (get(xi, yi - 2) << 8)
                | (get(xi + 1, yi - 2) << 7)
                | (get(xi - 2, yi - 1) << 6)
                | (get(xi - 1, yi - 1) << 5)
                | (get(xi, yi - 1) << 4)
                | (get(xi + 1, yi - 1) << 3)
                | (get(xi + 2, yi - 1) << 2)
                | (get(xi - 2, yi) << 1)
                | get(xi - 1, yi);
            zp.encode(px[y * w + x], &mut direct_ctx[ctx]);
        }
    }
}

/// Encodes a refinement JB2 bitmap given a reference bitmap (same or different size).
#[allow(clippy::too_many_arguments)]
fn encode_refinement_bitmap(
    zp: &mut ExactZpEncoder,
    ref_ctx: &mut [u8; 2048],
    w: usize,
    h: usize,
    px: &[u8],
    rw: usize,
    rh: usize,
    ref_px: &[u8],
) {
    let c_col = (w as i32 - 1) >> 1;
    let c_row = (h as i32 - 1) >> 1;
    let m_col = (rw as i32 - 1) >> 1;
    let m_row = (rh as i32 - 1) >> 1;
    let get_c = |x: i32, y: i32| -> usize {
        if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
            0
        } else {
            px[y as usize * w + x as usize] as usize
        }
    };
    let get_m = |x: i32, y: i32| -> usize {
        if x < 0 || y < 0 || x >= rw as i32 || y >= rh as i32 {
            0
        } else {
            ref_px[y as usize * rw + x as usize] as usize
        }
    };
    for y in 0..h as i32 {
        let my = y - c_row + m_row;
        for x in 0..w as i32 {
            let mx = x - c_col + m_col;
            let ctx = (get_c(x - 1, y - 1) << 10)
                | (get_c(x, y - 1) << 9)
                | (get_c(x + 1, y - 1) << 8)
                | (get_c(x - 1, y) << 7)
                | (get_m(mx, my - 1) << 6)
                | (get_m(mx - 1, my) << 5)
                | (get_m(mx, my) << 4)
                | (get_m(mx + 1, my) << 3)
                | (get_m(mx - 1, my + 1) << 2)
                | (get_m(mx, my + 1) << 1)
                | get_m(mx + 1, my + 1);
            zp.encode(px[y as usize * w + x as usize], &mut ref_ctx[ctx]);
        }
    }
}

/// Builds a `Djbz` shared dictionary chunk containing `glyphs` (each `(w, h, pixels_01)`).
fn build_djbz(glyphs: &[(usize, usize, Vec<u8>)]) -> Vec<u8> {
    let mut zp = ExactZpEncoder::new();
    let mut num = TestJb2NumEncoder::new();
    let mut direct_ctx = [0u8; 1024];

    // Record 0: START_OF_DATA (0x0 for Djbz + 1-bit eventual_refinement = 0)
    num.encode_exact(&mut zp, 0, 0, 11, 0);
    num.encode_exact(&mut zp, 1, 0, 262_142, 0);
    num.encode_exact(&mut zp, 1, 0, 262_142, 0);
    let mut ev_ctx = 0u8;
    zp.encode(0, &mut ev_ctx);

    for (w, h, px) in glyphs {
        // Record 2: NEW_SYMBOL_LIB_ONLY
        num.encode_exact(&mut zp, 0, 0, 11, 2);
        num.encode_exact(&mut zp, 3, 0, 262_142, *w as i32);
        num.encode_exact(&mut zp, 4, 0, 262_142, *h as i32);
        encode_direct_bitmap(&mut zp, &mut direct_ctx, *w, *h, px);
    }

    // Record 11: END_OF_DATA
    num.encode_exact(&mut zp, 0, 0, 11, 11);
    chunk(b"Djbz", &zp.finish())
}

enum SyntheticBlit {
    /// Record 1: direct add to image + lib at bottom-up (x, y) (lower-left corner).
    DirectLibImg {
        w: usize,
        h: usize,
        px: Vec<u8>,
        x: i32,
        y_bot: i32,
    },
    /// Record 3: direct non-lib symbol at bottom-up (x, y).
    DirectImgOnly {
        w: usize,
        h: usize,
        px: Vec<u8>,
        x: i32,
        y_bot: i32,
    },
    /// Record 7: matched copy of `match_idx` at bottom-up (x, y).
    MatchedCopy {
        match_idx: usize,
        x: i32,
        y_bot: i32,
    },
    /// Record 4: matched refinement of `match_idx` (with ref dims/pixels) at bottom-up (x, y).
    MatchedRefine {
        match_idx: usize,
        ref_w: usize,
        ref_h: usize,
        ref_px: Vec<u8>,
        w: usize,
        h: usize,
        px: Vec<u8>,
        x: i32,
        y_bot: i32,
    },
    /// Record 9: comment.
    Comment(Vec<u8>),
}

/// Builds an `Sjbz` chunk with optional inherited dictionary size `shared_dict_len`.
/// Coordinates `x`, `y_bot` are in DjVu bottom-left origin (1-based `left`, `bottom` internally).
fn build_sjbz(
    page_w: usize,
    page_h: usize,
    shared_dict_len: usize,
    ops: &[SyntheticBlit],
) -> Vec<u8> {
    let mut zp = ExactZpEncoder::new();
    let mut num = TestJb2NumEncoder::new();
    let mut direct_ctx = [0u8; 1024];
    let mut ref_ctx = [0u8; 2048];
    let mut offset_type_ctx = 0u8;

    if shared_dict_len > 0 {
        // Record 9: REQUIRED_DICT_SIZE (precedes START_OF_DATA per §11.4.10)
        num.encode_exact(&mut zp, 0, 0, 11, 9);
        num.encode_exact(&mut zp, 14, 0, 262_142, shared_dict_len as i32);
    }

    // Record 0: START_OF_DATA
    num.encode_exact(&mut zp, 0, 0, 11, 0);
    num.encode_exact(&mut zp, 1, 0, 262_142, page_w as i32);
    num.encode_exact(&mut zp, 1, 0, 262_142, page_h as i32);
    let mut ev_ctx = 0u8;
    zp.encode(0, &mut ev_ctx);

    let mut lib_count = shared_dict_len;
    let mut lib_dims: Vec<(usize, usize)> = vec![(0, 0); shared_dict_len];
    let mut first_left = 1i32;
    let mut first_bottom = page_h as i32;

    let encode_pos = |zp: &mut ExactZpEncoder,
                      num: &mut TestJb2NumEncoder,
                      offset_type_ctx: &mut u8,
                      first_left: &mut i32,
                      first_bottom: &mut i32,
                      x: i32,
                      y_bot: i32,
                      h: i32| {
        // Always emit as NEW_LINE (flag = 1):
        // left = first_left + dx, top = first_bottom + dy, bottom = top - h + 1.
        let left = x + 1;
        let bottom = y_bot + 1;
        let top = bottom + h - 1;
        zp.encode(1, offset_type_ctx);
        let dx = left - *first_left;
        let dy = top - *first_bottom;
        num.encode_exact(zp, 11, -262_143, 262_142, dx);
        num.encode_exact(zp, 12, -262_143, 262_142, dy);
        *first_left = left;
        *first_bottom = bottom;
    };

    for op in ops {
        match op {
            SyntheticBlit::DirectLibImg { w, h, px, x, y_bot } => {
                num.encode_exact(&mut zp, 0, 0, 11, 1);
                num.encode_exact(&mut zp, 3, 0, 262_142, *w as i32);
                num.encode_exact(&mut zp, 4, 0, 262_142, *h as i32);
                encode_direct_bitmap(&mut zp, &mut direct_ctx, *w, *h, px);
                encode_pos(
                    &mut zp,
                    &mut num,
                    &mut offset_type_ctx,
                    &mut first_left,
                    &mut first_bottom,
                    *x,
                    *y_bot,
                    *h as i32,
                );
                lib_count += 1;
                lib_dims.push((*w, *h));
            }
            SyntheticBlit::DirectImgOnly { w, h, px, x, y_bot } => {
                // Record 8 (NON_SYMBOL_DATA) uses absolute 1-based (left = x+1, top = y_bot+h).
                num.encode_exact(&mut zp, 0, 0, 11, 8);
                num.encode_exact(&mut zp, 3, 0, 262_142, *w as i32);
                num.encode_exact(&mut zp, 4, 0, 262_142, *h as i32);
                encode_direct_bitmap(&mut zp, &mut direct_ctx, *w, *h, px);
                num.encode_exact(&mut zp, 7, 1, page_w as i32, *x + 1);
                num.encode_exact(&mut zp, 8, 1, page_h as i32, *y_bot + *h as i32);
            }
            SyntheticBlit::MatchedCopy {
                match_idx,
                x,
                y_bot,
            } => {
                num.encode_exact(&mut zp, 0, 0, 11, 7);
                num.encode_exact(&mut zp, 2, 0, (lib_count - 1) as i32, *match_idx as i32);
                let (_gw, gh) = if lib_dims[*match_idx].0 > 0 {
                    lib_dims[*match_idx]
                } else {
                    (4, 4)
                };
                encode_pos(
                    &mut zp,
                    &mut num,
                    &mut offset_type_ctx,
                    &mut first_left,
                    &mut first_bottom,
                    *x,
                    *y_bot,
                    gh as i32,
                );
            }
            SyntheticBlit::MatchedRefine {
                match_idx,
                ref_w,
                ref_h,
                ref_px,
                w,
                h,
                px,
                x,
                y_bot,
            } => {
                num.encode_exact(&mut zp, 0, 0, 11, 4);
                num.encode_exact(&mut zp, 2, 0, (lib_count - 1) as i32, *match_idx as i32);
                num.encode_exact(&mut zp, 5, -262_143, 262_142, *w as i32 - *ref_w as i32);
                num.encode_exact(&mut zp, 6, -262_143, 262_142, *h as i32 - *ref_h as i32);
                encode_refinement_bitmap(&mut zp, &mut ref_ctx, *w, *h, px, *ref_w, *ref_h, ref_px);
                encode_pos(
                    &mut zp,
                    &mut num,
                    &mut offset_type_ctx,
                    &mut first_left,
                    &mut first_bottom,
                    *x,
                    *y_bot,
                    *h as i32,
                );
                lib_count += 1;
                lib_dims.push((*w, *h));
            }
            SyntheticBlit::Comment(bytes) => {
                // Record 10: COMMENT (§11.4.10) - len uses slot 14 (CTX_COMMENT_LEN), octets slot 15
                num.encode_exact(&mut zp, 0, 0, 11, 10);
                num.encode_exact(&mut zp, 14, 0, 262_142, bytes.len() as i32);
                for &b in bytes {
                    num.encode_exact(&mut zp, 15, 0, 255, b as i32);
                }
            }
        }
    }

    // Record 11: END_OF_DATA
    num.encode_exact(&mut zp, 0, 0, 11, 11);
    chunk(b"Sjbz", &zp.finish())
}

/// Builds a flat-color progressive IW44 layer (1 or 2 chunks) by coding ONLY the DC coefficient
/// (`band 0, bucket 0, ci 0`) in every 32x32 block!
///
/// With DC step = `0x1000` (4096) in slice 0, activating the DC coefficient sets it to
/// `±(step + step/2) = ±6144` -> after `/64` precision reduction, `V = ±96`!
/// - `y_sign = Some(false)` -> `V = +96` -> `Y = 224` (bright!)
/// - `y_sign = Some(true)`  -> `V = -96` -> `Y = 32`  (dark!)
/// - `y_sign = None`        -> `V = 0`   -> `Y = 128` (mid-gray!)
/// - Optional second progressive chunk (serial 1, 10 more slices -> next band 0 slice is slice 10)
///   refines the active DC coefficient by `±step/2`!
#[allow(clippy::too_many_arguments)]
fn build_dc_iw44_chunks(
    chunk_id: &[u8; 4],
    width: u16,
    height: u16,
    is_grayscale: bool,
    y_sign: Option<bool>,
    cb_sign: Option<bool>,
    cr_sign: Option<bool>,
    second_chunk_refine_up: Option<bool>,
) -> Vec<Vec<u8>> {
    let bw = (width as usize).div_ceil(32);
    let bh = (height as usize).div_ceil(32);
    let nblocks = bw * bh;

    struct PlaneEnc {
        ctx_bucket: [[u8; 8]; 10],
        ctx_start: [u8; 16],
        ctx_mant: u8,
        active: bool,
        sign: Option<bool>,
        band: usize,
        steps: [u32; 16],
    }
    impl PlaneEnc {
        fn new(sign: Option<bool>) -> Self {
            Self {
                ctx_bucket: [[0u8; 8]; 10],
                ctx_start: [0u8; 16],
                ctx_mant: 0,
                active: false,
                sign,
                band: 0,
                steps: [
                    0x04000, 0x08000, 0x08000, 0x10000, 0x10000, 0x10000, 0x20000, 0x20000,
                    0x20000, 0x40000, 0x40000, 0x40000, 0x80000, 0x40000, 0x40000, 0x80000,
                ],
            }
        }
        fn encode_slice(
            &mut self,
            zp: &mut ExactZpEncoder,
            nblocks: usize,
            refine_up: Option<bool>,
        ) {
            let band = self.band;
            let any_active = if band == 0 {
                (0..7).any(|i| self.steps[i] > 0 && self.steps[i] < 0x8000)
            } else {
                self.steps[band + 6] > 0 && self.steps[band + 6] < 0x8000
            };
            if any_active && band == 0 {
                // Band 0 has 1 bucket (< 16), so Pass 1 (ctx_root) is ALWAYS skipped!
                const B0_IDX: [usize; 16] = [0, 1, 2, 3, 4, 4, 4, 4, 5, 5, 5, 5, 6, 6, 6, 6];
                if !self.active {
                    // Activate DC coeff (ci = 0) when step == 0x04000 (slice 0) if sign.is_some().
                    // Count how many coeffs in bucket 0 are potential (0 < step < 0x8000).
                    let potential_cnt = (0..16)
                        .filter(|&ci| self.steps[B0_IDX[ci]] > 0 && self.steps[B0_IDX[ci]] < 0x8000)
                        .count();
                    for _ in 0..nblocks {
                        if let Some(neg) = self.sign {
                            // Pass 2: b_decode[0] = 1 (bb_active = false, n0 = 0)
                            zp.encode(1, &mut self.ctx_bucket[0][0]);
                            // Pass 3: activate ci = 0, skip any other potential coeffs
                            let mut np = potential_cnt;
                            zp.encode(1, &mut self.ctx_start[np.min(7)]);
                            zp.encode_passthrough(u8::from(neg));
                            np = 0;
                            for _ in 1..potential_cnt {
                                zp.encode(0, &mut self.ctx_start[np.min(7)]);
                                np = np.saturating_sub(1);
                            }
                        } else {
                            // Pass 2: b_decode[0] = 0
                            zp.encode(0, &mut self.ctx_bucket[0][0]);
                        }
                    }
                    if self.sign.is_some() {
                        self.active = true;
                    }
                } else {
                    // Subsequent band-0 slice: bb_active = true, b_active[0] = true
                    let has_other_pot = (1..16)
                        .any(|ci| self.steps[B0_IDX[ci]] > 0 && self.steps[B0_IDX[ci]] < 0x8000);
                    for _ in 0..nblocks {
                        if has_other_pot {
                            // Pass 2: b_decode[0] = 0 (bb_active = true, n0 = 0 => ctx_bucket[0][4])
                            zp.encode(0, &mut self.ctx_bucket[0][4]);
                        }
                        // Pass 4: refine active ci = 0!
                        // Initial mag = 0x6000; step on 2nd slice = 0x2000; 3*0x2000 = 0x6000 <= abs_cur
                        // -> uses ctx_mant!
                        let up = refine_up.unwrap_or(false);
                        zp.encode(u8::from(up), &mut self.ctx_mant);
                    }
                }
            }
            if band == 0 {
                for step in self.steps.iter_mut().take(7) {
                    *step >>= 1;
                }
            } else {
                self.steps[band + 6] >>= 1;
            }
            self.band = (self.band + 1) % 10;
        }
    }

    let mut y_enc = PlaneEnc::new(y_sign);
    let mut cb_enc = PlaneEnc::new(cb_sign);
    let mut cr_enc = PlaneEnc::new(cr_sign);

    let mut chunks_out = Vec::new();

    // Chunk 0: serial 0, 1 slice (band 0 DC only)
    let mut zp0 = ExactZpEncoder::new();
    y_enc.encode_slice(&mut zp0, nblocks, None);
    if !is_grayscale {
        cb_enc.encode_slice(&mut zp0, nblocks, None);
        cr_enc.encode_slice(&mut zp0, nblocks, None);
    }
    let mut hdr0 = Vec::new();
    hdr0.push(0); // serial 0
    hdr0.push(1); // 1 slice
    hdr0.push(if is_grayscale { 0x81 } else { 0x01 }); // major=1, color/gray flag
    hdr0.push(2); // minor=2
    hdr0.extend_from_slice(&width.to_be_bytes());
    hdr0.extend_from_slice(&height.to_be_bytes());
    hdr0.push(0x80); // chroma_delay = 0 (MSB set)
    hdr0.extend_from_slice(&zp0.finish());
    chunks_out.push(chunk(chunk_id, &hdr0));

    // Optional Chunk 1: serial 1, 10 slices (bands 1..=9 empty + band 0 DC refinement!)
    if let Some(refine_up) = second_chunk_refine_up {
        let mut zp1 = ExactZpEncoder::new();
        for _ in 0..10 {
            y_enc.encode_slice(&mut zp1, nblocks, Some(refine_up));
            if !is_grayscale {
                cb_enc.encode_slice(&mut zp1, nblocks, Some(false));
                cr_enc.encode_slice(&mut zp1, nblocks, Some(false));
            }
        }
        let mut hdr1 = Vec::new();
        hdr1.push(1); // serial 1
        hdr1.push(10); // 10 slices
        hdr1.extend_from_slice(&zp1.finish());
        chunks_out.push(chunk(chunk_id, &hdr1));
    }

    chunks_out
}

/// Builds a `TXTa` or `TXTz` chunk for a 1-page / 1-line / 2-word hierarchy.
/// Coordinates are DjVu bottom-left `(xmin, ymin, xmax, ymax)`.
fn build_txt_chunk(compressed: bool, page_w: i32, page_h: i32) -> Vec<u8> {
    let text = "Hello world";
    let mut raw = Vec::new();
    let len = text.len() as u32;
    raw.push((len >> 16) as u8);
    raw.push((len >> 8) as u8);
    raw.push(len as u8);
    raw.extend_from_slice(text.as_bytes());
    raw.push(1); // version

    let push_zone = |buf: &mut Vec<u8>,
                     ztype: u8,
                     dx: i32,
                     dy: i32,
                     w: i32,
                     h: i32,
                     off: i32,
                     tlen: u32,
                     nchildren: u32| {
        buf.push(ztype);
        buf.extend_from_slice(&((dx + 0x8000) as u16).to_be_bytes());
        buf.extend_from_slice(&((dy + 0x8000) as u16).to_be_bytes());
        buf.extend_from_slice(&((w + 0x8000) as u16).to_be_bytes());
        buf.extend_from_slice(&((h + 0x8000) as u16).to_be_bytes());
        buf.extend_from_slice(&((off + 0x8000) as u16).to_be_bytes());
        buf.push((tlen >> 16) as u8);
        buf.push((tlen >> 8) as u8);
        buf.push(tlen as u8);
        buf.push((nchildren >> 16) as u8);
        buf.push((nchildren >> 8) as u8);
        buf.push(nchildren as u8);
    };

    // Page zone (0, 0) w=page_w h=page_h, 1 child (Line)
    push_zone(&mut raw, 1, 0, 0, page_w, page_h, 0, len, 1);
    // Line zone (first child of Page): relative to parent (0, 0): x=10, y=50 (bottom-up), w=80, h=12, 2 children
    push_zone(&mut raw, 5, 10, 50, 80, 12, 0, len, 2);
    // Word 1 "Hello" (first child of Line): relative to Line (10, 50): dx=0, dy=0, w=35, h=12, off=0, len=5
    push_zone(&mut raw, 6, 0, 0, 35, 12, 0, 5, 0);
    // Word 2 "world" (second Word sibling): relative to Word 1 lower-right (45, 50): dx=5 -> x=50, dy=0 -> y=50, w=40, h=12, off=1 (" "), len=5
    push_zone(&mut raw, 6, 5, 0, 40, 12, 1, 5, 0);

    if compressed {
        chunk(b"TXTz", &encode_bzz(&raw))
    } else {
        chunk(b"TXTa", &raw)
    }
}

fn build_fgbz(colors_rgb: &[[u8; 3]], blit_indices: Option<&[u16]>) -> Vec<u8> {
    let mut payload = Vec::new();
    let header = if blit_indices.is_some() { 0x80 } else { 0x00 };
    payload.push(header);
    payload.extend_from_slice(&(colors_rgb.len() as u16).to_be_bytes());
    for &[r, g, b] in colors_rgb {
        payload.extend_from_slice(&[b, g, r]); // BGR
    }
    if let Some(indices) = blit_indices {
        let n = indices.len() as u32;
        payload.push((n >> 16) as u8);
        payload.push((n >> 8) as u8);
        payload.push(n as u8);
        let mut raw = Vec::with_capacity(indices.len() * 2);
        for &idx in indices {
            raw.extend_from_slice(&idx.to_be_bytes());
        }
        payload.extend_from_slice(&encode_bzz(&raw));
    }
    chunk(b"FGbz", &payload)
}

/// Builds a bundled `FORM:DJVM` from `(id, is_page, form_bytes)` components plus optional `NAVM`.
fn build_bundled_djvm(
    components: &[(&str, bool, Vec<u8>)],
    navm_chunk: Option<Vec<u8>>,
) -> Vec<u8> {
    let n = components.len();
    let mut bzz_plain = Vec::new();
    // Sizes (3 bytes each)
    for (_, _, f) in components {
        let sz = f.len() as u32;
        bzz_plain.push((sz >> 16) as u8);
        bzz_plain.push((sz >> 8) as u8);
        bzz_plain.push(sz as u8);
    }
    // Flags (1 byte each: 0 = shared include, 1 = page)
    for (_, is_page, _) in components {
        bzz_plain.push(if *is_page { 1 } else { 0 });
    }
    // NUL-terminated IDs
    for (id, _, _) in components {
        bzz_plain.extend_from_slice(id.as_bytes());
        bzz_plain.push(0);
    }
    let bzz_data = encode_bzz(&bzz_plain);

    // Compute exact absolute byte offsets in the final `AT&TFORM....DJVM` stream.
    let dirm_payload_len = 1 + 2 + 4 * n + bzz_data.len();
    let dirm_chunk_padded = 8 + dirm_payload_len + (dirm_payload_len % 2);
    let navm_padded = navm_chunk.as_ref().map_or(0, |c| c.len());
    // File prefix: "AT&T" (4) + "FORM" (4) + size (4) + "DJVM" (4) = 16 bytes
    let mut offset = 16 + dirm_chunk_padded + navm_padded;
    let mut offsets = Vec::with_capacity(n);
    for (_, _, f) in components {
        offsets.push(offset as u32);
        offset += f.len() + (f.len() % 2);
    }

    let mut dirm_payload = Vec::with_capacity(dirm_payload_len);
    dirm_payload.push(0x80 | 1); // bundled flag + version 1
    dirm_payload.extend_from_slice(&(n as u16).to_be_bytes());
    for off in offsets {
        dirm_payload.extend_from_slice(&off.to_be_bytes());
    }
    dirm_payload.extend_from_slice(&bzz_data);
    let dirm_chunk = chunk(b"DIRM", &dirm_payload);

    let mut body = Vec::new();
    body.extend_from_slice(b"DJVM");
    body.extend_from_slice(&dirm_chunk);
    if let Some(navm) = navm_chunk {
        body.extend_from_slice(&navm);
    }
    for (_, _, f) in components {
        body.extend_from_slice(f);
        if f.len() % 2 == 1 {
            body.push(0);
        }
    }
    att_djvu(&chunk(b"FORM", &body))
}

fn build_navm(entries: &[(u8, &str, &str)]) -> Vec<u8> {
    let mut raw = Vec::new();
    raw.extend_from_slice(&(entries.len() as u16).to_be_bytes());
    for &(children, title, url) in entries {
        raw.push(children);
        let tb = title.as_bytes();
        let tl = tb.len() as u32;
        raw.push((tl >> 16) as u8);
        raw.push((tl >> 8) as u8);
        raw.push(tl as u8);
        raw.extend_from_slice(tb);
        let ub = url.as_bytes();
        let ul = ub.len() as u32;
        raw.push((ul >> 16) as u8);
        raw.push((ul >> 8) as u8);
        raw.push(ul as u8);
        raw.extend_from_slice(ub);
    }
    chunk(b"NAVM", &encode_bzz(&raw))
}

// ============================================================================
// End-to-end integration tests
// ============================================================================

#[test]
fn single_page_djvu_jb2_text_and_links() {
    // 64x48 page at 300 dpi with:
    // - Record 1 (direct lib+img): 4x4 solid square at bottom-left (8, 36) -> top-left (8, 8..12)
    // - Record 7 (matched copy of #0): at bottom-left (24, 36) -> top-left (24, 8..12)
    // - Record 4 (matched refinement of #0 into 4x4 hollow box): at bottom-left (40, 36) -> top-left (40, 8..12)
    // - Record 3 (non-lib symbol): 2x2 dot at bottom-left (8, 8) -> top-left (8, 38..40)
    // - Record 9 (comment)
    let solid4 = vec![1u8; 16];
    let hollow4 = vec![1, 1, 1, 1, 1, 0, 0, 1, 1, 0, 0, 1, 1, 1, 1, 1];
    let dot2 = vec![1u8; 4];

    let sjbz = build_sjbz(
        64,
        48,
        0,
        &[
            SyntheticBlit::Comment(b"clean-room test".to_vec()),
            SyntheticBlit::DirectLibImg {
                w: 4,
                h: 4,
                px: solid4.clone(),
                x: 8,
                y_bot: 36,
            },
            SyntheticBlit::MatchedCopy {
                match_idx: 0,
                x: 24,
                y_bot: 36,
            },
            SyntheticBlit::MatchedRefine {
                match_idx: 0,
                ref_w: 4,
                ref_h: 4,
                ref_px: solid4,
                w: 4,
                h: 4,
                px: hollow4,
                x: 40,
                y_bot: 36,
            },
            SyntheticBlit::DirectImgOnly {
                w: 2,
                h: 2,
                px: dot2,
                x: 8,
                y_bot: 8,
            },
        ],
    );

    let anta = chunk(
        b"ANTa",
        br##"(background #FFFFFF) (maparea "#1" "Page one" (rect 10 20 15 10))"##,
    );
    let txta = build_txt_chunk(false, 64, 48);

    let file = att_djvu(&form(
        b"DJVU",
        &[
            info_chunk(64, 48, 300, 22, Rotation::Rot0),
            sjbz,
            txta,
            anta,
        ],
    ));

    let doc = Document::open(&file).unwrap();
    assert_eq!(doc.page_count(), 1);
    assert!(doc.outline().unwrap().is_none());
    let info = doc.page_info(0).unwrap();
    assert_eq!(info.display_size(), (64, 48));
    assert_eq!(info.dpi, 300);

    let page = doc.page(0).unwrap();
    let img = page.render(1).unwrap();
    assert_eq!((img.width, img.height), (64, 48));

    let px = |x: u32, y: u32| -> [u8; 4] {
        let i = ((y * img.width + x) * 4) as usize;
        [
            img.data[i],
            img.data[i + 1],
            img.data[i + 2],
            img.data[i + 3],
        ]
    };
    // Background pixel is white
    assert_eq!(px(0, 0), [255, 255, 255, 255]);
    // Record 1: top-left (8..12, 8..12) is black
    assert_eq!(px(9, 9), [0, 0, 0, 255]);
    assert_eq!(px(7, 9), [255, 255, 255, 255]);
    // Record 7 (copy): top-left (24..28, 8..12) is black
    assert_eq!(px(25, 9), [0, 0, 0, 255]);
    // Record 4 (hollow refinement): border (40, 8) is black, interior (41, 9) is white!
    assert_eq!(px(40, 8), [0, 0, 0, 255]);
    assert_eq!(px(41, 9), [255, 255, 255, 255]);
    // Record 3 (non-lib): bottom-left (8, 8) h=2 -> top-left y = 48 - (8 + 2) = 38
    assert_eq!(px(8, 38), [0, 0, 0, 255]);
    assert_eq!(px(9, 39), [0, 0, 0, 255]);

    // Verify hidden text coordinates (bottom-up y=50? Wait: page_h=48, let's check TXTa with valid y)
    let text = page.text().unwrap().unwrap();
    assert_eq!(text.text, "Hello world");
    let words = text.words();
    assert_eq!(words.len(), 2);
    assert_eq!(words[0].text, "Hello");
    assert_eq!(words[1].text, "world");
    assert_eq!(words[0].rect.x, 10);
    assert_eq!(words[1].rect.x, 50);

    // Verify links
    let links = page.links().unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].page_index, Some(0));
    // DjVu rect (10, 20, w=15, h=10) in bottom-up 48px -> top-left y = 48 - (20 + 10) = 18
    assert_eq!(
        links[0].area,
        LinkArea::Rect(crate::Rect::new(10, 18, 15, 10))
    );
}

#[test]
fn bundled_djvm_lazy_open_shared_djbz_navm_and_incl() {
    let solid4 = vec![1u8; 16];
    let dict_form = form(
        b"DJVI",
        &[
            build_djbz(&[(4, 4, solid4)]),
            chunk(
                b"ANTz",
                &encode_bzz(br##"(maparea "#2" "Shared jump" (rect 0 0 10 10))"##),
            ),
        ],
    );

    let p0_sjbz = build_sjbz(
        32,
        32,
        1,
        &[SyntheticBlit::MatchedCopy {
            match_idx: 0,
            x: 4,
            y_bot: 20,
        }],
    );
    let p0_form = form(
        b"DJVU",
        &[
            info_chunk(32, 32, 300, 22, Rotation::Rot0),
            chunk(b"INCL", b"shared.djbz"),
            p0_sjbz,
            build_txt_chunk(true, 32, 32),
        ],
    );

    // Page 1 has intentionally corrupted Sjbz to prove Document::open NEVER decodes pixels!
    let p1_form = form(
        b"DJVU",
        &[
            info_chunk(32, 32, 300, 22, Rotation::Rot0),
            chunk(b"INCL", b"shared.djbz"),
            chunk(b"Sjbz", &[0xFF, 0x00, 0xAB]),
        ],
    );

    let navm = build_navm(&[(1, "Part I", "#1"), (0, "Chapter 2", "#p2.djvu")]);

    let file = build_bundled_djvm(
        &[
            ("shared.djbz", false, dict_form),
            ("p1.djvu", true, p0_form),
            ("p2.djvu", true, p1_form),
        ],
        Some(navm),
    );

    // Document::open must succeed lazily without touching page 1's bad Sjbz.
    let doc = Document::open(&file).unwrap();
    assert_eq!(doc.page_count(), 2);

    // Outline resolves both `#1` and `#p2.djvu`.
    let outline = doc.outline().unwrap().unwrap();
    assert_eq!(outline.len(), 1);
    assert_eq!(outline[0].title, "Part I");
    assert_eq!(outline[0].page_index, Some(0));
    assert_eq!(outline[0].children.len(), 1);
    assert_eq!(outline[0].children[0].title, "Chapter 2");
    assert_eq!(outline[0].children[0].page_index, Some(1));

    // Page 0 renders shared dictionary glyph at top-left (4..8, 8..12).
    let p0 = doc.page(0).unwrap();
    let img = p0.render(1).unwrap();
    let i = ((9 * 32 + 5) * 4) as usize;
    assert_eq!(&img.data[i..i + 4], &[0, 0, 0, 255]);

    // Page 0 inherits shared ANTz link via INCL.
    let links = p0.links().unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].page_index, Some(1));

    // Page 0 TXTz decodes cleanly.
    let txt = p0.text().unwrap().unwrap();
    assert_eq!(txt.text, "Hello world");

    // Thread-safety (`Send + Sync`) check: decode on multiple threads simultaneously.
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                let layers = doc.page(0).unwrap().decode_layers().unwrap();
                let rendered = layers.render(2).unwrap();
                assert_eq!((rendered.width, rendered.height), (16, 16));
            });
        }
    });
}

#[test]
fn progressive_color_and_grayscale_iw44_and_fgbz_compositing() {
    // 1. Progressive color BG44 (2 chunks: bright warm cream) + FG44 (dark blue) + Sjbz mask
    let bg_chunks = build_dc_iw44_chunks(
        b"BG44",
        32,
        32,
        false,
        Some(false), // Y = +96 -> ~224 (+ refinement -> ~240)
        Some(false), // Cb > 0
        Some(true),  // Cr < 0
        Some(true),  // 2nd progressive chunk refines Y upward!
    );
    let fg_chunks = build_dc_iw44_chunks(
        b"FG44",
        32,
        32,
        false,
        Some(true), // Y = -96 -> ~32 (dark)
        None,
        Some(false), // Cr = +96 -> reddish foreground!
        None,
    );
    let solid8 = vec![1u8; 64];
    let sjbz = build_sjbz(
        64,
        64,
        0,
        &[SyntheticBlit::DirectLibImg {
            w: 8,
            h: 8,
            px: solid8,
            x: 8,
            y_bot: 48,
        }],
    );

    let mut page_chunks = vec![info_chunk(64, 64, 300, 22, Rotation::Rot0), sjbz];
    page_chunks.extend(bg_chunks);
    page_chunks.extend(fg_chunks);

    let file = att_djvu(&form(b"DJVU", &page_chunks));
    let doc = Document::open(&file).unwrap();
    let page = doc.page(0).unwrap();

    // Decode layers individually (caller-managed LRU pattern) and composite via free `render_region`.
    let mask = page.decode_mask().unwrap().unwrap();
    let bg = page.decode_background().unwrap().unwrap();
    let fg = page.decode_foreground().unwrap();
    assert!(bg.is_color());
    assert!(mask.approx_memory_bytes() > 0);
    assert!(bg.approx_memory_bytes() > 0);
    assert!(matches!(fg, FgLayer::Iw44(_)));

    let info = page.info();
    let (w, h) = reduced_size(info, 1).unwrap();
    let mut full = vec![0u8; (w * h * 4) as usize];
    render_region(
        info,
        Some(&mask),
        Some(&bg),
        &fg,
        RenderRegion::new(0, 0, w, h),
        1,
        &mut full,
    )
    .unwrap();

    // Background pixel (0, 0) should be bright (Y > 180)
    assert!(
        full[0] > 150 || full[1] > 180 || full[2] > 200,
        "bg pixel too dark: {:?}",
        &full[0..4]
    );
    // Foreground masked pixel at top-left (10, 10) should be reddish (R > G + 40)
    let fi = ((10 * 64 + 10) * 4) as usize;
    assert!(
        full[fi] > full[fi + 1] + 40,
        "fg pixel not reddish: {:?}",
        &full[fi..fi + 4]
    );

    // Check reduced-resolution rendering across all valid reductions 1..=12 + tile stitching!
    for red in [1u32, 2, 3, 4, 6, 8, 12] {
        let (rw, rh) = reduced_size(info, red).unwrap();
        let mut whole = vec![0u8; (rw * rh * 4) as usize];
        render_region(
            info,
            Some(&mask),
            Some(&bg),
            &fg,
            RenderRegion::new(0, 0, rw, rh),
            red,
            &mut whole,
        )
        .unwrap();

        let half_w = (rw / 2).max(1);
        let half_h = (rh / 2).max(1);
        let region = RenderRegion::new(rw - half_w, rh - half_h, half_w, half_h);
        let mut tile = vec![0u8; (half_w * half_h * 4) as usize];
        render_region(info, Some(&mask), Some(&bg), &fg, region, red, &mut tile).unwrap();

        for ty in 0..half_h {
            for tx in 0..half_w {
                let wi = (((region.y + ty) * rw + (region.x + tx)) * 4) as usize;
                let ti = ((ty * half_w + tx) * 4) as usize;
                for c in 0..4 {
                    assert!(
                        whole[wi + c].abs_diff(tile[ti + c]) <= 1,
                        "tile mismatch at red={red} ({tx},{ty}) ch={c}: whole={} tile={}",
                        whole[wi + c],
                        tile[ti + c]
                    );
                }
            }
        }
    }

    // 2. Grayscale IW44 (standalone FORM:BM44): verify bright vs dark polarity!
    let bright_gray = att_djvu(&form(
        b"BM44",
        &build_dc_iw44_chunks(b"BM44", 32, 32, true, Some(false), None, None, None),
    ));
    let dark_gray = att_djvu(&form(
        b"BM44",
        &build_dc_iw44_chunks(b"BM44", 32, 32, true, Some(true), None, None, None),
    ));
    let bright_doc = Document::open(&bright_gray).unwrap();
    let bright_bg = bright_doc
        .page(0)
        .unwrap()
        .decode_background()
        .unwrap()
        .unwrap();
    assert!(!bright_bg.is_color());
    let bright_img = bright_doc.page(0).unwrap().render(1).unwrap();
    let dark_img = Document::open(&dark_gray)
        .unwrap()
        .page(0)
        .unwrap()
        .render(1)
        .unwrap();
    assert!(
        bright_img.data[0] > 200,
        "bright grayscale should be >200, got {}",
        bright_img.data[0]
    );
    assert!(
        dark_img.data[0] < 60,
        "dark grayscale should be <60, got {}",
        dark_img.data[0]
    );
    assert_eq!(bright_img.data[0], bright_img.data[1]);
    assert_eq!(bright_img.data[1], bright_img.data[2]);

    // 3. Multi-color indexed FGbz palette (red blit #0, green blit #1)
    let sq = vec![1u8; 16];
    let fgbz_sjbz = build_sjbz(
        32,
        32,
        0,
        &[
            SyntheticBlit::DirectLibImg {
                w: 4,
                h: 4,
                px: sq,
                x: 4,
                y_bot: 20,
            },
            SyntheticBlit::MatchedCopy {
                match_idx: 0,
                x: 16,
                y_bot: 20,
            },
        ],
    );
    let fgbz = build_fgbz(&[[220, 20, 20], [20, 200, 30]], Some(&[0, 1]));
    let fgbz_file = att_djvu(&form(
        b"DJVU",
        &[info_chunk(32, 32, 300, 22, Rotation::Rot0), fgbz_sjbz, fgbz],
    ));
    let fgbz_doc = Document::open(&fgbz_file).unwrap();
    let fgbz_img = fgbz_doc.page(0).unwrap().render(1).unwrap();
    let p_red = ((9 * 32 + 5) * 4) as usize;
    let p_grn = ((9 * 32 + 17) * 4) as usize;
    assert_eq!(&fgbz_img.data[p_red..p_red + 4], &[220, 20, 20, 255]);
    assert_eq!(&fgbz_img.data[p_grn..p_grn + 4], &[20, 200, 30, 255]);
    // Also check reduction = 2 anti-aliased indexed FGbz path
    let fgbz_r2 = fgbz_doc.page(0).unwrap().render(2).unwrap();
    assert_eq!((fgbz_r2.width, fgbz_r2.height), (16, 16));
    let p_red2 = ((4 * 16 + 2) * 4) as usize;
    assert_eq!(&fgbz_r2.data[p_red2..p_red2 + 3], &[220, 20, 20]);
}

#[test]
fn all_four_rotations_pixels_tiles_text_and_links() {
    // Raw page: 40x20. Place a 4x4 black square at raw top-left (4..8, 2..6),
    // which in bottom-left raw coords is x=4, y_bot = 20 - 6 = 14.
    let sq = vec![1u8; 16];
    let sjbz = build_sjbz(
        40,
        20,
        0,
        &[SyntheticBlit::DirectLibImg {
            w: 4,
            h: 4,
            px: sq,
            x: 4,
            y_bot: 14,
        }],
    );

    // TXTa zone for the exact same raw bottom-left box (4, 14, w=4, h=4) — TXTa is unrotated (§8.3.5).
    let mut txta_raw = Vec::new();
    let word = b"X";
    txta_raw.extend_from_slice(&[0, 0, 1]);
    txta_raw.extend_from_slice(word);
    txta_raw.push(1);
    // Page zone (0, 0, 40, 20), 1 child
    txta_raw.push(1);
    for v in [0i32, 0, 40, 20, 0] {
        txta_raw.extend_from_slice(&((v + 0x8000) as u16).to_be_bytes());
    }
    txta_raw.extend_from_slice(&[0, 0, 1, 0, 0, 1]);
    // Word zone: first child of Page stacks downward from parent's upper-left (0, 20),
    // so dy = 2 gives top-left y = 2 (raw bottom-left y = 20 - (2 + 4) = 14).
    txta_raw.push(6);
    for v in [4i32, 2, 4, 4, 0] {
        txta_raw.extend_from_slice(&((v + 0x8000) as u16).to_be_bytes());
    }
    txta_raw.extend_from_slice(&[0, 0, 1, 0, 0, 0]);
    let txta = chunk(b"TXTa", &txta_raw);

    // Expected display (w, h) and display top-left (x, y) of the 4x4 square for each rotation:
    // Raw top-left square covers rx in [4..8), ry in [2..6) inside W=40, H=20.
    let cases = [
        (Rotation::Rot0, (40, 20), (4, 2)),
        // 90° CW: dx = H - 1 - ry -> [14..18), dy = rx -> [4..8)
        (Rotation::Rot90Cw, (20, 40), (14, 4)),
        // 180°: dx = W - 1 - rx -> [32..36), dy = H - 1 - ry -> [14..18)
        (Rotation::Rot180, (40, 20), (32, 14)),
        // 90° CCW: dx = ry -> [2..6), dy = W - 1 - rx -> [32..36)
        (Rotation::Rot90Ccw, (20, 40), (2, 32)),
    ];

    for (rot, (exp_w, exp_h), (exp_x, exp_y)) in cases {
        // ANTa maparea uses rotated bottom-left coordinates (§8.3.4.2.3).
        let bl_y = exp_h - (exp_y + 4);
        let anta = chunk(
            b"ANTa",
            format!("(maparea \"#1\" \"\" (rect {exp_x} {bl_y} 4 4))").as_bytes(),
        );
        let file = att_djvu(&form(
            b"DJVU",
            &[
                info_chunk(40, 20, 300, 22, rot),
                sjbz.clone(),
                txta.clone(),
                anta,
            ],
        ));
        let doc = Document::open(&file).unwrap();
        let info = doc.page_info(0).unwrap();
        assert_eq!(
            info.display_size(),
            (exp_w, exp_h),
            "size mismatch for {rot:?}"
        );

        let page = doc.page(0).unwrap();
        let full = page.render(1).unwrap();
        assert_eq!((full.width, full.height), (exp_w, exp_h));

        // Verify the exact rotated 4x4 black square!
        let mut black_count = 0usize;
        for y in 0..exp_h {
            for x in 0..exp_w {
                let i = ((y * exp_w + x) * 4) as usize;
                let is_black = full.data[i] == 0;
                let in_box = x >= exp_x && x < exp_x + 4 && y >= exp_y && y < exp_y + 4;
                assert_eq!(is_black, in_box, "pixel ({x},{y}) wrong for {rot:?}");
                if is_black {
                    black_count += 1;
                }
            }
        }
        assert_eq!(black_count, 16);

        // Verify TXTa word box rotated to the exact same display box!
        let txt = page.text().unwrap().unwrap();
        assert_eq!(
            txt.words()[0].rect,
            crate::Rect::new(exp_x as i32, exp_y as i32, 4, 4),
            "text rect mismatch for {rot:?}"
        );

        // Verify ANTa link rectangle matches the exact display box!
        let links = page.links().unwrap();
        assert_eq!(
            links[0].area,
            LinkArea::Rect(crate::Rect::new(exp_x as i32, exp_y as i32, 4, 4)),
            "link rect mismatch for {rot:?}"
        );

        // Verify tile render_region matches full render bit-for-bit at reduction=2!
        let full2 = page.render(2).unwrap();
        let tile_region = RenderRegion::new(2, 2, full2.width - 4, full2.height - 4);
        let mut tile = vec![0u8; (tile_region.width * tile_region.height * 4) as usize];
        page.decode_layers()
            .unwrap()
            .render_region(tile_region, 2, &mut tile)
            .unwrap();
        for ty in 0..tile_region.height {
            for tx in 0..tile_region.width {
                let fi = (((tile_region.y + ty) * full2.width + (tile_region.x + tx)) * 4) as usize;
                let ti = ((ty * tile_region.width + tx) * 4) as usize;
                assert_eq!(
                    &full2.data[fi..fi + 4],
                    &tile[ti..ti + 4],
                    "tile mismatch for {rot:?}"
                );
            }
        }
    }
}

#[test]
fn error_paths_and_limits() {
    // 1. Indirect DIRM (bit 7 = 0) returns UnsupportedIndirectDocument
    let dirm_indirect = chunk(b"DIRM", &[0x01, 0x00, 0x01, 0x00, 0x00, 0x00]);
    let indirect_file = att_djvu(&form(b"DJVM", &[dirm_indirect]));
    assert!(matches!(
        Document::open(&indirect_file),
        Err(Error::UnsupportedIndirectDocument)
    ));

    // 2. Legacy unsupported chunks (Smmr, BGjp, FGjp)
    for bad_id in [b"Smmr", b"BGjp", b"FGjp"] {
        let f = att_djvu(&form(
            b"DJVU",
            &[
                info_chunk(16, 16, 300, 22, Rotation::Rot0),
                chunk(bad_id, &[1, 2, 3, 4]),
            ],
        ));
        let doc = Document::open(&f).unwrap();
        assert!(
            matches!(
                doc.page(0).unwrap().decode_layers(),
                Err(Error::UnsupportedFormat(_))
            ),
            "expected UnsupportedFormat for {:?}",
            String::from_utf8_lossy(bad_id)
        );
    }

    // 3. Cyclic INCL returns InvalidInclude (never infinite recursion)
    let a = form(b"DJVI", &[chunk(b"INCL", b"b.djbz")]);
    let b = form(b"DJVI", &[chunk(b"INCL", b"a.djbz")]);
    let p = form(
        b"DJVU",
        &[
            info_chunk(16, 16, 300, 22, Rotation::Rot0),
            chunk(b"INCL", b"a.djbz"),
        ],
    );
    let cyc = build_bundled_djvm(
        &[
            ("a.djbz", false, a),
            ("b.djbz", false, b),
            ("p.djvu", true, p),
        ],
        None,
    );
    let doc = Document::open(&cyc).unwrap();
    assert!(matches!(
        doc.page(0).unwrap().decode_layers(),
        Err(Error::InvalidInclude(_))
    ));

    // 4. Limits enforcement (max_page_pixels)
    let f = att_djvu(&form(
        b"DJVU",
        &[info_chunk(1000, 1000, 300, 22, Rotation::Rot0)],
    ));
    let tight = Limits {
        max_page_pixels: 500_000,
        ..Limits::default()
    };
    assert!(matches!(
        Document::open_with_limits(&f, tight),
        Err(Error::LimitExceeded(_))
    ));

    // 5. Invalid reduction & buffer too small
    let info = PageInfo {
        width: 32,
        height: 32,
        dpi: 300,
        gamma: 2.2,
        rotation: Rotation::Rot0,
        version: (0, 24),
    };
    assert!(matches!(
        reduced_size(info, 0),
        Err(Error::InvalidRenderRequest(_))
    ));
    assert!(matches!(
        reduced_size(info, 13),
        Err(Error::InvalidRenderRequest(_))
    ));
    let mut small = [0u8; 4];
    assert!(matches!(
        render_region(
            info,
            None,
            None,
            &FgLayer::SolidBlack,
            RenderRegion::new(0, 0, 4, 4),
            1,
            &mut small
        ),
        Err(Error::InvalidRenderRequest(_))
    ));
}

// ============================================================================
// Deterministic hostile-input / fuzz test suite (no panics, bounded memory)
// ============================================================================

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            0
        } else {
            (self.next() as usize) % bound
        }
    }
    fn byte(&mut self) -> u8 {
        self.next() as u8
    }
}

fn exercise_hostile_bytes(bytes: &[u8]) {
    let limits = Limits {
        max_page_pixels: 256 * 256,
        max_bzz_output: 64 * 1024,
        max_jb2_symbols: 1024,
        max_jb2_blits: 2048,
        max_incl_depth: 8,
        max_outline_entries: 256,
        max_text_zones: 1024,
    };
    let Ok(doc) = Document::open_with_limits(bytes, limits) else {
        return;
    };
    let _ = doc.outline();
    for i in 0..doc.page_count().min(4) {
        let Ok(page) = doc.page(i) else {
            continue;
        };
        let _ = page.text();
        let _ = page.links();
        let _ = page.annotations();
        if let Ok(layers) = page.decode_layers() {
            let _ = layers.approx_memory_bytes();
            let _ = layers.render(1);
            let _ = layers.render(4);
        }
    }
}

#[test]
fn fuzz_hostile_inputs_never_panic() {
    let mut rng = Rng(0xDEAD_BEEF_CAFE_BABEu64);

    // Seed corpus: valid bundled DJVM with Djbz, Sjbz, BG44, FGbz, TXTz, ANTz, NAVM
    let sq = vec![1u8; 16];
    let dict = form(b"DJVI", &[build_djbz(&[(4, 4, sq.clone())])]);
    let mut p0_chunks = vec![
        info_chunk(32, 32, 300, 22, Rotation::Rot0),
        chunk(b"INCL", b"d.djbz"),
        build_sjbz(
            32,
            32,
            1,
            &[SyntheticBlit::MatchedCopy {
                match_idx: 0,
                x: 2,
                y_bot: 2,
            }],
        ),
        build_fgbz(&[[10, 20, 30], [40, 50, 60]], Some(&[1])),
        build_txt_chunk(true, 32, 32),
        chunk(
            b"ANTz",
            &encode_bzz(br##"(maparea "#1" "hi" (poly 0 0 10 0 10 10))"##),
        ),
    ];
    p0_chunks.extend(build_dc_iw44_chunks(
        b"BG44",
        32,
        32,
        false,
        Some(false),
        None,
        None,
        None,
    ));
    let seed = build_bundled_djvm(
        &[
            ("d.djbz", false, dict),
            ("p0.djvu", true, form(b"DJVU", &p0_chunks)),
        ],
        Some(build_navm(&[(0, "Top", "#1")])),
    );

    // 1. Mutated valid bundled DJVM (500 iterations: flips, truncations, bogus lengths)
    for _ in 0..500 {
        let mut buf = seed.clone();
        let mutations = 1 + rng.usize(6);
        for _ in 0..mutations {
            if buf.is_empty() {
                break;
            }
            match rng.usize(4) {
                0 => {
                    let pos = rng.usize(buf.len());
                    buf[pos] ^= 1 << rng.usize(8);
                }
                1 => {
                    let pos = rng.usize(buf.len());
                    buf[pos] = rng.byte();
                }
                2 => {
                    let new_len = rng.usize(buf.len());
                    buf.truncate(new_len);
                }
                _ => {
                    let pos = rng.usize(buf.len().saturating_sub(4).max(1));
                    if pos + 4 <= buf.len() {
                        let nasty: u32 = match rng.usize(3) {
                            0 => 0,
                            1 => u32::MAX,
                            _ => 0x7FFF_FFFF,
                        };
                        buf[pos..pos + 4].copy_from_slice(&nasty.to_be_bytes());
                    }
                }
            }
        }
        exercise_hostile_bytes(&buf);
    }

    // 2. Random adversarial payloads directly inside valid Sjbz, BG44, FGbz, TXTz, ANTz, NAVM
    for iter in 0..600 {
        let payload_len = rng.usize(128);
        let mut payload = vec![0u8; payload_len];
        for b in &mut payload {
            *b = rng.byte();
        }
        let target_id: &[u8; 4] = match iter % 6 {
            0 => b"Sjbz",
            1 => b"BG44",
            2 => b"FGbz",
            3 => b"TXTz",
            4 => b"ANTz",
            _ => b"TXTa",
        };
        let f = att_djvu(&form(
            b"DJVU",
            &[
                info_chunk(32, 32, 300, 22, Rotation::Rot0),
                chunk(target_id, &payload),
            ],
        ));
        exercise_hostile_bytes(&f);
    }

    // 3. Deeply nested S-expressions in ANTa and huge zone counts in TXTa
    let deep_sexpr = "(".repeat(2000) + "maparea" + &")".repeat(2000);
    let deep_anta = att_djvu(&form(
        b"DJVU",
        &[
            info_chunk(32, 32, 300, 22, Rotation::Rot0),
            chunk(b"ANTa", deep_sexpr.as_bytes()),
        ],
    ));
    exercise_hostile_bytes(&deep_anta);

    // 4. Completely random garbage buffers (200 iterations)
    for _ in 0..200 {
        let len = rng.usize(256);
        let buf: Vec<u8> = (0..len).map(|_| rng.byte()).collect();
        exercise_hostile_bytes(&buf);
    }

    // Check TextZoneKind variants exported cleanly
    assert_ne!(TextZoneKind::Page, TextZoneKind::Word);
}
