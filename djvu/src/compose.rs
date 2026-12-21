//! Three-layer Mixed Raster Content (MRC) compositor for DjVu pages.
//!
//! Composites `Jb2Mask`, `Iw44Image` background, and `FgLayer` (`FG44`, `FGbz`, or solid black)
//! for any sub-region and reduction factor `1..=12`, reconstructing IW44 planes at reduced
//! wavelet resolution whenever possible.

use crate::error::{Error, Result};
use crate::fgbz::FgPalette;
use crate::iff::{PageInfo, Rotation};
use crate::iw44::Iw44Image;
use crate::jb2::Jb2Mask;

/// Foreground color representation for a DjVu page.
#[derive(Debug, Clone)]
pub enum FgLayer {
    /// No explicit foreground color chunk: solid black (`#000000`).
    SolidBlack,
    /// Continuous-tone IW44 foreground color layer (`FG44`).
    Iw44(Iw44Image),
    /// Per-blit or solid palette foreground color layer (`FGbz`).
    Palette(FgPalette),
}

impl FgLayer {
    /// Approximate heap memory usage in bytes.
    pub fn approx_memory_bytes(&self) -> usize {
        match self {
            FgLayer::SolidBlack => 0,
            FgLayer::Iw44(iw) => iw.approx_memory_bytes(),
            FgLayer::Palette(p) => {
                p.colors.len() * 3 + p.blit_color_indices.as_ref().map_or(0, |v| v.len() * 2)
            }
        }
    }
}

/// Decoded, cacheable layers of a single DjVu page.
///
/// Callers can store this struct (or its individual fields) in an LRU cache and
/// re-render tiles or zoom levels without re-decoding the page chunks.
#[derive(Debug, Clone)]
pub struct PageLayers {
    pub info: PageInfo,
    pub mask: Option<Jb2Mask>,
    pub background: Option<Iw44Image>,
    pub foreground: FgLayer,
}

impl PageLayers {
    /// Approximate heap memory usage in bytes (useful for LRU cache budgeting).
    pub fn approx_memory_bytes(&self) -> usize {
        self.mask.as_ref().map_or(0, Jb2Mask::approx_memory_bytes)
            + self
                .background
                .as_ref()
                .map_or(0, Iw44Image::approx_memory_bytes)
            + self.foreground.approx_memory_bytes()
    }

    /// Composites a region of the page at subsample factor `reduction` (`1..=12`)
    /// into caller-supplied RGBA8 buffer `out` (`region.width * region.height * 4` bytes).
    pub fn render_region(
        &self,
        region: RenderRegion,
        reduction: u32,
        out: &mut [u8],
    ) -> Result<()> {
        render_region(
            self.info,
            self.mask.as_ref(),
            self.background.as_ref(),
            &self.foreground,
            region,
            reduction,
            out,
        )
    }

    /// Convenience helper that allocates and returns an `RgbaImage` for the full page
    /// at subsample factor `reduction` (`1..=12`).
    pub fn render(&self, reduction: u32) -> Result<RgbaImage> {
        let (w, h) = reduced_size(self.info, reduction)?;
        let mut data = vec![0u8; (w as usize) * (h as usize) * 4];
        self.render_region(RenderRegion::new(0, 0, w, h), reduction, &mut data)?;
        Ok(RgbaImage {
            width: w,
            height: h,
            data,
        })
    }
}

/// Rectangular region in reduced display-oriented pixel coordinates (top-left origin).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RenderRegion {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl RenderRegion {
    #[inline]
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

/// Tightly packed top-down RGBA8 image buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// Returns the `(width, height)` of a display-oriented page at subsample factor `reduction` (`1..=12`).
pub fn reduced_size(info: PageInfo, reduction: u32) -> Result<(u32, u32)> {
    if !(1..=12).contains(&reduction) {
        return Err(Error::InvalidRenderRequest(format!(
            "reduction must be in 1..=12, got {reduction}"
        )));
    }
    let (dw, dh) = info.display_size();
    Ok((dw.div_ceil(reduction), dh.div_ceil(reduction)))
}

