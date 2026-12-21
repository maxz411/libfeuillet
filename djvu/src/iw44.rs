//! IW44 wavelet continuous-tone image decoder (`BG44`, `FG44`, `TH44`, `PM44`, `BM44`).
//!
//! Implemented from the LizardTech DjVu v3 Reference (Appendix 1) and
//! Bottou et al. (1998), "High Quality Document Image Compression with DjVu".

use crate::error::{Error, Result};
use crate::zp::ZpDecoder;

/// Initial quantization step sizes per coefficient group (Table 4).
const INIT_STEP_SIZES: [u32; 16] = [
    0x04000, 0x08000, 0x08000, 0x10000, 0x10000, 0x10000, 0x20000, 0x20000, 0x20000, 0x40000,
    0x40000, 0x40000, 0x80000, 0x40000, 0x40000, 0x80000,
];

/// Bucket range `(start_bucket, bucket_count)` for each of the 10 bands (Table 2).
const BAND_BUCKETS: [(usize, usize); 10] = [
    (0, 1),   // Band 0: coeffs 0..16
    (1, 1),   // Band 1: coeffs 16..32
    (2, 1),   // Band 2: coeffs 32..48
    (3, 1),   // Band 3: coeffs 48..64
    (4, 4),   // Band 4: coeffs 64..128
    (8, 4),   // Band 5: coeffs 128..192
    (12, 4),  // Band 6: coeffs 192..256
    (16, 16), // Band 7: coeffs 256..512
    (32, 16), // Band 8: coeffs 512..768
    (48, 16), // Band 9: coeffs 768..1024
];

/// Step size table index for each of the 16 coefficients in Band 0 (Table 3).
const BAND0_STEP_IDX: [usize; 16] = [0, 1, 2, 3, 4, 4, 4, 4, 5, 5, 5, 5, 6, 6, 6, 6];

/// Precomputed mapping from linear index `0..1024` to `(row, col)` within a 32x32 block (§10.6.3).
/// Linear index bits `b9 b8 b7 b6 b5 b4 b3 b2 b1 b0` map to:
///   row = `b1 b3 b5 b7 b9` (b1 is MSB)
///   col = `b0 b2 b4 b6 b8` (b0 is MSB)
const ZIGZAG_POS: [(u8, u8); 1024] = {
    let mut table = [(0u8, 0u8); 1024];
    let mut i = 0usize;
    while i < 1024 {
        let row = (((i >> 1) & 1) << 4)
            | (((i >> 3) & 1) << 3)
            | (((i >> 5) & 1) << 2)
            | (((i >> 7) & 1) << 1)
            | ((i >> 9) & 1);
        let col = ((i & 1) << 4)
            | (((i >> 2) & 1) << 3)
            | (((i >> 4) & 1) << 2)
            | (((i >> 6) & 1) << 1)
            | ((i >> 8) & 1);
        table[i] = (row as u8, col as u8);
        i += 1;
    }
    table
};

/// Sparse per-block storage for one color plane's wavelet coefficients.
/// Each 32x32 block holds 64 bucket indices (`0` = all-zero sentinel, `>= 1` = index in `buckets`).
#[derive(Debug, Clone)]
struct PlaneCoeffs {
    /// Block grid width (`ceil(width / 32)`).
    bw: usize,
    /// Block grid height (`ceil(height / 32)`).
    bh: usize,
    /// `[u32; 64]` bucket indices for each of `bw * bh` blocks (bottom-to-top, left-to-right).
    blocks: Vec<[u32; 64]>,
    /// 1-indexed bucket storage; `buckets[0]` is always `[0; 16]`.
    buckets: Vec<[i16; 16]>,
}

impl PlaneCoeffs {
    fn new(width: usize, height: usize) -> Self {
        let bw = width.div_ceil(32);
        let bh = height.div_ceil(32);
        Self {
            bw,
            bh,
            blocks: vec![[0u32; 64]; bw * bh],
            buckets: vec![[0i16; 16]],
        }
    }

    #[inline]
    fn get_coeff(&self, block_idx: usize, coeff_idx: usize) -> i16 {
        let bidx = self.blocks[block_idx][coeff_idx >> 4] as usize;
        if bidx == 0 {
            0
        } else {
            self.buckets[bidx][coeff_idx & 15]
        }
    }

