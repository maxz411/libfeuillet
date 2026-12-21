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
///
/// Output pixel `(i, j)` averages the display pixels from `(i * reduction, j * reduction)`,
/// `reduction` further each way as far as the page goes, whatever the page's rotation. A
/// layer stored at lower resolution is upsampled bilinearly and averaged over that block;
/// where the mask covers part of a block, the averaged foreground and background are mixed
/// by the share of the block it covers.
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
    // Cells line up with the display's top left, which is the raw right or bottom edge on
    // an axis the rotation reverses.
    let reversed_x = matches!(info.rotation, Rotation::Rot180 | Rotation::Rot90Ccw);
    let reversed_y = matches!(info.rotation, Rotation::Rot180 | Rotation::Rot90Cw);
    let x = Axis::new(r, info.width as usize, reversed_x);
    let y = Axis::new(r, info.height as usize, reversed_y);
    let gamma = Gamma::for_page(info);
    if info.rotation == Rotation::Rot0 {
        composite_raw_region(
            mask,
            background,
            foreground,
            &gamma,
            x,
            y,
            raw_x0,
            raw_y0,
            raw_w_out,
            raw_h_out,
            &mut out[..needed],
        );
    } else {
        let mut raw_rgba = vec![255u8; raw_w_out * raw_h_out * 4];
        composite_raw_region(
            mask,
            background,
            foreground,
            &gamma,
            x,
            y,
            raw_x0,
            raw_y0,
            raw_w_out,
            raw_h_out,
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
/// The cells of one raw axis: output pixel `k` covers raw pixels `bounds(k)`. Cells are
/// `r` pixels wide and line up with the page's display edge, which is the raw edge at
/// `len` when the rotation reverses this axis: then `off` shifts them so the partial cell
/// falls at raw 0.
#[derive(Clone, Copy)]
struct Axis {
    r: usize,
    off: usize,
    len: usize,
}

impl Axis {
    fn new(r: usize, len: usize, reversed: bool) -> Self {
        let off = if reversed { (r - len % r) % r } else { 0 };
        Self { r, off, len }
    }

    #[inline]
    fn bounds(&self, k: usize) -> (usize, usize) {
        let start = (k * self.r).saturating_sub(self.off).min(self.len);
        let end = ((k + 1) * self.r).saturating_sub(self.off).min(self.len);
        (start, end)
    }
}

/// The layer sample at or left of page pixel `p`'s centre and how far past it the centre
/// lies, in 256ths: the pixel's bilinear weights are `256 - frac` there and `frac` on the
/// next sample. `scale` page pixels per sample, `last` the last sample.
#[inline]
fn sample_at(p: usize, scale: usize, last: usize) -> (usize, u32) {
    let u = ((2 * p + 1) * 128 / scale) as isize - 128;
    let (i0, frac) = if u <= 0 {
        (0, 0)
    } else {
        ((u >> 8) as usize, (u & 255) as u32)
    };
    if i0 >= last { (last, 0) } else { (i0, frac) }
}

/// A page's gamma correction, applied to every colour before compositing so that
/// averaging, which comes after, works on the colours shown.
pub(crate) struct Gamma(Option<[u8; 256]>);

impl Gamma {
    /// The correction for a page that asks for a display gamma far from 2.2, if any.
    fn for_page(info: PageInfo) -> Self {
        if (info.gamma - 2.2).abs() <= 0.05 || info.gamma <= 0.1 {
            return Self(None);
        }
        let exp = 2.2 / info.gamma;
        let mut lut = [0u8; 256];
        for (i, slot) in lut.iter_mut().enumerate() {
            let v = (i as f32 / 255.0).powf(exp);
            *slot = (v * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
        }
        Self(Some(lut))
    }

    #[inline]
    fn rgb(&self, c: [u8; 3]) -> [u8; 3] {
        match &self.0 {
            Some(lut) => c.map(|v| lut[v as usize]),
            None => c,
        }
    }

    fn apply(&self, bytes: &mut [u8]) {
        if let Some(lut) = &self.0 {
            for v in bytes {
                *v = lut[*v as usize];
            }
        }
    }
}

/// For each of a run of cells, the layer samples it averages and their weights: the
/// bilinear weights of every page pixel in the cell, summed. A cell's weights add up to
/// `256 * its width in pixels`.
struct Taps {
    cells: Vec<TapCell>,
    weights: Vec<u32>,
}

#[derive(Clone, Copy)]
struct TapCell {
    /// First layer sample, relative to the window.
    first: u32,
    /// Where the weights start in `Taps::weights`, and how many there are.
    at: u32,
    len: u32,
}

impl Taps {
    /// `scale` page pixels per layer sample, `samples` samples on this axis. Returns the
    /// taps with indices relative to the window, and the window `(start, end)`.
    fn new(axis: Axis, k0: usize, n: usize, scale: usize, samples: usize) -> (Self, usize, usize) {
        let mut cells = Vec::with_capacity(n);
        let mut weights = Vec::new();
        let last = samples.saturating_sub(1);
        let mut lo = usize::MAX;
        let mut hi = 0;
        for k in k0..k0 + n {
            let (a, b) = axis.bounds(k);
            let start = weights.len();
            let mut base = usize::MAX;
            for p in a..b {
                let (i0, frac) = sample_at(p, scale, last);
                if base == usize::MAX {
                    base = i0;
                }
                let need = i0 + 2 - base;
                if weights.len() - start < need {
                    weights.resize(start + need, 0);
                }
                weights[start + i0 - base] += 256 - frac;
                weights[start + i0 + 1 - base] += frac;
            }
            if base == usize::MAX {
                base = 0;
            }
            // Drop trailing zero weights, which may point past the last sample.
            while weights.len() > start && weights[weights.len() - 1] == 0 {
                weights.pop();
            }
            lo = lo.min(base);
            hi = hi.max(base + (weights.len() - start));
            cells.push(TapCell {
                first: base as u32,
                at: start as u32,
                len: (weights.len() - start) as u32,
            });
        }
        let lo = if lo == usize::MAX { 0 } else { lo };
        let hi = hi.max(lo + 1).min(samples.max(1));
        for cell in &mut cells {
            cell.first -= lo as u32;
        }
        (Self { cells, weights }, lo, hi)
    }

    #[inline]
    fn cell(&self, k: usize) -> (TapCell, &[u32]) {
        let cell = self.cells[k];
        let at = cell.at as usize;
        (cell, &self.weights[at..at + cell.len as usize])
    }
}

/// An IW44 layer reconstructed over the window a region needs, at the coarsest wavelet
/// level no coarser than the reduction, with each output cell's averaging taps and each
/// page pixel's bilinear taps.
///
/// Colour sums are in 65536ths: a page pixel's value is the bilinear mix of its four
/// samples with weights in 256ths each way, and a cell's sum is its pixels' summed.
struct LayerWindow {
    rgb: Vec<u8>,
    w: usize,
    h: usize,
    cols: Taps,
    rows: Taps,
    /// Each page pixel column of the region (from its left edge): its sample in the
    /// window and weight; likewise each row.
    pixel_cols: Vec<(u32, u32)>,
    pixel_rows: Vec<(u32, u32)>,
    /// The sum of the right-hand weights of `pixel_cols` before each pixel column.
    frac_prefix: Vec<u32>,
    /// The first pixel column whose left sample is each window column (or a later one).
    column_start: Vec<u32>,
    /// Per-column accumulator for one output row.
    acc: Vec<u32>,
}

impl LayerWindow {
    #[allow(clippy::too_many_arguments)]
    fn new(
        iw: &Iw44Image,
        x: Axis,
        rx0: usize,
        out_w: usize,
        y: Axis,
        ry0: usize,
        out_h: usize,
        gamma: &Gamma,
    ) -> Self {
        let iw_w = iw.width() as usize;
        let iw_h = iw.height() as usize;
        // Native subsampling of the layer relative to the page (typically 1, 3, 6 or 12).
        let layer_sub = x
            .len
            .div_ceil(iw_w.max(1))
            .max(y.len.div_ceil(iw_h.max(1)))
            .max(1);
        let mut shift: u32 = 0;
        while shift < 4 && (layer_sub << (shift + 1)) <= x.r {
            shift += 1;
        }
        let scale = layer_sub << shift;
        let samples_x = iw_w.div_ceil(1 << shift);
        let samples_y = iw_h.div_ceil(1 << shift);
        let (cols, x0, x1) = Taps::new(x, rx0, out_w, scale, samples_x);
        let (rows, y0, y1) = Taps::new(y, ry0, out_h, scale, samples_y);
        let (w, h) = (x1 - x0, y1 - y0);
        let mut rgb = iw.reconstruct_region_rgb(shift, x0, y0, w, h);
        gamma.apply(&mut rgb);
        let pixels = |axis: Axis, k0: usize, n: usize, samples: usize, lo: usize| {
            let (a, _) = axis.bounds(k0);
            let (_, b) = axis.bounds(k0 + n - 1);
            (a..b)
                .map(|p| {
                    let (i0, frac) = sample_at(p, scale, samples.saturating_sub(1));
                    ((i0 - lo) as u32, frac)
                })
                .collect::<Vec<_>>()
        };
        let pixel_cols = pixels(x, rx0, out_w, samples_x, x0);
        let frac_prefix = std::iter::once(0)
            .chain(pixel_cols.iter().scan(0, |sum, &(_, f)| {
                *sum += f;
                Some(*sum)
            }))
            .collect();
        let mut column_start = vec![pixel_cols.len() as u32; w + 1];
        for (p, &(i0, _)) in pixel_cols.iter().enumerate().rev() {
            column_start[i0 as usize] = p as u32;
        }
        for t in (0..w).rev() {
            column_start[t] = column_start[t].min(column_start[t + 1]);
        }
        Self {
            pixel_rows: pixels(y, ry0, out_h, samples_y, y0),
            pixel_cols,
            frac_prefix,
            column_start,
            rgb,
            w,
            h,
            cols,
            rows,
            acc: vec![0; w * 3],
        }
    }

    /// Prepares output row `j`: sums the row taps of every window column.
    fn load_row(&mut self, j: usize) {
        let (cell, weights) = self.rows.cell(j);
        self.acc.fill(0);
        let row_bytes = self.w * 3;
        for (t, &wy) in weights.iter().enumerate() {
            if wy == 0 {
                continue;
            }
            let at = (cell.first as usize + t) * row_bytes;
            let row = &self.rgb[at..at + row_bytes];
            for (acc, &v) in self.acc.iter_mut().zip(row) {
                *acc += wy * v as u32;
            }
        }
    }

    /// The colour sum of output cell `i` in the loaded row. Each partial sum stays below
    /// `255 * (256 * 12)^2`, inside a `u32`.
    #[inline]
    fn cell_sum(&self, i: usize) -> [u64; 3] {
        let (cell, wx) = self.cols.cell(i);
        let first = cell.first as usize * 3;
        let accs = &self.acc[first..first + wx.len() * 3];
        let mut sum = [0u32; 3];
        for (&w, acc) in wx.iter().zip(accs.as_chunks::<3>().0) {
            sum[0] += w * acc[0];
            sum[1] += w * acc[1];
            sum[2] += w * acc[2];
        }
        sum.map(u64::from)
    }
}

impl LayerWindow {
    /// The colour of page pixel `(x, y)` of the region (from its top left).
    #[inline]
    fn pixel(&self, x: usize, y: usize) -> [u8; 3] {
        let (i0, fx) = self.pixel_cols[x];
        let (j0, fy) = self.pixel_rows[y];
        let (i0, j0) = (i0 as usize, j0 as usize);
        let i1 = (i0 + 1).min(self.w - 1);
        let j1 = (j0 + 1).min(self.h - 1);
        let at = |i: usize, j: usize| (j * self.w + i) * 3;
        let (a, b, c, d) = (at(i0, j0), at(i1, j0), at(i0, j1), at(i1, j1));
        std::array::from_fn(|k| {
            let top = u32::from(self.rgb[a + k]) * (256 - fx) + u32::from(self.rgb[b + k]) * fx;
            let bottom = u32::from(self.rgb[c + k]) * (256 - fx) + u32::from(self.rgb[d + k]) * fx;
            ((top * (256 - fy) + bottom * fy + (1 << 15)) >> 16) as u8
        })
    }
}

/// A layer's horizontal interpolation weights summed per window column over some pixels
/// of one row, so their colours add up with one multiply per column instead of per pixel.
///
/// A cell is at most 12 pixels wide and a window samples more than every `r / 2` pixels
/// (see [`LayerWindow::new`]), so a cell's pixels fall between at most four columns.
struct ColumnWeights {
    first: usize,
    weights: [u32; 4],
    pixels: u32,
}

impl ColumnWeights {
    fn new() -> Self {
        Self {
            first: 0,
            weights: [0; 4],
            pixels: 0,
        }
    }

    /// Starts over for pixel columns `[sx0, ..)` of `layer`.
    #[inline]
    fn reset(&mut self, layer: Option<&LayerWindow>, sx0: usize) {
        self.pixels = 0;
        self.weights = [0; 4];
        if let Some(layer) = layer {
            self.first = layer.pixel_cols[sx0].0 as usize;
        }
    }

    #[inline(always)]
    fn add(&mut self, layer: Option<&LayerWindow>, sx: usize) {
        self.pixels += 1;
        if let Some(layer) = layer {
            let (i0, f) = layer.pixel_cols[sx];
            let k = i0 as usize - self.first;
            self.weights[k] += 256 - f;
            self.weights[k + 1] += f;
        }
    }

    /// Adds pixel columns `[a, b)`, a window column at a time.
    #[inline]
    fn add_run(&mut self, layer: Option<&LayerWindow>, a: usize, b: usize) {
        self.pixels += (b - a) as u32;
        let Some(layer) = layer else { return };
        let mut x = a;
        while x < b {
            let i0 = layer.pixel_cols[x].0 as usize;
            let end = b.min(layer.column_start[i0 + 1] as usize);
            let right = layer.frac_prefix[end] - layer.frac_prefix[x];
            let k = i0 - self.first;
            self.weights[k] += 256 * (end - x) as u32 - right;
            self.weights[k + 1] += right;
            x = end;
        }
    }

    /// The colour sum of the added pixels on page row `sy` of the region (from its top),
    /// or of as many pixels of `solid_colour` without a layer, in 65536ths.
    #[inline]
    fn sum(&self, layer: Option<&LayerWindow>, sy: usize, solid_colour: [u8; 3]) -> [u64; 3] {
        let Some(layer) = layer else {
            return solid(solid_colour, self.pixels);
        };
        let (j0, fy) = layer.pixel_rows[sy];
        let j0 = j0 as usize;
        let j1 = (j0 + 1).min(layer.h - 1);
        let row_bytes = layer.w * 3;
        let (top, bottom) = (j0 * row_bytes, j1 * row_bytes);
        let mut sum = [0u64; 3];
        for (k, &w) in self.weights.iter().enumerate() {
            if w != 0 {
                // The last column's right neighbour is itself.
                let at = (self.first + k).min(layer.w - 1) * 3;
                for c in 0..3 {
                    let v = u32::from(layer.rgb[top + at + c]) * (256 - fy)
                        + u32::from(layer.rgb[bottom + at + c]) * fy;
                    sum[c] += u64::from(v) * u64::from(w);
                }
            }
        }
        sum
    }
}

/// `sum` in 65536ths of a colour over `area` pixels, as their rounded average.
#[inline]
fn average(sum: [u64; 3], area: u32) -> [u8; 3] {
    let total = u64::from(area) << 16;
    if total.is_power_of_two() {
        let shift = total.trailing_zeros();
        sum.map(|s| ((s + (total >> 1)) >> shift) as u8)
    } else {
        sum.map(|s| ((s + total / 2) / total) as u8)
    }
}

/// A solid colour as the sum over `n` pixels, in 65536ths.
#[inline]
fn solid(c: [u8; 3], n: u32) -> [u64; 3] {
    c.map(|v| (u64::from(v) * u64::from(n)) << 16)
}

/// Calls `f` with the column (relative to the window) of every set bit of row `sy` in
/// `[sx0, sx1)`.
#[inline]
fn for_each_set(
    bits: &[u64],
    row_words: usize,
    sx0: usize,
    sx1: usize,
    sy: usize,
    mut f: impl FnMut(usize),
) {
    let row = &bits[sy * row_words..(sy + 1) * row_words];
    let mut word_index = sx0 >> 6;
    while word_index << 6 < sx1 {
        let base = word_index << 6;
        let mut word = row[word_index];
        // Keep only the bits in [sx0, sx1).
        if base < sx0 {
            word &= u64::MAX >> (sx0 - base);
        }
        if sx1 < base + 64 {
            word &= !(u64::MAX >> (sx1 - base));
        }
        while word != 0 {
            let bit = word.leading_zeros() as usize;
            word &= !(1u64 << (63 - bit));
            f(base + bit);
        }
        word_index += 1;
    }
}

/// Calls `f` with each run `[a, b)` of set bits (or of clear ones, with `clear`) of row
/// `sy` in `[sx0, sx1)`, columns relative to the window. A run across a word boundary
/// comes in two parts.
#[inline]
fn for_each_run(
    bits: &[u64],
    row_words: usize,
    (sx0, sx1): (usize, usize),
    sy: usize,
    clear: bool,
    mut f: impl FnMut(usize, usize),
) {
    let row = &bits[sy * row_words..(sy + 1) * row_words];
    let flip = if clear { u64::MAX } else { 0 };
    let mut word_index = sx0 >> 6;
    while word_index << 6 < sx1 {
        let base = word_index << 6;
        let mut word = row[word_index] ^ flip;
        if base < sx0 {
            word &= u64::MAX >> (sx0 - base);
        }
        if sx1 < base + 64 {
            word &= !(u64::MAX >> (sx1 - base));
        }
        while word != 0 {
            let start = word.leading_zeros() as usize;
            // The run ends at the first clear bit after `start`.
            let len = (!(word << start)).leading_zeros() as usize;
            f(base + start, base + start + len);
            word &= if start + len == 64 {
                0
            } else {
                u64::MAX >> (start + len)
            };
        }
        word_index += 1;
    }
}

/// Composites raw-space cells `[rx0, rx0 + out_w) x [ry0, ry0 + out_h)` into `out`.
///
/// Every output pixel is the average of the page pixels in its cell, each page pixel
/// being the foreground's colour where the mask covers it and the background's
/// elsewhere, after gamma correction. Unmasked cells are averaged through the layers'
/// cell taps. In a cell the mask partly covers, the sum starts from the layer most of
/// the cell shows; along each row, the pixels showing the other layer are taken out of
/// it and put in from the other layer, run by run.
#[allow(clippy::too_many_arguments)]
fn composite_raw_region(
    mask: Option<&Jb2Mask>,
    background: Option<&Iw44Image>,
    foreground: &FgLayer,
    gamma: &Gamma,
    x: Axis,
    y: Axis,
    rx0: usize,
    ry0: usize,
    out_w: usize,
    out_h: usize,
    out: &mut [u8],
) {
    let px0 = x.bounds(rx0).0;
    let px1 = x.bounds(rx0 + out_w - 1).1;
    let py0 = y.bounds(ry0).0;
    let py1 = y.bounds(ry0 + out_h - 1).1;
    let pw = px1 - px0;
    let ph = py1 - py0;
    // Cell `(i, j)` in pixels relative to the window.
    let cols: Vec<(usize, usize)> = (0..out_w)
        .map(|i| {
            let (a, b) = x.bounds(rx0 + i);
            (a - px0, b - px0)
        })
        .collect();
    let row = |j: usize| {
        let (a, b) = y.bounds(ry0 + j);
        (a - py0, b - py0)
    };
    let put = |out: &mut [u8], i: usize, j: usize, c: [u8; 3]| {
        let at = (j * out_w + i) * 4;
        out[at..at + 3].copy_from_slice(&c);
        out[at + 3] = 255;
    };
    const WHITE: [u8; 3] = [255; 3];

    let solid_fg: Option<[u8; 3]> = match foreground {
        FgLayer::SolidBlack => Some(gamma.rgb([0, 0, 0])),
        FgLayer::Palette(pal) if pal.blit_color_indices.is_none() => {
            Some(gamma.rgb(pal.color_for_blit(0)))
        }
        _ => None,
    };

    // Bi-level page: white paper and one ink colour.
    if background.is_none()
        && let (Some(mask), Some(ink)) = (mask, solid_fg)
    {
        let (row_words, bits) = mask.rasterize_region_bits(px0 as i32, py0 as i32, pw, ph);
        out.fill(255);
        if x.r == 1 {
            // Cells are pixels: paint each set bit.
            for j in 0..out_h {
                for_each_set(&bits, row_words, 0, out_w, j, |i| put(out, i, j, ink));
            }
            return;
        }
        let mut row_or = vec![0u64; row_words];
        for j in 0..out_h {
            let (sy0, sy1) = row(j);
            row_or.fill(0);
            for sy in sy0..sy1 {
                for (dst, &src) in row_or
                    .iter_mut()
                    .zip(&bits[sy * row_words..(sy + 1) * row_words])
                {
                    *dst |= src;
                }
            }
            for (i, &(sx0, sx1)) in cols.iter().enumerate() {
                if coverage(&row_or, 1, sx0, sx1, 0, 1) == 0 {
                    continue;
                }
                let cov = coverage(&bits, row_words, sx0, sx1, sy0, sy1);
                let area = ((sx1 - sx0) * (sy1 - sy0)) as u32;
                let sum = std::array::from_fn(|k| solid(WHITE, area - cov)[k] + solid(ink, cov)[k]);
                put(out, i, j, average(sum, area));
            }
        }
        return;
    }

    let mut bg = background.map(|bg| LayerWindow::new(bg, x, rx0, out_w, y, ry0, out_h, gamma));
    // The paper under the cell's pixels, and under one pixel.
    let paper_sum = |bg: &Option<LayerWindow>, i: usize, area: u32| {
        bg.as_ref().map_or(solid(WHITE, area), |bg| bg.cell_sum(i))
    };
    let mut under = ColumnWeights::new();

    let Some(mask) = mask else {
        // A photo: the background alone.
        for j in 0..out_h {
            if let Some(bg) = &mut bg {
                bg.load_row(j);
            }
            let (sy0, sy1) = row(j);
            for (i, &(sx0, sx1)) in cols.iter().enumerate() {
                let area = ((sx1 - sx0) * (sy1 - sy0)) as u32;
                put(out, i, j, average(paper_sum(&bg, i, area), area));
            }
        }
        return;
    };

    // Ink coloured blit by blit.
    if let FgLayer::Palette(pal) = foreground
        && pal.blit_color_indices.is_some()
    {
        let palette: Vec<[u8; 3]> = pal.colors.iter().map(|&c| gamma.rgb(c)).collect();
        // Strips of output rows, so the blit id buffer stays small.
        let strip_rows = (64 / x.r).max(1);
        let mut ids = Vec::new();
        let mut j0 = 0;
        while j0 < out_h {
            let j1 = (j0 + strip_rows).min(out_h);
            let (sy0, _) = row(j0);
            let (_, sy1) = row(j1 - 1);
            ids.resize(pw * (sy1 - sy0), 0);
            mask.rasterize_region_blit_ids_into(
                px0 as i32,
                (py0 + sy0) as i32,
                pw,
                sy1 - sy0,
                &mut ids,
            );
            for j in j0..j1 {
                if let Some(bg) = &mut bg {
                    bg.load_row(j);
                }
                let (ry_0, ry_1) = row(j);
                for (i, &(sx0, sx1)) in cols.iter().enumerate() {
                    let area = ((sx1 - sx0) * (ry_1 - ry_0)) as u32;
                    let mut sum = paper_sum(&bg, i, area);
                    for sy in ry_0..ry_1 {
                        let tags = &ids[(sy - sy0) * pw..(sy - sy0 + 1) * pw];
                        under.reset(bg.as_ref(), sx0);
                        for (sx, &tag) in tags.iter().enumerate().take(sx1).skip(sx0) {
                            if tag != 0 {
                                under.add(bg.as_ref(), sx);
                                let c = pal.blit_color_index((tag - 1) as usize);
                                let c = palette.get(c).copied().unwrap_or([0; 3]);
                                for k in 0..3 {
                                    sum[k] += u64::from(c[k]) << 16;
                                }
                            }
                        }
                        if under.pixels > 0 {
                            let p = under.sum(bg.as_ref(), sy, WHITE);
                            for k in 0..3 {
                                sum[k] -= p[k];
                            }
                        }
                    }
                    let c = average(sum, area);
                    put(out, i, j, c);
                }
            }
            j0 = j1;
        }
        return;
    }

    // Compound page: background, then the foreground through the mask. The foreground
    // image is only reconstructed here, where a mask shows it.
    let mut fg = match foreground {
        FgLayer::Iw44(iw) => Some(LayerWindow::new(iw, x, rx0, out_w, y, ry0, out_h, gamma)),
        _ => None,
    };
    let ink = solid_fg.unwrap_or([0, 0, 0]);
    let mut over = ColumnWeights::new();
    let (row_words, bits) = mask.rasterize_region_bits(px0 as i32, py0 as i32, pw, ph);
    // At full size every cell is a pixel, the paper's or the ink's.
    let pixels = x.r == 1 && y.r == 1;
    let ink_sum = |fg: &Option<LayerWindow>, i: usize, area: u32| {
        fg.as_ref().map_or(solid(ink, area), |fg| fg.cell_sum(i))
    };
    for j in 0..out_h {
        if let Some(bg) = &mut bg {
            bg.load_row(j);
        }
        if !pixels && let Some(fg) = &mut fg {
            fg.load_row(j);
        }
        let (sy0, sy1) = row(j);
        for (i, &(sx0, sx1)) in cols.iter().enumerate() {
            let area = ((sx1 - sx0) * (sy1 - sy0)) as u32;
            let cov = coverage(&bits, row_words, sx0, sx1, sy0, sy1);
            let c = if cov == 0 {
                average(paper_sum(&bg, i, area), area)
            } else if pixels {
                fg.as_ref().map_or(ink, |fg| fg.pixel(sx0, sy0))
            } else if cov == area {
                average(ink_sum(&fg, i, area), area)
            } else {
                // Starting from the layer most of the cell shows, the other's pixels go in
                // and this one's under them come out.
                let inked = 2 * cov > area;
                let (mut sum, (most, most_solid), (other, other_solid)) = if inked {
                    (
                        ink_sum(&fg, i, area),
                        (fg.as_ref(), ink),
                        (bg.as_ref(), WHITE),
                    )
                } else {
                    (
                        paper_sum(&bg, i, area),
                        (bg.as_ref(), WHITE),
                        (fg.as_ref(), ink),
                    )
                };
                for sy in sy0..sy1 {
                    under.reset(most, sx0);
                    over.reset(other, sx0);
                    for_each_run(&bits, row_words, (sx0, sx1), sy, inked, |a, b| {
                        under.add_run(most, a, b);
                        over.add_run(other, a, b);
                    });
                    if under.pixels > 0 {
                        let p = under.sum(most, sy, most_solid);
                        let q = over.sum(other, sy, other_solid);
                        for k in 0..3 {
                            sum[k] = sum[k] - p[k] + q[k];
                        }
                    }
                }
                average(sum, area)
            };
            put(out, i, j, c);
        }
    }
}

/// Counts set bits in `[sx0, sx1) x [sy0, sy1)` of a mask packed MSB first into `u64` rows
/// of `row_words` words. A cell is at most 64 pixels wide.
#[inline(always)]
fn coverage(bits: &[u64], row_words: usize, sx0: usize, sx1: usize, sy0: usize, sy1: usize) -> u32 {
    if sx0 >= sx1 || sy0 >= sy1 {
        return 0;
    }
    let width = sx1 - sx0;
    let word = sx0 >> 6;
    let offset = sx0 & 63;
    let mut count = 0;
    if offset + width <= 64 {
        let mask = (u64::MAX >> (64 - width)) << (64 - offset - width);
        for sy in sy0..sy1 {
            count += (bits[sy * row_words + word] & mask).count_ones();
        }
    } else {
        let high = u64::MAX >> offset;
        let low = u64::MAX << (128 - offset - width);
        for sy in sy0..sy1 {
            let at = sy * row_words + word;
            count += (bits[at] & high).count_ones() + (bits[at + 1] & low).count_ones();
        }
    }
    count
}