/// Composites a region of a DjVu page at subsample factor `reduction` (`1..=12`)
/// straight from its decoded layer objects into `out` (RGBA8, top-to-bottom, left-to-right).
///
/// `region` is specified in reduced display pixel coordinates (`0..ceil(disp_w/reduction)`,
/// `0..ceil(disp_h/reduction)`). `out` must have length `>= region.width * region.height * 4`.
pub fn render_region(
    info: PageInfo,
    mask: Option<&Jb2Mask>,
    background: Option<&Iw44Image>,
    foreground: &FgLayer,
    region: RenderRegion,
    reduction: u32,
    out: &mut [u8],
) -> Result<()> {
    let (full_disp_w, full_disp_h) = reduced_size(info, reduction)?;
    let out_w = region.width as usize;
    let out_h = region.height as usize;
    let needed = out_w
        .checked_mul(out_h)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| Error::InvalidRenderRequest("output buffer size overflow".into()))?;
    if out.len() < needed {
        return Err(Error::InvalidRenderRequest(format!(
            "output buffer too small: got {}, need {needed}",
            out.len()
        )));
    }
    if out_w == 0 || out_h == 0 {
        return Ok(());
    }
    if region.x.saturating_add(region.width) > full_disp_w
        || region.y.saturating_add(region.height) > full_disp_h
    {
        return Err(Error::InvalidRenderRequest(format!(
            "region ({}, {}, {}x{}) exceeds reduced page bounds {}x{}",
            region.x, region.y, region.width, region.height, full_disp_w, full_disp_h
        )));
    }

    let r = reduction as usize;
    let (raw_x0, raw_y0, raw_w_out, raw_h_out) = display_region_to_raw(info, region, r);

    // Composite in unrotated (raw) reduced space first if rotated, or directly into `out` when Rot0!
    if info.rotation == Rotation::Rot0 {
        composite_raw_region(
            info,
            mask,
            background,
            foreground,
            raw_x0,
            raw_y0,
            raw_w_out,
            raw_h_out,
            r,
            &mut out[..needed],
        );
    } else {
        let mut raw_rgba = vec![255u8; raw_w_out * raw_h_out * 4];
        composite_raw_region(
            info,
            mask,
            background,
            foreground,
            raw_x0,
            raw_y0,
            raw_w_out,
            raw_h_out,
            r,
            &mut raw_rgba,
        );
        rotate_rgba_into(
            &raw_rgba,
            raw_w_out,
            raw_h_out,
            info.rotation,
            &mut out[..needed],
            out_w,
            out_h,
        );
    }

    // Apply non-standard display gamma if the page explicitly specifies one far from 2.2.
    if (info.gamma - 2.2).abs() > 0.05 && info.gamma > 0.1 {
        let exp = 2.2 / info.gamma;
        let mut lut = [0u8; 256];
        for (i, slot) in lut.iter_mut().enumerate() {
            let v = (i as f32 / 255.0).powf(exp);
            *slot = (v * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
        }
        for px in out[..needed].as_chunks_mut::<4>().0 {
            px[0] = lut[px[0] as usize];
            px[1] = lut[px[1] as usize];
            px[2] = lut[px[2] as usize];
        }
    }

    Ok(())
}