    #[inline]
    fn bucket_mut(&mut self, block_idx: usize, bucket: usize) -> &mut [i16; 16] {
        let mut bidx = self.blocks[block_idx][bucket] as usize;
        if bidx == 0 {
            bidx = self.buckets.len();
            self.buckets.push([0i16; 16]);
            self.blocks[block_idx][bucket] = bidx as u32;
        }
        &mut self.buckets[bidx]
    }

    fn approx_memory_bytes(&self) -> usize {
        self.blocks.len() * std::mem::size_of::<[u32; 64]>()
            + self.buckets.len() * std::mem::size_of::<[i16; 16]>()
    }
}

/// Arithmetic coding state for one color component (persists across progressive chunks).
struct PlaneDecoderState {
    band: usize,
    steps: [u32; 16],
    /// 1 context for decode-buckets (Pass 1).
    ctx_root: u8,
    /// 80 contexts for decode-coefficients (Pass 2): `[band][active_bit * 4 + n0]`.
    ctx_bucket: [[u8; 8]; 10],
    /// 16 contexts for activate-coefficient (Pass 3): `[active_bit * 8 + ip]`.
    ctx_start: [u8; 16],
    /// 1 context for increase-coefficient-abs (Pass 4).
    ctx_mant: u8,
}

impl PlaneDecoderState {
    fn new() -> Self {
        Self {
            band: 0,
            steps: INIT_STEP_SIZES,
            ctx_root: 0,
            ctx_bucket: [[0u8; 8]; 10],
            ctx_start: [0u8; 16],
            ctx_mant: 0,
        }
    }

