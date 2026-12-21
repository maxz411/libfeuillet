//! Synthetic DjVu files for tests, built from the public DjVu v3 Reference with minimal
//! clean-room ZP, BZZ, JB2 and IW44 encoders. Compiled for this crate's tests and, with the
//! `fixtures` feature, for other crates' tests; never part of a release build.

#![allow(missing_docs, clippy::too_many_arguments)]

use crate::Rotation;
pub use crate::bzz::encode_bzz;
use crate::zp::ExactZpEncoder;

pub fn chunk(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len() + 1);
    out.extend_from_slice(id);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    if payload.len() % 2 == 1 {
        out.push(0);
    }
    out
}

pub fn form(form_id: &[u8; 4], chunks: &[Vec<u8>]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(form_id);
    for c in chunks {
        body.extend_from_slice(c);
    }
    chunk(b"FORM", &body)
}

pub fn att_djvu(form_bytes: &[u8]) -> Vec<u8> {
    let mut out = b"AT&T".to_vec();
    out.extend_from_slice(form_bytes);
    out
}

pub fn info_chunk(width: u16, height: u16, dpi: u16, gamma: u8, rot: Rotation) -> Vec<u8> {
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
pub fn build_djbz(glyphs: &[(usize, usize, Vec<u8>)]) -> Vec<u8> {
    build_child_djbz(0, glyphs)
}

/// Builds a `Djbz` that inherits the first `inherited` glyphs of the dictionary of the
/// component it includes, then adds `glyphs`.
pub fn build_child_djbz(inherited: usize, glyphs: &[(usize, usize, Vec<u8>)]) -> Vec<u8> {
    let mut zp = ExactZpEncoder::new();
    let mut num = TestJb2NumEncoder::new();
    let mut direct_ctx = [0u8; 1024];

    if inherited > 0 {
        // Record 9: REQUIRED_DICT_SIZE
        num.encode_exact(&mut zp, 0, 0, 11, 9);
        num.encode_exact(&mut zp, 14, 0, 262_142, inherited as i32);
    }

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

pub enum SyntheticBlit {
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
pub fn build_sjbz(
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
        // Wrapping, so a run of positions may walk past `i32` in small steps.
        let left = x.wrapping_add(1);
        let bottom = y_bot.wrapping_add(1);
        let top = bottom.wrapping_add(h - 1);
        zp.encode(1, offset_type_ctx);
        let dx = left.wrapping_sub(*first_left);
        let dy = top.wrapping_sub(*first_bottom);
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
pub fn build_dc_iw44_chunks(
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
pub fn build_txt_chunk(compressed: bool, page_w: i32, page_h: i32) -> Vec<u8> {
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

pub fn build_fgbz(colors_rgb: &[[u8; 3]], blit_indices: Option<&[u16]>) -> Vec<u8> {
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
pub fn build_bundled_djvm(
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

pub fn build_navm(entries: &[(u8, &str, &str)]) -> Vec<u8> {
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