/// Maps a display-space reduced region to an unrotated raw-space reduced region
/// `(raw_red_x0, raw_red_y0, raw_red_w, raw_red_h)`.
fn display_region_to_raw(
    info: PageInfo,
    region: RenderRegion,
    r: usize,
) -> (usize, usize, usize, usize) {
    let raw_red_w_full = (info.width as usize).div_ceil(r);
    let raw_red_h_full = (info.height as usize).div_ceil(r);
    let dx0 = region.x as usize;
    let dy0 = region.y as usize;
    let dw = region.width as usize;
    let dh = region.height as usize;

    match info.rotation {
        Rotation::Rot0 => (dx0, dy0, dw, dh),
        Rotation::Rot180 => {
            let rx0 = raw_red_w_full.saturating_sub(dx0 + dw);
            let ry0 = raw_red_h_full.saturating_sub(dy0 + dh);
            (rx0, ry0, dw, dh)
        }
        Rotation::Rot90Cw => {
            // disp (dx, dy) -> raw (rx = dy, ry = raw_h - 1 - dx)
            let rx0 = dy0;
            let ry0 = raw_red_h_full.saturating_sub(dx0 + dw);
            (rx0, ry0, dh, dw)
        }
        Rotation::Rot90Ccw => {
            // disp (dx, dy) -> raw (rx = raw_w - 1 - dy, ry = dx)
            let rx0 = raw_red_w_full.saturating_sub(dy0 + dh);
            let ry0 = dx0;
            (rx0, ry0, dh, dw)
        }
    }
}

fn rotate_rgba_into(
    src: &[u8],
    sw: usize,
    sh: usize,
    rot: Rotation,
    dst: &mut [u8],
    dw: usize,
    dh: usize,
) {
    match rot {
        Rotation::Rot0 => dst[..dw * dh * 4].copy_from_slice(&src[..dw * dh * 4]),
        Rotation::Rot180 => {
            for dy in 0..dh {
                let sy = sh - 1 - dy;
                for dx in 0..dw {
                    let sx = sw - 1 - dx;
                    let si = (sy * sw + sx) * 4;
                    let di = (dy * dw + dx) * 4;
                    dst[di..di + 4].copy_from_slice(&src[si..si + 4]);
                }
            }
        }
        Rotation::Rot90Cw => {
            for dy in 0..dh {
                let sx = dy;
                for dx in 0..dw {
                    let sy = sh - 1 - dx;
                    let si = (sy * sw + sx) * 4;
                    let di = (dy * dw + dx) * 4;
                    dst[di..di + 4].copy_from_slice(&src[si..si + 4]);
                }
            }
        }
        Rotation::Rot90Ccw => {
            for dy in 0..dh {
                let sx = sw - 1 - dy;
                for dx in 0..dw {
                    let sy = dx;
                    let si = (sy * sw + sx) * 4;
                    let di = (dy * dw + dx) * 4;
                    dst[di..di + 4].copy_from_slice(&src[si..si + 4]);
                }
            }
        }
    }
}

/// Decoded regional RGB slice of an IW44 layer with its effective scale relative to full page pixels.
struct SampledIw44 {
    /// Width and height of `rgb` in its own subsampled IW44 pixels.
    w: usize,
    h: usize,
    /// Origin of `rgb` in the subsampled IW44 grid.
    ox: usize,
    oy: usize,
    /// Effective full-page pixels per 1 pixel of `rgb` (approximately `layer_sub * (1 << shift)`).
    eff_w_full: usize,
    eff_h_full: usize,
    rgb: Vec<u8>,
}

impl SampledIw44 {
    #[allow(clippy::too_many_arguments)]
    fn decode_for_raw_window(
        iw: &Iw44Image,
        page_w: usize,
        page_h: usize,
        raw_px_x0: usize,
        raw_px_y0: usize,
        raw_px_x1: usize,
        raw_px_y1: usize,
        reduction: usize,
    ) -> Self {
        let iw_w = iw.width() as usize;
        let iw_h = iw.height() as usize;
        // Native subsampling factor of this IW44 layer relative to page INFO (typically 1, 3, 6, 12).
        let layer_sub = (page_w.div_ceil(iw_w.max(1)))
            .max(page_h.div_ceil(iw_h.max(1)))
            .max(1);

        // Choose largest power-of-two wavelet shift `0..=4` such that `layer_sub * (1 << shift) <= reduction`.
        let mut shift: u32 = 0;
        while shift < 4 && (layer_sub << (shift + 1)) <= reduction {
            shift += 1;
        }
        let sub = 1usize << shift;
        let eff_w_full = iw_w.div_ceil(sub);
        let eff_h_full = iw_h.div_ceil(sub);

        // Map full-page pixel window [raw_px_x0..raw_px_x1, raw_px_y0..raw_px_y1) into
        // subsampled IW44 coordinates [0..eff_w_full, 0..eff_h_full), with 1-pixel bilinear margin.
        let ox = (raw_px_x0 * eff_w_full / page_w.max(1)).saturating_sub(1);
        let oy = (raw_px_y0 * eff_h_full / page_h.max(1)).saturating_sub(1);
        let ex = ((raw_px_x1 * eff_w_full).div_ceil(page_w.max(1)) + 1).min(eff_w_full);
        let ey = ((raw_px_y1 * eff_h_full).div_ceil(page_h.max(1)) + 1).min(eff_h_full);
        let w = ex.saturating_sub(ox).max(1).min(eff_w_full - ox);
        let h = ey.saturating_sub(oy).max(1).min(eff_h_full - oy);

        let rgb = iw.reconstruct_region_rgb(shift, ox, oy, w, h);
        Self {
            w,
            h,
            ox,
            oy,
            eff_w_full,
            eff_h_full,
            rgb,
        }
    }