    fn decode_band(
        &mut self,
        zp: &mut ZpDecoder<'_>,
        plane: &mut PlaneCoeffs,
        budget: &mut LayerBudget,
    ) -> Result<()> {
        let band = self.band;
        let (first_bucket, num_buckets) = BAND_BUCKETS[band];

        // Fast skip if all step sizes in this band are inactive (0 or >= 0x8000).
        let any_step_active = if band == 0 {
            self.steps[0..7].iter().any(|&s| s > 0 && s < 0x8000)
        } else {
            let s = self.steps[band + 6];
            s > 0 && s < 0x8000
        };

        if any_step_active {
            let num_blocks = plane.blocks.len();
            let mut b_active = [false; 16];
            let mut b_potential = [false; 16];
            let mut b_decode = [false; 16];
            let mut c_active = [[false; 16]; 16];
            let mut c_potential = [[false; 16]; 16];

            let mut charged = plane.buckets.len();
            for block_idx in 0..num_blocks {
                // Past the end of its data a ZP stream only repeats padding: a short chunk
                // claiming many slices must not decode the whole plane over and over.
                if zp.is_exhausted() {
                    return Ok(());
                }
                // Coefficients are stored as they turn up: pay for them a block at a time.
                budget.charge_buckets(plane.buckets.len() - charged)?;
                charged = plane.buckets.len();
                // Preliminary flag computation (§10.5.1).
                let mut bb_active = false;
                let mut bb_potential = false;

                for bi in 0..num_buckets {
                    let bucket = first_bucket + bi;
                    let bidx = plane.blocks[block_idx][bucket] as usize;
                    let mut act = false;
                    let mut pot = false;

                    if band == 0 {
                        let coeffs = &plane.buckets[bidx];
                        for ci in 0..16 {
                            let step = self.steps[BAND0_STEP_IDX[ci]];
                            if step > 0 && step < 0x8000 {
                                if coeffs[ci] != 0 {
                                    c_active[bi][ci] = true;
                                    c_potential[bi][ci] = false;
                                    act = true;
                                } else {
                                    c_active[bi][ci] = false;
                                    c_potential[bi][ci] = true;
                                    pot = true;
                                }
                            } else {
                                c_active[bi][ci] = false;
                                c_potential[bi][ci] = false;
                            }
                        }
                    } else if bidx == 0 {
                        // All 16 coeffs are 0 and step is known to be in (0, 0x8000).
                        c_active[bi] = [false; 16];
                        c_potential[bi] = [true; 16];
                        pot = true;
                    } else {
                        let coeffs = &plane.buckets[bidx];
                        for ci in 0..16 {
                            if coeffs[ci] != 0 {
                                c_active[bi][ci] = true;
                                c_potential[bi][ci] = false;
                                act = true;
                            } else {
                                c_active[bi][ci] = false;
                                c_potential[bi][ci] = true;
                                pot = true;
                            }
                        }
                    }

                    b_active[bi] = act;
                    b_potential[bi] = pot;
                    b_decode[bi] = false;
                    bb_active |= act;
                    bb_potential |= pot;
                }

                // Pass 1: Block-band-decoding pass (§10.5.2).
                let run_bucket_passes = if num_buckets < 16 || bb_active {
                    true
                } else if bb_potential {
                    zp.decode(&mut self.ctx_root) != 0
                } else {
                    false
                };

                // Pass 2: Bucket-decoding pass (§10.5.3).
                if run_bucket_passes {
                    for bi in 0..num_buckets {
                        if !b_potential[bi] {
                            continue;
                        }
                        let bucket = first_bucket + bi;
                        let n0 = if band == 0 {
                            0usize
                        } else {
                            let t = bucket * 4;
                            let mut nonzeros = 0usize;
                            for off in 0..4 {
                                if plane.get_coeff(block_idx, t + off) != 0 {
                                    nonzeros += 1;
                                }
                            }
                            nonzeros.min(3)
                        };
                        let act_bit = usize::from(bb_active);
                        let ctx_idx = act_bit * 4 + n0;
                        b_decode[bi] = zp.decode(&mut self.ctx_bucket[band][ctx_idx]) != 0;
                    }

                    // Pass 3: Newly-active-coefficient-decoding pass (§10.5.4).
                    for bi in 0..num_buckets {
                        if !b_decode[bi] {
                            continue;
                        }
                        let bucket = first_bucket + bi;
                        let mut np: usize = c_potential[bi].iter().filter(|&&p| p).count();
                        let act_bit = usize::from(b_active[bi]);
                        for ci in 0..16 {
                            if !c_potential[bi][ci] {
                                continue;
                            }
                            let ip = np.min(7);
                            let activate = zp.decode(&mut self.ctx_start[act_bit * 8 + ip]) != 0;
                            if activate {
                                let neg = zp.decode_passthrough() != 0;
                                let step = if band == 0 {
                                    self.steps[BAND0_STEP_IDX[ci]]
                                } else {
                                    self.steps[band + 6]
                                };
                                let mag = (step + (step >> 1)) as i16;
                                let val = if neg { -mag } else { mag };
                                plane.bucket_mut(block_idx, bucket)[ci] = val;
                                np = 0;
                            } else {
                                np = np.saturating_sub(1);
                            }
                        }
                    }
                }

                // Pass 4: Previously-active-coefficient-decoding pass (§10.5.5).
                if bb_active {
                    for bi in 0..num_buckets {
                        if !b_active[bi] {
                            continue;
                        }
                        let bucket = first_bucket + bi;
                        let bidx = plane.blocks[block_idx][bucket] as usize;
                        for ci in 0..16 {
                            if !c_active[bi][ci] {
                                continue;
                            }
                            let step = if band == 0 {
                                self.steps[BAND0_STEP_IDX[ci]]
                            } else {
                                self.steps[band + 6]
                            };
                            let cur = plane.buckets[bidx][ci];
                            let abs_cur = (cur as i32).unsigned_abs();
                            let inc = if abs_cur <= 3 * step {
                                zp.decode(&mut self.ctx_mant) != 0
                            } else {
                                zp.decode_passthrough() != 0
                            };
                            let new_abs = if step == 1 {
                                if inc {
                                    abs_cur
                                } else {
                                    abs_cur.saturating_sub(1)
                                }
                            } else {
                                let half = step >> 1;
                                if inc {
                                    abs_cur + half
                                } else {
                                    abs_cur.saturating_sub(half)
                                }
                            };
                            plane.buckets[bidx][ci] = if cur < 0 {
                                -(new_abs as i16)
                            } else {
                                new_abs as i16
                            };
                        }
                    }
                }
            }
            budget.charge_buckets(plane.buckets.len() - charged)?;
        }

        // Reduce step sizes and advance band (§10.4.1.1, §10.4.2.2).
        if band == 0 {
            for s in &mut self.steps[0..7] {
                *s >>= 1;
            }
        } else {
            self.steps[band + 6] >>= 1;
        }
        self.band = if band == 9 { 0 } else { band + 1 };
        Ok(())
    }
}

/// The memory a page's wavelet images may take together, charged as their tables are
/// allocated, so a sparse image costs what it holds and a dense one stops at the limit.
///
/// It counts the buckets in use, not what the vectors have reserved, and charges a block
/// after decoding it: the memory held may pass the limit by the vectors' spare capacity
/// (at most as much again, as a vector at most doubles when it grows) plus one block's
/// buckets (64 of 32 bytes per plane).
#[derive(Debug)]
pub(crate) struct LayerBudget {
    left: u64,
}

impl LayerBudget {
    pub(crate) fn new(bytes: u64) -> Self {
        Self { left: bytes }
    }

    fn charge(&mut self, bytes: u64) -> Result<()> {
        self.left = self
            .left
            .checked_sub(bytes)
            .ok_or(Error::LimitExceeded("page image layer bytes"))?;
        Ok(())
    }

    fn charge_buckets(&mut self, buckets: usize) -> Result<()> {
        self.charge(buckets as u64 * std::mem::size_of::<[i16; 16]>() as u64)
    }
}

/// Decoded IW44 continuous-tone wavelet image (coefficients only, cacheable in caller LRU).
///
/// Supports reconstructing any sub-rectangle at reduced power-of-two resolution
/// (`shift` in `0..=4`, i.e., `1/1`, `1/2`, `1/4`, `1/8`, `1/16`) without performing
/// a full-resolution inverse wavelet transform.
#[derive(Debug, Clone)]
pub struct Iw44Image {
    width: u32,
    height: u32,
    is_color: bool,
    y: PlaneCoeffs,
    cb: Option<PlaneCoeffs>,
    cr: Option<PlaneCoeffs>,
}

impl Iw44Image {
    /// Width of the encoded IW44 layer in its own pixels (may be subsampled relative to page `INFO`).
    #[inline]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Height of the encoded IW44 layer in its own pixels.
    #[inline]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Returns `true` for 3-channel YCbCr color images, `false` for 1-channel grayscale images.
    #[inline]
    pub fn is_color(&self) -> bool {
        self.is_color
    }

    /// Approximate heap memory usage in bytes (useful for LRU cache accounting).
    pub fn approx_memory_bytes(&self) -> usize {
        self.y.approx_memory_bytes()
            + self.cb.as_ref().map_or(0, PlaneCoeffs::approx_memory_bytes)
            + self.cr.as_ref().map_or(0, PlaneCoeffs::approx_memory_bytes)
    }

    /// Reconstructs a top-down RGB buffer for a sub-rectangle of this IW44 image at
    /// wavelet subsample factor `1 << shift` (`shift` in `0..=4`, i.e., `1, 2, 4, 8, 16`).
    ///
    /// Coordinates `(rx0, ry0, rw, rh)` are in the **subsampled** top-down coordinate space
    /// whose full dimensions are `(ceil(width / sub), ceil(height / sub))`.
    /// Returns tightly packed `rw * rh * 3` RGB bytes.
    pub fn reconstruct_region_rgb(
        &self,
        shift: u32,
        rx0: usize,
        ry0: usize,
        rw: usize,
        rh: usize,
    ) -> Vec<u8> {
        let shift = shift.min(4);
        let sub = 1usize << shift;
        let full_w = (self.width as usize).div_ceil(sub);
        let full_h = (self.height as usize).div_ceil(sub);
        if rw == 0 || rh == 0 || rx0 >= full_w || ry0 >= full_h {
            return vec![255u8; rw * rh * 3];
        }
        let cw = rw.min(full_w - rx0);
        let ch = rh.min(full_h - ry0);

        // Convert top-down [ry0..ry0+ch) to bottom-up [by0..by1) in the subsampled grid.
        let by1 = full_h - ry0;
        let by0 = by1 - ch;
        let bx0 = rx0;
        let bx1 = rx0 + cw;

        let y_buf = reconstruct_plane_region(&self.y, full_w, full_h, shift, bx0, by0, bx1, by1);

        let mut rgb = vec![255u8; rw * rh * 3];

        if let (Some(cb_plane), Some(cr_plane)) = (&self.cb, &self.cr) {
            let cb_buf =
                reconstruct_plane_region(cb_plane, full_w, full_h, shift, bx0, by0, bx1, by1);
            let cr_buf =
                reconstruct_plane_region(cr_plane, full_w, full_h, shift, bx0, by0, bx1, by1);

            for dy in 0..ch {
                // Bottom-up row index within the reconstructed region:
                let src_row = (ch - 1 - dy) * cw;
                let dst_row = dy * rw * 3;
                for dx in 0..cw {
                    let si = src_row + dx;
                    let y = ((y_buf[si] as i32 + 32) >> 6).clamp(-128, 127) + 128;
                    let cb = ((cb_buf[si] as i32 + 32) >> 6).clamp(-128, 127);
                    let cr = ((cr_buf[si] as i32 + 32) >> 6).clamp(-128, 127);

                    // Spec §10.6.7:
                    // R = Y + (3/2) Cr
                    // G = Y - (1/4) Cb - (3/4) Cr
                    // B = Y + (7/4) Cb
                    let r = (y + ((cr * 3) >> 1)).clamp(0, 255) as u8;
                    let g = (y - ((cb + 3 * cr) >> 2)).clamp(0, 255) as u8;
                    let b = (y + ((cb * 7) >> 2)).clamp(0, 255) as u8;

                    let di = dst_row + dx * 3;
                    rgb[di] = r;
                    rgb[di + 1] = g;
                    rgb[di + 2] = b;
                }
            }
        } else {
            // Grayscale (§10.1 & §10.6.6): IW44 stores luminance Y centered at 0 (-128=black,
            // +127=white), identical to the color Y channel; spec §10.6.6 maps `127 - V` into
            // DjVu's inverted graymap (0=white, 255=black), so in standard RGB (0=black, 255=white)
            // the channel value is `255 - (127 - V) = V + 128`.
            for dy in 0..ch {
                let src_row = (ch - 1 - dy) * cw;
                let dst_row = dy * rw * 3;
                for dx in 0..cw {
                    let v = ((y_buf[src_row + dx] as i32 + 32) >> 6).clamp(-128, 127);
                    let gray = (v + 128).clamp(0, 255) as u8;
                    let di = dst_row + dx * 3;
                    rgb[di] = gray;
                    rgb[di + 1] = gray;
                    rgb[di + 2] = gray;
                }
            }
        }

        rgb
    }