    /// Precomputes horizontal sampling table `(ix0_byte_off, ix1_byte_off, wx)` for a row of `out_w` pixels.
    fn build_x_lut(
        &self,
        rx0: usize,
        out_w: usize,
        r: usize,
        page_w: usize,
    ) -> Vec<(usize, usize, u32)> {
        let pw = page_w.max(1);
        let max_x = self.w - 1;
        (0..out_w)
            .map(|dx| {
                let cx = ((rx0 + dx) * r + (r >> 1)).min(page_w.saturating_sub(1));
                let fx = (cx * self.eff_w_full * 256) / pw;
                let ix = (fx >> 8).saturating_sub(self.ox).min(max_x);
                let ix1 = (ix + 1).min(max_x);
                (ix * 3, ix1 * 3, (fx & 0xFF) as u32)
            })
            .collect()
    }

    /// Returns `(row0_slice, row1_slice, wy)` for vertical fixed-point coordinate `fy`.
    #[inline(always)]
    fn y_rows(&self, fy: usize) -> (&[u8], &[u8], u32) {
        let iy = (fy >> 8).saturating_sub(self.oy).min(self.h - 1);
        let iy1 = (iy + 1).min(self.h - 1);
        let row_bytes = self.w * 3;
        let r0 = &self.rgb[iy * row_bytes..(iy + 1) * row_bytes];
        let r1 = &self.rgb[iy1 * row_bytes..(iy1 + 1) * row_bytes];
        (r0, r1, (fy & 0xFF) as u32)
    }

    /// Bilinearly samples a pixel from pre-fetched vertical row slices and precomputed x entry.
    #[inline(always)]
    fn sample_row(r0: &[u8], r1: &[u8], wy: u32, x_entry: (usize, usize, u32)) -> [u8; 3] {
        let (i0, i1, wx) = x_entry;
        let iwx = 256 - wx;
        let iwy = 256 - wy;
        let w00 = iwx * iwy;
        let w10 = wx * iwy;
        let w01 = iwx * wy;
        let w11 = wx * wy;
        let r = (r0[i0] as u32 * w00
            + r0[i1] as u32 * w10
            + r1[i0] as u32 * w01
            + r1[i1] as u32 * w11
            + 32768)
            >> 16;
        let g = (r0[i0 + 1] as u32 * w00
            + r0[i1 + 1] as u32 * w10
            + r1[i0 + 1] as u32 * w01
            + r1[i1 + 1] as u32 * w11
            + 32768)
            >> 16;
        let b = (r0[i0 + 2] as u32 * w00
            + r0[i1 + 2] as u32 * w10
            + r1[i0 + 2] as u32 * w01
            + r1[i1 + 2] as u32 * w11
            + 32768)
            >> 16;
        [r as u8, g as u8, b as u8]
    }
}

#[allow(clippy::too_many_arguments)]
fn composite_raw_region(
    info: PageInfo,
    mask: Option<&Jb2Mask>,
    background: Option<&Iw44Image>,
    foreground: &FgLayer,
    rx0: usize,
    ry0: usize,
    out_w: usize,
    out_h: usize,
    r: usize,
    out: &mut [u8],
) {
    let page_w = info.width as usize;
    let page_h = info.height as usize;
    let raw_px_x0 = rx0 * r;
    let raw_px_y0 = ry0 * r;
    let raw_px_x1 = ((rx0 + out_w) * r).min(page_w);
    let raw_px_y1 = ((ry0 + out_h) * r).min(page_h);
    let raw_px_w = raw_px_x1.saturating_sub(raw_px_x0);
    let raw_px_h = raw_px_y1.saturating_sub(raw_px_y0);

    // Fast path 1: Pure bi-level page (no BG44, SolidBlack or single-color FGbz).
    if background.is_none() {
        let solid_fg: Option<[u8; 3]> = match foreground {
            FgLayer::SolidBlack => Some([0, 0, 0]),
            FgLayer::Palette(pal) if pal.blit_color_indices.is_none() => {
                Some(pal.color_for_blit(0))
            }
            _ => None,
        };
        if let (Some(mask), Some(fg_rgb)) = (mask, solid_fg) {
            render_bilevel_fast(
                mask, raw_px_x0, raw_px_y0, raw_px_w, raw_px_h, out_w, out_h, r, fg_rgb, out,
            );
            return;
        }
    }

    // Reconstruct background layer at reduced wavelet resolution if present.
    let bg_sampled = background.map(|bg| {
        SampledIw44::decode_for_raw_window(
            bg, page_w, page_h, raw_px_x0, raw_px_y0, raw_px_x1, raw_px_y1, r,
        )
    });

    // Fast path 2: Photo page (no mask, only BG44).
    let Some(mask) = mask else {
        if let Some(bg) = &bg_sampled {
            // Direct 1:1 copy fast path when IW44 grid matches output pixel grid.
            if r == 1
                && bg.eff_w_full == page_w
                && bg.eff_h_full == page_h
                && bg.ox <= rx0
                && bg.oy <= ry0
            {
                let ox_off = rx0 - bg.ox;
                let oy_off = ry0 - bg.oy;
                for dy in 0..out_h {
                    let sy = (oy_off + dy).min(bg.h - 1);
                    let src_row = &bg.rgb[sy * bg.w * 3..(sy + 1) * bg.w * 3];
                    let dst_row = &mut out[dy * out_w * 4..(dy + 1) * out_w * 4];
                    for dx in 0..out_w {
                        let sx = (ox_off + dx).min(bg.w - 1) * 3;
                        let di = dx * 4;
                        dst_row[di] = src_row[sx];
                        dst_row[di + 1] = src_row[sx + 1];
                        dst_row[di + 2] = src_row[sx + 2];
                        dst_row[di + 3] = 255;
                    }
                }
                return;
            }
            let bg_x_lut = bg.build_x_lut(rx0, out_w, r, page_w);
            for dy in 0..out_h {
                let cy = ((ry0 + dy) * r + (r >> 1)).min(page_h.saturating_sub(1));
                let fy = (cy * bg.eff_h_full * 256) / page_h.max(1);
                let (r0, r1, wy) = bg.y_rows(fy);
                let dst_row = &mut out[dy * out_w * 4..(dy + 1) * out_w * 4];
                for (dx, &x_entry) in bg_x_lut.iter().enumerate().take(out_w) {
                    let c = SampledIw44::sample_row(r0, r1, wy, x_entry);
                    let di = dx * 4;
                    dst_row[di] = c[0];
                    dst_row[di + 1] = c[1];
                    dst_row[di + 2] = c[2];
                    dst_row[di + 3] = 255;
                }
            }
        } else {
            out.fill(255);
        }
        return;
    };

    let bg_x_lut = bg_sampled
        .as_ref()
        .map(|bg| bg.build_x_lut(rx0, out_w, r, page_w))
        .unwrap_or_default();

    // Fast path 3: Compound page with multi-color per-blit indexed FGbz palette.
    // Process in cache-friendly horizontal strips to avoid allocating a huge full-page u32 buffer.
    if let FgLayer::Palette(pal) = foreground
        && pal.colors.len() > 1
        && pal.blit_color_indices.is_some()
    {
        let area = (r * r) as u32;
        let strip_out_h = (64 / r).max(1).min(out_h.max(1));
        let mut strip_ids = vec![0u32; raw_px_w * (strip_out_h * r)];

        let mut dy_base = 0usize;
        while dy_base < out_h {
            let cur_out_h = (out_h - dy_base).min(strip_out_h);
            let strip_raw_y0 = raw_px_y0 + dy_base * r;
            let strip_raw_h = (cur_out_h * r).min(raw_px_y1.saturating_sub(strip_raw_y0));
            mask.rasterize_region_blit_ids_into(
                raw_px_x0 as i32,
                strip_raw_y0 as i32,
                raw_px_w,
                strip_raw_h,
                &mut strip_ids,
            );
            for local_dy in 0..cur_out_h {
                let dy = dy_base + local_dy;
                let cy = ((ry0 + dy) * r + (r >> 1)).min(page_h.saturating_sub(1));
                let bg_row = bg_sampled.as_ref().map(|bg| {
                    let fy = (cy * bg.eff_h_full * 256) / page_h.max(1);
                    bg.y_rows(fy)
                });
                let sy0 = local_dy * r;
                let sy1 = (sy0 + r).min(strip_raw_h);
                let dst_row = &mut out[dy * out_w * 4..(dy + 1) * out_w * 4];
                for (dx, bg_x) in bg_x_lut
                    .iter()
                    .copied()
                    .chain(std::iter::repeat((0, 0, 0)))
                    .enumerate()
                    .take(out_w)
                {
                    let bg_c = bg_row.map_or([255, 255, 255], |(r0, r1, wy)| {
                        SampledIw44::sample_row(r0, r1, wy, bg_x)
                    });
                    let sx0 = dx * r;
                    let sx1 = (sx0 + r).min(raw_px_w);
                    let mut fr = 0u32;
                    let mut fg = 0u32;
                    let mut fb = 0u32;
                    let mut cov = 0u32;
                    for sy in sy0..sy1 {
                        let row = &strip_ids[sy * raw_px_w..sy * raw_px_w + raw_px_w];
                        for &tag in &row[sx0..sx1] {
                            if tag != 0 {
                                let c = pal.color_for_blit((tag - 1) as usize);
                                fr += c[0] as u32;
                                fg += c[1] as u32;
                                fb += c[2] as u32;
                                cov += 1;
                            }
                        }
                    }
                    let di = dx * 4;
                    if cov == 0 {
                        dst_row[di] = bg_c[0];
                        dst_row[di + 1] = bg_c[1];
                        dst_row[di + 2] = bg_c[2];
                    } else {
                        let inv = area - cov;
                        dst_row[di] = ((bg_c[0] as u32 * inv + fr + (area >> 1)) / area) as u8;
                        dst_row[di + 1] = ((bg_c[1] as u32 * inv + fg + (area >> 1)) / area) as u8;
                        dst_row[di + 2] = ((bg_c[2] as u32 * inv + fb + (area >> 1)) / area) as u8;
                    }
                    dst_row[di + 3] = 255;
                }
            }
            dy_base += cur_out_h;
        }
        return;
    }

    // Standard Compound page: BG44 (or white) + JB2 mask + FG44 (or solid color).
    let fg_sampled = match foreground {
        FgLayer::Iw44(fg_iw) => Some(SampledIw44::decode_for_raw_window(
            fg_iw, page_w, page_h, raw_px_x0, raw_px_y0, raw_px_x1, raw_px_y1, r,
        )),
        _ => None,
    };
    let fg_solid = match foreground {
        FgLayer::Palette(pal) => pal.color_for_blit(0),
        _ => [0, 0, 0],
    };
    let fg_x_lut = fg_sampled
        .as_ref()
        .map(|fg| fg.build_x_lut(rx0, out_w, r, page_w))
        .unwrap_or_default();

    let (row_words, bits) =
        mask.rasterize_region_bits(raw_px_x0 as i32, raw_px_y0 as i32, raw_px_w, raw_px_h);
    let area = (r * r) as u32;

    for dy in 0..out_h {
        let cy = ((ry0 + dy) * r + (r >> 1)).min(page_h.saturating_sub(1));
        let bg_row = bg_sampled.as_ref().map(|bg| {
            let fy = (cy * bg.eff_h_full * 256) / page_h.max(1);
            bg.y_rows(fy)
        });
        let fg_row = fg_sampled.as_ref().map(|fg| {
            let fy = (cy * fg.eff_h_full * 256) / page_h.max(1);
            fg.y_rows(fy)
        });
        let sy0 = dy * r;
        let sy1 = (sy0 + r).min(raw_px_h);
        let dst_row = &mut out[dy * out_w * 4..(dy + 1) * out_w * 4];

        for dx in 0..out_w {
            let cov = cell_coverage(&bits, row_words, raw_px_w, dx * r, sy0, sy1, r);
            let di = dx * 4;
            if cov == 0 {
                let bg_c = bg_row.map_or([255, 255, 255], |(r0, r1, wy)| {
                    SampledIw44::sample_row(r0, r1, wy, bg_x_lut[dx])
                });
                dst_row[di] = bg_c[0];
                dst_row[di + 1] = bg_c[1];
                dst_row[di + 2] = bg_c[2];
            } else if cov == area {
                let fg_c = fg_row.map_or(fg_solid, |(r0, r1, wy)| {
                    SampledIw44::sample_row(r0, r1, wy, fg_x_lut[dx])
                });
                dst_row[di] = fg_c[0];
                dst_row[di + 1] = fg_c[1];
                dst_row[di + 2] = fg_c[2];
            } else {
                let bg_c = bg_row.map_or([255, 255, 255], |(r0, r1, wy)| {
                    SampledIw44::sample_row(r0, r1, wy, bg_x_lut[dx])
                });
                let fg_c = fg_row.map_or(fg_solid, |(r0, r1, wy)| {
                    SampledIw44::sample_row(r0, r1, wy, fg_x_lut[dx])
                });
                let inv = area - cov;
                dst_row[di] =
                    ((bg_c[0] as u32 * inv + fg_c[0] as u32 * cov + (area >> 1)) / area) as u8;
                dst_row[di + 1] =
                    ((bg_c[1] as u32 * inv + fg_c[1] as u32 * cov + (area >> 1)) / area) as u8;
                dst_row[di + 2] =
                    ((bg_c[2] as u32 * inv + fg_c[2] as u32 * cov + (area >> 1)) / area) as u8;
            }
            dst_row[di + 3] = 255;
        }
    }
}