    /// Reconstructs the entire IW44 image at subsample `1 << shift` (`0..=4`) to top-down RGB.
    pub fn reconstruct_rgb(&self, shift: u32) -> (u32, u32, Vec<u8>) {
        let shift = shift.min(4);
        let sub = 1usize << shift;
        let w = (self.width as usize).div_ceil(sub);
        let h = (self.height as usize).div_ceil(sub);
        let rgb = self.reconstruct_region_rgb(shift, 0, 0, w, h);
        (w as u32, h as u32, rgb)
    }
}

/// Decodes one or more progressive IW44 chunks (`BG44`, `FG44`, `TH44`, `PM44`, `BM44`)
/// belonging to a single layer into an `Iw44Image`.
pub(crate) fn decode_iw44_chunks(
    chunks: &[&[u8]],
    max_pixels: u64,
    budget: &mut LayerBudget,
) -> Result<Iw44Image> {
    if chunks.is_empty() {
        return Err(Error::InvalidIw44("no IW44 chunks provided".into()));
    }
    let first = chunks[0];
    if first.len() < 9 {
        return Err(Error::InvalidIw44(
            "initial IW44 chunk header shorter than 9 bytes".into(),
        ));
    }
    let serial0 = first[0];
    if serial0 != 0 {
        return Err(Error::InvalidIw44(format!(
            "expected initial IW44 serial 0, got {serial0}"
        )));
    }
    let slices0 = first[1] as usize;
    let major_color = first[2];
    let major = major_color & 0x7F;
    let is_grayscale = (major_color & 0x80) != 0;
    let minor = first[3];
    if major != 1 || minor > 2 {
        return Err(Error::InvalidIw44(format!(
            "unsupported IW44 version {major}.{minor}"
        )));
    }
    let width = u16::from_be_bytes([first[4], first[5]]) as u32;
    let height = u16::from_be_bytes([first[6], first[7]]) as u32;
    if width == 0 || height == 0 {
        return Err(Error::InvalidIw44(format!(
            "invalid IW44 dimensions {width}x{height}"
        )));
    }
    if (width as u64).saturating_mul(height as u64) > max_pixels {
        return Err(Error::LimitExceeded("IW44 image pixel count"));
    }
    let mut chroma_delay = (first[8] & 0x7F) as usize;

    // The block tables, one row of 64 bucket indices per 32x32 block and plane.
    let planes = if is_grayscale { 1 } else { 3 };
    let blocks = u64::from(width.div_ceil(32)) * u64::from(height.div_ceil(32));
    budget.charge(planes * blocks * std::mem::size_of::<[u32; 64]>() as u64)?;

    let mut y_plane = PlaneCoeffs::new(width as usize, height as usize);
    let mut cb_plane = if is_grayscale {
        None
    } else {
        Some(PlaneCoeffs::new(width as usize, height as usize))
    };
    let mut cr_plane = if is_grayscale {
        None
    } else {
        Some(PlaneCoeffs::new(width as usize, height as usize))
    };

    let mut y_state = PlaneDecoderState::new();
    let mut cb_state = PlaneDecoderState::new();
    let mut cr_state = PlaneDecoderState::new();

    for (chunk_idx, &chunk) in chunks.iter().enumerate() {
        let (slices, payload) = if chunk_idx == 0 {
            (slices0, &chunk[9..])
        } else {
            if chunk.len() < 2 {
                return Err(Error::InvalidIw44(
                    "continuation IW44 chunk shorter than 2 bytes".into(),
                ));
            }
            let serial = chunk[0] as usize;
            if serial != chunk_idx {
                return Err(Error::InvalidIw44(format!(
                    "expected IW44 serial {chunk_idx}, got {serial}"
                )));
            }
            (chunk[1] as usize, &chunk[2..])
        };

        let mut zp = ZpDecoder::new(payload);
        for _ in 0..slices {
            if zp.is_exhausted() {
                break;
            }
            y_state.decode_band(&mut zp, &mut y_plane, budget)?;
            if !is_grayscale {
                if chroma_delay == 0 {
                    if let Some(cb) = cb_plane.as_mut() {
                        cb_state.decode_band(&mut zp, cb, budget)?;
                    }
                    if let Some(cr) = cr_plane.as_mut() {
                        cr_state.decode_band(&mut zp, cr, budget)?;
                    }
                } else {
                    chroma_delay -= 1;
                }
            }
        }
    }

    Ok(Iw44Image {
        width,
        height,
        is_color: !is_grayscale,
        y: y_plane,
        cb: cb_plane,
        cr: cr_plane,
    })
}

/// Reconstructs bottom-up sub-rectangle `[bx0..bx1, by0..by1)` of one plane at
/// wavelet subsample factor `1 << shift` (`shift` in `0..=4`).
///
/// Uses a padded window around `[bx0..bx1, by0..by1)` so boundary lifting taps match
/// a full-image transform, while avoiding reconstructing the entire plane when rendering tiles.
#[allow(clippy::too_many_arguments)]
fn reconstruct_plane_region(
    plane: &PlaneCoeffs,
    full_w: usize,
    full_h: usize,
    shift: u32,
    bx0: usize,
    by0: usize,
    bx1: usize,
    by1: usize,
) -> Vec<i16> {
    let blk_step = 32usize >> shift; // block size in subsampled pixels: 32, 16, 8, 4, or 2
    let max_scale = 16usize >> shift; // initial scale s in subsampled grid: 16, 8, 4, 2, or 1

    // Wavelet lifting/prediction support margin in subsampled pixels across scales
    // `max_scale, max_scale/2, ..., 1`. Each scale has 3*s reach per pass (2 passes = 6*s).
    // Align window origin to `blk_step` (a multiple of `2 * max_scale`) so parity of every
    // scale `s` is preserved identically to the full-image transform!
    let margin = (max_scale * 8).max(blk_step);
    let wx0 = bx0.saturating_sub(margin) & !(blk_step - 1);
    let wy0 = by0.saturating_sub(margin) & !(blk_step - 1);
    let wx1 = (bx1 + margin).min(full_w);
    let wy1 = (by1 + margin).min(full_h);

    let ww = wx1 - wx0;
    let wh = wy1 - wy0;
    let mut grid = vec![0i16; ww * wh];

    // Number of coefficients per block that land on multiples of `sub`:
    //   shift=0 -> 1024 (64 buckets)
    //   shift=1 -> 256  (16 buckets)
    //   shift=2 -> 64   (4 buckets)
    //   shift=3 -> 16   (1 bucket)
    //   shift=4 -> 4    (coeffs 0..4 of bucket 0)
    let active_coeffs = 1024usize >> (2 * shift);
    let active_buckets = active_coeffs.div_ceil(16);

    let start_bx = wx0 / blk_step;
    let end_bx = wx1.div_ceil(blk_step).min(plane.bw);
    let start_by = wy0 / blk_step;
    let end_by = wy1.div_ceil(blk_step).min(plane.bh);

    for by in start_by..end_by {
        let base_y = by * blk_step - wy0;
        for bx in start_bx..end_bx {
            let base_x = bx * blk_step - wx0;
            let block_idx = by * plane.bw + bx;
            let b_indices = &plane.blocks[block_idx];
            for (bucket, &bidx_u32) in b_indices.iter().enumerate().take(active_buckets) {
                let bidx = bidx_u32 as usize;
                if bidx == 0 {
                    continue;
                }
                let coeffs = &plane.buckets[bidx];
                let c_limit = (active_coeffs - bucket * 16).min(16);
                for (ci, &v) in coeffs.iter().enumerate().take(c_limit) {
                    if v == 0 {
                        continue;
                    }
                    let lin = bucket * 16 + ci;
                    let (r32, c32) = ZIGZAG_POS[lin];
                    let lr = (r32 as usize) >> shift;
                    let lc = (c32 as usize) >> shift;
                    let gy = base_y + lr;
                    let gx = base_x + lc;
                    if gy < wh && gx < ww {
                        grid[gy * ww + gx] = v;
                    }
                }
            }
        }
    }

    // Inverse Dubuc-Deslauriers-Lemire (4,4) lifting wavelet transform (§10.6.4).
    // Scales s = max_scale, max_scale/2, ..., 1: vertical (columns) then horizontal (rows).
    let mut s = max_scale;
    while s >= 1 {
        backward_vertical(&mut grid, ww, wh, s);
        backward_horizontal(&mut grid, ww, wh, s);
        s >>= 1;
    }

    // Crop [bx0..bx1, by0..by1) out of the padded window [wx0..wx1, wy0..wy1).
    let cw = bx1 - bx0;
    let ch = by1 - by0;
    if wx0 == bx0 && wy0 == by0 && ww == cw && wh == ch {
        return grid;
    }
    let mut out = vec![0i16; cw * ch];
    let ox = bx0 - wx0;
    let oy = by0 - wy0;
    for y in 0..ch {
        let src = (oy + y) * ww + ox;
        out[y * cw..(y + 1) * cw].copy_from_slice(&grid[src..src + cw]);
    }
    out
}