/// Fast path for bi-level pages (white background + solid foreground color + JB2 mask).
#[allow(clippy::too_many_arguments)]
fn render_bilevel_fast(
    mask: &Jb2Mask,
    raw_px_x0: usize,
    raw_px_y0: usize,
    raw_px_w: usize,
    raw_px_h: usize,
    out_w: usize,
    out_h: usize,
    r: usize,
    fg_rgb: [u8; 3],
    out: &mut [u8],
) {
    let (row_words, bits) =
        mask.rasterize_region_bits(raw_px_x0 as i32, raw_px_y0 as i32, raw_px_w, raw_px_h);
    let area = r * r;
    let mut lut = [[0u8; 4]; 145];
    for (cov, slot) in lut.iter_mut().enumerate().take(area + 1) {
        let inv = (area - cov) as u32;
        let c = cov as u32;
        let a = area as u32;
        *slot = [
            ((255 * inv + fg_rgb[0] as u32 * c + (a >> 1)) / a) as u8,
            ((255 * inv + fg_rgb[1] as u32 * c + (a >> 1)) / a) as u8,
            ((255 * inv + fg_rgb[2] as u32 * c + (a >> 1)) / a) as u8,
            255,
        ];
    }

    // Fill entire output white once; only overwrite non-white pixels/words!
    out.fill(255);

    if r == 1 {
        for dy in 0..out_h.min(raw_px_h) {
            let dst_row = &mut out[dy * out_w * 4..(dy + 1) * out_w * 4];
            let src_row = &bits[dy * row_words..(dy + 1) * row_words];
            for (widx, &word) in src_row.iter().enumerate() {
                if word == 0 {
                    continue;
                }
                let base_x = widx << 6;
                let mut w = word;
                while w != 0 {
                    let bit = w.leading_zeros() as usize;
                    let dx = base_x + bit;
                    if dx < out_w {
                        let di = dx * 4;
                        dst_row[di..di + 4].copy_from_slice(&lut[1]);
                    }
                    w &= !(1u64 << (63 - bit));
                }
            }
        }
        return;
    }

    // For reduction > 1: precompute per-word OR across the `r` rows once per output row
    // so empty 64-px spans skip in O(1).
    let mut row_or = vec![0u64; row_words];
    for dy in 0..out_h {
        let sy0 = dy * r;
        let sy1 = (sy0 + r).min(raw_px_h);
        if sy0 >= sy1 {
            continue;
        }
        row_or.fill(0);
        for sy in sy0..sy1 {
            let srow = &bits[sy * row_words..(sy + 1) * row_words];
            for (dst, &src) in row_or.iter_mut().zip(srow.iter()) {
                *dst |= src;
            }
        }
        let dst_row = &mut out[dy * out_w * 4..(dy + 1) * out_w * 4];
        let mut dx = 0usize;
        while dx < out_w {
            let sx0 = dx * r;
            if sx0 >= raw_px_w {
                break;
            }
            let widx = sx0 >> 6;
            let bit_off = sx0 & 63;
            let or_word = row_or[widx];
            if or_word == 0 {
                let next_word_sx = (widx + 1) << 6;
                let skip_end_dx = (next_word_sx / r).min(out_w);
                if skip_end_dx > dx {
                    dx = skip_end_dx;
                    continue;
                }
                if bit_off + r <= 64 || widx + 1 >= row_words || row_or[widx + 1] == 0 {
                    dx += 1;
                    continue;
                }
            }
            let cov = cell_coverage(&bits, row_words, raw_px_w, sx0, sy0, sy1, r) as usize;
            if cov != 0 {
                let di = dx * 4;
                dst_row[di..di + 4].copy_from_slice(&lut[cov]);
            }
            dx += 1;
        }
    }
}