/// Vertical inverse lifting + prediction pass for scale `s` over columns `0, s, 2s, ...`.
fn backward_vertical(grid: &mut [i16], w: usize, h: usize, s: usize) {
    let kmax = (h - 1) / s;
    if kmax == 0 {
        return;
    }
    let step = s * w;
    let step3 = step * 3;

    // Lifting pass: update even rows (k = 0, 2, 4, ...) using odd neighbors (k±1, k±3).
    // Specialization for s == 1 gives contiguous slices that LLVM auto-vectorizes.
    let mut k = 0usize;
    while k <= kmax {
        let row_off = k * step;
        if k >= 3 && k + 3 <= kmax {
            if s == 1 {
                // Borrow disjoint row slices via split_at_mut? Simple index loop over `0..w`
                // with length assertions eliminates all bounds checks inside the inner loop.
                let m3 = row_off - step3;
                let m1 = row_off - step;
                let p1 = row_off + step;
                let p3 = row_off + step3;
                assert!(p3 + w <= grid.len());
                for x in 0..w {
                    let a = grid[m1 + x] as i32 + grid[p1 + x] as i32;
                    let b = grid[m3 + x] as i32 + grid[p3 + x] as i32;
                    grid[row_off + x] = (grid[row_off + x] as i32 - ((9 * a - b + 16) >> 5)) as i16;
                }
            } else {
                let mut x = 0usize;
                while x < w {
                    let idx = row_off + x;
                    let a = grid[idx - step] as i32 + grid[idx + step] as i32;
                    let b = grid[idx - step3] as i32 + grid[idx + step3] as i32;
                    grid[idx] = (grid[idx] as i32 - ((9 * a - b + 16) >> 5)) as i16;
                    x += s;
                }
            }
        } else {
            let has_m3 = k >= 3;
            let has_m1 = k >= 1;
            let has_p1 = k < kmax;
            let has_p3 = k + 3 <= kmax;
            let mut x = 0usize;
            while x < w {
                let idx = row_off + x;
                let cm3 = if has_m3 { grid[idx - step3] as i32 } else { 0 };
                let cm1 = if has_m1 { grid[idx - step] as i32 } else { 0 };
                let cp1 = if has_p1 { grid[idx + step] as i32 } else { 0 };
                let cp3 = if has_p3 { grid[idx + step3] as i32 } else { 0 };
                grid[idx] = (grid[idx] as i32 - ((9 * (cm1 + cp1) - (cm3 + cp3) + 16) >> 5)) as i16;
                x += s;
            }
        }
        k += 2;
    }

    // Prediction pass: update odd rows (k = 1, 3, 5, ...) using even neighbors.
    let mut k = 1usize;
    while k <= kmax {
        let row_off = k * step;
        if k >= 3 && k + 3 <= kmax {
            if s == 1 {
                let m3 = row_off - step3;
                let m1 = row_off - step;
                let p1 = row_off + step;
                let p3 = row_off + step3;
                assert!(p3 + w <= grid.len());
                for x in 0..w {
                    let a = grid[m1 + x] as i32 + grid[p1 + x] as i32;
                    let b = grid[m3 + x] as i32 + grid[p3 + x] as i32;
                    grid[row_off + x] = (grid[row_off + x] as i32 + ((9 * a - b + 8) >> 4)) as i16;
                }
            } else {
                let mut x = 0usize;
                while x < w {
                    let idx = row_off + x;
                    let a = grid[idx - step] as i32 + grid[idx + step] as i32;
                    let b = grid[idx - step3] as i32 + grid[idx + step3] as i32;
                    grid[idx] = (grid[idx] as i32 + ((9 * a - b + 8) >> 4)) as i16;
                    x += s;
                }
            }
        } else if k < kmax {
            let mut x = 0usize;
            while x < w {
                let idx = row_off + x;
                let delta = (grid[idx - step] as i32 + grid[idx + step] as i32 + 1) >> 1;
                grid[idx] = (grid[idx] as i32 + delta) as i16;
                x += s;
            }
        } else {
            let mut x = 0usize;
            while x < w {
                let idx = row_off + x;
                grid[idx] = (grid[idx] as i32 + grid[idx - step] as i32) as i16;
                x += s;
            }
        }
        k += 2;
    }
}

/// Horizontal inverse lifting + prediction pass for scale `s` over rows `0, s, 2s, ...`.
fn backward_horizontal(grid: &mut [i16], w: usize, h: usize, s: usize) {
    let kmax = (w - 1) / s;
    if kmax == 0 {
        return;
    }
    let s3 = s * 3;
    let mut y = 0usize;
    while y < h {
        let row = &mut grid[y * w..(y + 1) * w];

        // Lifting pass (even k).
        let mut k = 0usize;
        while k <= kmax {
            let idx = k * s;
            if k >= 3 && k + 3 <= kmax {
                let a = row[idx - s] as i32 + row[idx + s] as i32;
                let b = row[idx - s3] as i32 + row[idx + s3] as i32;
                row[idx] = (row[idx] as i32 - ((9 * a - b + 16) >> 5)) as i16;
            } else {
                let cm3 = if k >= 3 { row[idx - s3] as i32 } else { 0 };
                let cm1 = if k >= 1 { row[idx - s] as i32 } else { 0 };
                let cp1 = if k < kmax { row[idx + s] as i32 } else { 0 };
                let cp3 = if k + 3 <= kmax {
                    row[idx + s3] as i32
                } else {
                    0
                };
                row[idx] = (row[idx] as i32 - ((9 * (cm1 + cp1) - (cm3 + cp3) + 16) >> 5)) as i16;
            }
            k += 2;
        }

        // Prediction pass (odd k).
        let mut k = 1usize;
        while k <= kmax {
            let idx = k * s;
            if k >= 3 && k + 3 <= kmax {
                let a = row[idx - s] as i32 + row[idx + s] as i32;
                let b = row[idx - s3] as i32 + row[idx + s3] as i32;
                row[idx] = (row[idx] as i32 + ((9 * a - b + 8) >> 4)) as i16;
            } else if k < kmax {
                let delta = (row[idx - s] as i32 + row[idx + s] as i32 + 1) >> 1;
                row[idx] = (row[idx] as i32 + delta) as i16;
            } else {
                row[idx] = (row[idx] as i32 + row[idx - s] as i32) as i16;
            }
            k += 2;
        }

        y += s;
    }
}