/// Counts black pixels in `[sx0 .. min(sx0+r, raw_w)) x [sy0 .. sy1)` from a `u64`-packed 1-bit mask.
#[inline(always)]
fn cell_coverage(
    bits: &[u64],
    row_words: usize,
    raw_w: usize,
    sx0: usize,
    sy0: usize,
    sy1: usize,
    r: usize,
) -> u32 {
    if sx0 >= raw_w || sy0 >= sy1 {
        return 0;
    }
    let w_cell = r.min(raw_w - sx0);
    let widx = sx0 >> 6;
    let bit_off = sx0 & 63;
    let mut count = 0u32;

    if bit_off + w_cell <= 64 {
        let mask = ((1u64 << w_cell) - 1) << (64 - bit_off - w_cell);
        for sy in sy0..sy1 {
            count += (bits[sy * row_words + widx] & mask).count_ones();
        }
    } else {
        let hi_bits = 64 - bit_off;
        let lo_bits = w_cell - hi_bits;
        let hi_mask = (1u64 << hi_bits) - 1;
        let lo_mask = !0u64 << (64 - lo_bits);
        for sy in sy0..sy1 {
            let base = sy * row_words + widx;
            count += (bits[base] & hi_mask).count_ones();
            count += (bits[base + 1] & lo_mask).count_ones();
        }
    }
    count
}
