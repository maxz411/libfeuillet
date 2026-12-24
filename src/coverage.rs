//! Sparse analytic coverage. Each instance is a horizontal run four pixels high.
//! Vello stores four vertical samples in one word per column. Interior runs
//! need no samples. CPU and GPU consume the same runs in PDF paint order.
use crate::build::{Op, Page};
use crate::device::{self, HINTED_SIZES, MIN_PATH_STROKE, UNITS_PER_EM};
use hayro_interpret::{DrawMode, font::HintingCache};
#[cfg(not(target_arch = "wasm32"))]
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use vello::kurbo::{Affine, BezPath, Rect, Shape, Stroke};
use vello::peniko::{Color, Fill};
use vello_common::{
    clip::ClipContext,
    fearless_simd::Level,
    geometry::RectU16,
    strip::visit_strip_fill_segments,
    strip_generator::{StripGenerator, StripStorage},
};

use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) const SOLID: u32 = u32::MAX;

pub(crate) const ROWS: usize = 128;

const SUBPIXEL_X: f64 = 4.0;
const MAX_CACHED_GLYPH: f64 = 128.0;
const MAX_HINTED_OUTLINES: usize = 4096;
const MAX_UNHINTED_OUTLINES: usize = 4096;
const MAX_CACHED_BASES: usize = 4096;
const MAX_GLYPH_RASTER_BYTES: usize = 24 * 1024 * 1024;

static NEXT_GLYPH_GEN: AtomicU64 = AtomicU64::new(1);

fn next_glyph_gen() -> u64 {
    NEXT_GLYPH_GEN.fetch_add(1, Ordering::Relaxed)
}

// The host may be waiting for the interpreter from every thread of its
// own Rayon pool. Never schedule the interpreter's work back onto that pool.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) static POOL: std::sync::LazyLock<Option<rayon::ThreadPool>> =
    std::sync::LazyLock::new(|| {
        let workers = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(16);
        rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .thread_name(|i| format!("feuillet-{i}"))
            .build()
            .ok()
    });

#[derive(Default)]
pub(crate) struct Coverage {
    pub size: (u32, u32),
    pub complex: Vec<(usize, Rect)>,
    pub bands: Vec<Band>,
    spare_bands: Vec<Band>,
    previous: Option<(u32, f64, f64, Option<usize>)>,
    pub white: bool,
    /// The RGBA pixels pages are drawn on.
    pub paper: [u8; 4],
}

impl Coverage {
    /// Whether the viewport background should clear to `paper` (only valid
    /// when a single simple page covers more than half the viewport and its
    /// coverage paints the surrounding gray margins).
    pub fn white_clear(&self) -> bool {
        self.white && self.complex.is_empty()
    }

    /// Drop cached band state while retaining existing band allocations.
    pub fn invalidate(&mut self) {
        self.previous = None;
        for band in &mut self.bands {
            band.cached = false;
            band.complete = false;
        }
    }

    /// Prepare fresh, uncached bands covering `(0, 0)..(w, h)` on `color` paper
    /// for a standalone snapshot, reusing existing band allocations across tall
    /// and short renders without dropping warmed bands.
    pub fn reset_snapshot(&mut self, w: u32, h: u32, color: Color) {
        self.size = (w, h);
        self.paper = color.to_rgba8().to_u8_array();
        self.complex.clear();
        self.white = true;
        self.previous = None;
        let count = (h as usize).div_ceil(ROWS);
        while self.bands.len() < count {
            self.bands.push(self.spare_bands.pop().unwrap_or_default());
        }
        while self.bands.len() > count {
            self.spare_bands.push(self.bands.pop().unwrap());
        }
        for (i, band) in self.bands.iter_mut().enumerate() {
            let top = (i * ROWS) as i32;
            band.at = top as f64;
            band.top = top;
            band.cached = false;
            band.complete = false;
            let bh = (h as usize - i * ROWS).min(ROWS) as u32;
            band.reset(w, bh);
        }
    }

    // Anchor every band to the document. The very same floating-point coordinates
    // go into the rasterizer whether the view was reached by panning or a jump.
    pub fn reset(&mut self, request: &crate::build::Request) {
        let (w, h) = request.size;
        self.size = (w, h);
        self.paper = request.paper.to_rgba8().to_u8_array();
        self.complex.clear();
        let viewport = Rect::new(0., 0., w.into(), h.into());
        // When paper is the clear color, a simple page paints the gap itself.
        // A complex page leaves those bands empty for the full renderer.
        let paper = match request.visible.as_slice() {
            [(i, sheet)] if sheet.intersect(viewport).area() > viewport.area() / 2. => Some(*i),
            _ => None,
        };
        self.white = paper.is_some();
        let key = (w, request.zoom, request.origin.x, paper);
        let reusable = self.previous.replace(key) == Some(key);
        let mut old = std::mem::take(&mut self.bands);
        old.append(&mut self.spare_bands);
        let first = (-request.origin.y / ROWS as f64).floor() * ROWS as f64;
        let offset = (first + request.origin.y) as i32;
        for i in 0..(h as usize + offset.unsigned_abs() as usize).div_ceil(ROWS) {
            let at = first + (i * ROWS) as f64;
            let top = offset + (i * ROWS) as i32;
            let found = old
                .iter()
                .position(|b| reusable && b.complete && b.at == at);
            let mut band = if let Some(i) = found {
                old.swap_remove(i)
            } else {
                Band::default()
            };
            band.at = at;
            band.top = top;
            band.cached = found.is_some();
            band.complete = top >= 0 && top + ROWS as i32 <= h as i32;
            self.bands.push(band);
        }
        for band in &mut self.bands {
            if !band.cached {
                if let Some(mut spare) = old.pop() {
                    spare.at = band.at;
                    spare.top = band.top;
                    spare.complete = band.complete;
                    spare.cached = false;
                    *band = spare;
                }
                band.reset(w, ROWS as u32);
            }
        }
    }
}

pub(crate) struct Band {
    pub top: i32,
    at: f64,
    cached: bool,
    complete: bool,
    pub size: (u32, u32),
    pub runs: Vec<[u32; 4]>,
    pub storage: StripStorage,
    generator: StripGenerator,
    clips: ClipContext,
    mask: Vec<f32>,
    /// Per-band deduplicated alpha column base offset for each cached glyph ID.
    glyph_offsets: Vec<u32>,
    used_glyphs: Vec<u32>,
}

impl Default for Band {
    fn default() -> Self {
        Self {
            top: 0,
            at: 0.,
            cached: false,
            complete: false,
            generator: StripGenerator::new(1, 1, Level::new()),
            clips: ClipContext::new(),
            mask: Vec::new(),
            size: (1, 1),
            runs: Vec::new(),
            storage: StripStorage::default(),
            glyph_offsets: Vec::new(),
            used_glyphs: Vec::new(),
        }
    }
}

fn run_samples<'a>(alpha: &'a mut Vec<u8>, offset: &mut u32, width: u32) -> &'a mut [u8] {
    let len = width as usize * 4;
    if *offset == SOLID {
        *offset = (alpha.len() / 4) as u32;
        alpha.resize(alpha.len() + len, 255);
    }
    &mut alpha[*offset as usize * 4..][..len]
}

fn mask_sample(sample: &mut u8, coverage: &mut f32, opacity: f32) {
    if *coverage == 1. || *sample == 0 {
        return;
    }
    let a = f32::from(*sample) / 255. * opacity;
    *sample = (f32::from(*sample) * *coverage).round() as u8;
    *coverage *= (1. - a) / (1. - a * *coverage);
}

impl Band {
    pub fn reset(&mut self, w: u32, h: u32) {
        self.size = (w, h);
        self.runs.clear();
        self.storage.clear();
        self.generator.reset(w as u16, h as u16);
        for &id in &self.used_glyphs {
            if let Some(slot) = self.glyph_offsets.get_mut(id as usize) {
                *slot = u32::MAX;
            }
        }
        self.used_glyphs.clear();
    }

    // Clip the composited group once. Walk the draws from front to back,
    // folding the clip into source-over weights. With remaining coverage m
    // and source alpha a, this draw contributes ma. The layers behind it
    // must contribute m(1-a) after attenuation by (1-ma).
    fn clip(&mut self, start: usize, shape: &Draw<'_>, parent: Rect, shift: Affine, local: Affine) {
        if self.runs.len() == start {
            return;
        }
        if let Draw::Rect(r) = shape {
            if r.contains_rect(parent) {
                return;
            }
            if r.intersect(parent).is_zero_area() {
                self.runs.truncate(start);
                return;
            }
            self.clip_rect(
                start,
                shift.transform_rect_bbox(r.intersect(parent)),
                shift.transform_rect_bbox(parent),
            );
        } else if let Draw::Clip(path, rule) = shape {
            self.clips.reset();
            self.clips
                .push_clip_path(*path, &mut self.generator, *rule, local, None);
            self.clip_path(start);
        }
        let mut i = start;
        for j in start..self.runs.len() {
            if self.runs[j][1] != 0 {
                self.runs[i] = self.runs[j];
                i += 1;
            }
        }
        self.runs.truncate(i);
    }

    // Rectangular form bounds are common in charts. Crop a run by adjusting
    // its position and length. Only the four edges need a coverage history.
    fn clip_rect(&mut self, start: usize, r: Rect, parent: Rect) {
        let (w, h) = self.size;
        let mut mask_ready = false;
        let left = r.x0.floor() as u32;
        let right = r.x1.ceil() as u32;
        for [pos, width, offset, color] in self.runs[start..].iter_mut().rev() {
            let x = *pos & 65535;
            let y = *pos >> 16;
            let x0 = x.max(left);
            let x1 = (x + *width).min(right);
            if x0 >= x1 || y + 4 <= r.y0 as u32 || f64::from(y) >= r.y1 {
                *width = 0;
                continue;
            }
            *pos += x0 - x;
            *width = x1 - x0;
            *offset = offset.saturating_add(x0 - x);
            if f64::from(x0) >= r.x0
                && f64::from(x1) <= r.x1
                && f64::from(y) >= r.y0
                && f64::from(y + 4) <= r.y1
            {
                continue;
            }
            if !mask_ready {
                self.mask.clear();
                self.mask.resize((2 * (w + h)) as usize, -1.);
                mask_ready = true;
            }
            let samples = run_samples(&mut self.storage.alphas, offset, *width);
            let opacity = (*color >> 24) as f32 / 255.;
            for (x, column) in (x0..x1).zip(samples.as_chunks_mut::<4>().0) {
                let dx = (r.x1.min(f64::from(x + 1)) - r.x0.max(f64::from(x))).max(0.);
                for (y, sample) in (y..y + 4).zip(column) {
                    let dy = (r.y1.min(f64::from(y + 1)) - r.y0.max(f64::from(y))).max(0.);
                    if dy == 0. {
                        *sample = 0;
                        continue;
                    }
                    let slot = if dx < 1. {
                        2 * y + u32::from(x != left)
                    } else if dy < 1. {
                        2 * h + 2 * x + u32::from(y != r.y0 as u32)
                    } else {
                        continue;
                    };
                    let m = &mut self.mask[slot as usize];
                    if *m < 0. {
                        // The parent will apply its share at its own pop.
                        // Account for shared fractional edges exactly once.
                        let pixel = Rect::new(x.into(), y.into(), (x + 1).into(), (y + 1).into());
                        let available = parent.intersect(pixel).area();
                        *m = (dx * dy / available).min(1.) as f32;
                    }
                    mask_sample(sample, m, opacity);
                }
            }
        }
    }

    fn clip_path(&mut self, start: usize) {
        let clip = self.clips.get().unwrap().path;
        if clip.strips.is_empty() || clip.bbox.is_empty() {
            self.runs.truncate(start);
            return;
        }
        let (w, h) = self.size;
        let cx0 = u32::from(clip.bbox.x0 & !3).min(w);
        let cx1 = u32::from(clip.bbox.x1).min(w);
        let cy0 = u32::from(clip.bbox.y0 & !3).min(h);
        let cy1 = u32::from(clip.bbox.y1.next_multiple_of(4)).min(h);
        if cx0 >= cx1 || cy0 >= cy1 {
            self.runs.truncate(start);
            return;
        }

        // Fast-reject if no runs in this clip group overlap the clip's bbox.
        let any_overlap = self.runs[start..].iter().any(|&[xy, width, _, _]| {
            let x = xy & 65535;
            let y = xy >> 16;
            x < cx1 && x + width > cx0 && y >= cy0 && y < cy1
        });
        if !any_overlap {
            self.runs.truncate(start);
            return;
        }

        let bw = (cx1 - cx0) as usize;
        let bh_strips = (cy1 - cy0).div_ceil(4) as usize;
        let stride = bw * 4;
        let mask = &mut self.mask;
        mask.clear();
        mask.resize(bh_strips * stride, 0.);
        let pos = |x: u32, y: u32| ((y - cy0) as usize >> 2) * stride + (x - cx0) as usize * 4;
        let tile_bounds = RectU16::new(
            (cx0 / 4) as u16,
            (cy0 / 4) as u16,
            cx1.div_ceil(4) as u16,
            cy1.div_ceil(4) as u16,
        );
        visit_strip_fill_segments(
            clip.strips,
            tile_bounds,
            mask,
            |mask, s| {
                let raw_x0 = u32::from(s.x0());
                let x0 = raw_x0.max(cx0);
                let x1 = u32::from(s.x1()).min(cx1);
                let y = u32::from(s.y());
                if x0 >= x1 || y < cy0 || y >= cy1 {
                    return;
                }
                let dst = &mut mask[pos(x0, y)..pos(x1, y)];
                let skip = (x0 - raw_x0) as usize * 4;
                let alpha = &clip.alphas[s.alpha_idx as usize + skip..][..dst.len()];
                for (v, &a) in dst.iter_mut().zip(alpha) {
                    *v = f32::from(a) * (1.0 / 255.0);
                }
            },
            |mask, s| {
                let x0 = u32::from(s.x0()).max(cx0);
                let x1 = u32::from(s.x1()).min(cx1);
                let y = u32::from(s.y());
                if x0 >= x1 || y < cy0 || y >= cy1 {
                    return;
                }
                mask[pos(x0, y)..pos(x1, y)].fill(1.);
            },
        );

        let alpha = &mut self.storage.alphas;
        for [xy, width, offset, color] in self.runs[start..].iter_mut().rev() {
            let x = *xy & 65535;
            let y = *xy >> 16;
            let x0 = x.max(cx0);
            let x1 = (x + *width).min(cx1);
            if x0 >= x1 || y < cy0 || y >= cy1 {
                *width = 0;
                continue;
            }
            *xy = x0 | (y << 16);
            *width = x1 - x0;
            *offset = offset.saturating_add(x0 - x);
            let at = pos(x0, y);
            let m = &mut mask[at..at + *width as usize * 4];
            let mut all_one = true;
            let mut all_zero = true;
            for &v in m.iter() {
                all_one &= v == 1.;
                all_zero &= v == 0.;
                if !all_one && !all_zero {
                    break;
                }
            }
            if all_one {
                continue;
            }
            if all_zero {
                *width = 0;
                continue;
            }
            let opacity = (*color >> 24) as f32 * (1.0 / 255.0);
            for (sample, coverage) in run_samples(alpha, offset, *width).iter_mut().zip(m) {
                mask_sample(sample, coverage, opacity);
            }
        }
    }

    fn emit(&mut self, color: Color) {
        let rgba = u32::from_le_bytes(color.to_rgba8().to_u8_array());
        let (w, h) = self.size;
        let bounds = RectU16::new(0, 0, w.div_ceil(4) as u16, h.div_ceil(4) as u16);
        visit_strip_fill_segments(
            &self.storage.strips,
            bounds,
            &mut self.runs,
            |runs, s| {
                runs.push([
                    u32::from(s.x0()) | (u32::from(s.y()) << 16),
                    u32::from(s.x1() - s.x0()),
                    s.alpha_idx / 4,
                    rgba,
                ])
            },
            |runs, s| {
                runs.push([
                    u32::from(s.x0()) | (u32::from(s.y()) << 16),
                    u32::from(s.x1() - s.x0()),
                    SOLID,
                    rgba,
                ])
            },
        );
    }
}

struct Outline {
    path: BezPath,
    snap: bool,
    bounds: Rect,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct BaseGlyphKey {
    glyph_key: u128,
    ppem_bits: u32,
    linear: [u64; 4],
    sub_x: u8,
    sub_y: u8,
    sub_y_steps: u8,
}

struct CachedRun {
    dx: i32,
    /// Always a multiple of 4 pixels.
    dy: i32,
    width: u16,
    /// Column index into `CachedGlyph::alphas`, or `SOLID`.
    alpha_col: u32,
}

struct CachedGlyph {
    runs: Vec<CachedRun>,
    alphas: Vec<u8>,
    min_dx: i32,
    max_dx_end: i32,
    min_dy: i32,
    max_dy_end: i32,
}

impl CachedGlyph {
    fn empty() -> Self {
        Self {
            runs: Vec::new(),
            alphas: Vec::new(),
            min_dx: 0,
            max_dx_end: 0,
            min_dy: 0,
            max_dy_end: 0,
        }
    }

    fn from_runs(runs: Vec<CachedRun>, alphas: Vec<u8>) -> Self {
        let mut min_dx = i32::MAX;
        let mut max_dx_end = i32::MIN;
        let mut min_dy = i32::MAX;
        let mut max_dy_end = i32::MIN;
        for r in &runs {
            min_dx = min_dx.min(r.dx);
            max_dx_end = max_dx_end.max(r.dx + i32::from(r.width));
            min_dy = min_dy.min(r.dy);
            max_dy_end = max_dy_end.max(r.dy + 4);
        }
        Self {
            runs,
            alphas,
            min_dx,
            max_dx_end,
            min_dy,
            max_dy_end,
        }
    }

    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.runs.capacity() * std::mem::size_of::<CachedRun>()
            + self.alphas.capacity()
    }
}

struct BaseGlyph {
    dx: i32,
    /// Always a multiple of 4 pixels.
    dy: i32,
    width: u16,
    rows: u16,
    /// Row-major (`rows * width`) packed 4-pixel vertical alpha columns
    /// (little-endian `[row0, row1, row2, row3]`).
    grid: Vec<u32>,
    /// Cached `glyph_table` indices for `y_phase` 0..4 (`u32::MAX` = not built).
    phases: [u32; 4],
}

impl BaseGlyph {
    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.grid.capacity() * std::mem::size_of::<u32>()
    }
}

fn rasterize_base(
    outline: &Outline,
    key: BaseGlyphKey,
    generator: &mut StripGenerator,
    storage: &mut StripStorage,
) -> (BaseGlyph, CachedGlyph) {
    let [a, b, c, d] = key.linear.map(f64::from_bits);
    let local_affine = Affine::new([
        a,
        b,
        c,
        d,
        f64::from(key.sub_x) / SUBPIXEL_X,
        f64::from(key.sub_y) / f64::from(key.sub_y_steps),
    ]);
    let lbox = local_affine.transform_rect_bbox(outline.bounds);
    let shift_x = -(lbox.x0.floor() as i32);
    let shift_y = -(lbox.y0.floor() as i32).div_euclid(4) * 4;
    let canvas_w = ((lbox.x1 + f64::from(shift_x)).ceil() as i32).clamp(4, 256) as u16;
    let canvas_h =
        (((lbox.y1 + f64::from(shift_y)).ceil() as i32).clamp(4, 256) as u16).next_multiple_of(4);

    generator.reset(canvas_w, canvas_h);
    storage.clear();
    generator.generate_filled_path(
        &outline.path,
        Fill::NonZero,
        Affine::translate((f64::from(shift_x), f64::from(shift_y))) * local_affine,
        None,
        storage,
        None,
    );

    let mut runs = Vec::new();
    let mut alphas = Vec::new();
    let tile_bounds = RectU16::new(0, 0, canvas_w.div_ceil(4), canvas_h.div_ceil(4));
    let src_alphas = &storage.alphas;

    visit_strip_fill_segments(
        &storage.strips,
        tile_bounds,
        &mut (&mut runs, &mut alphas),
        |(runs, alphas), s| {
            let width = s.x1() - s.x0();
            if width == 0 {
                return;
            }
            let dx = i32::from(s.x0()) - shift_x;
            let dy = i32::from(s.y()) - shift_y;
            let alpha_col = (alphas.len() / 4) as u32;
            let start = s.alpha_idx as usize;
            let len = usize::from(width) * 4;
            alphas.extend_from_slice(&src_alphas[start..start + len]);
            runs.push(CachedRun {
                dx,
                dy,
                width,
                alpha_col,
            });
        },
        |(runs, _), s| {
            let width = s.x1() - s.x0();
            if width == 0 {
                return;
            }
            let dx = i32::from(s.x0()) - shift_x;
            let dy = i32::from(s.y()) - shift_y;
            runs.push(CachedRun {
                dx,
                dy,
                width,
                alpha_col: SOLID,
            });
        },
    );

    if runs.is_empty() {
        return (
            BaseGlyph {
                dx: 0,
                dy: 0,
                width: 0,
                rows: 0,
                grid: Vec::new(),
                phases: [u32::MAX; 4],
            },
            CachedGlyph::empty(),
        );
    }

    let phase0 = CachedGlyph::from_runs(runs, alphas);
    let bw = (phase0.max_dx_end - phase0.min_dx) as usize;
    let bh_rows = ((phase0.max_dy_end - phase0.min_dy) / 4) as usize;
    let mut grid = vec![0u32; bh_rows * bw];
    for r in &phase0.runs {
        let row = ((r.dy - phase0.min_dy) / 4) as usize;
        let col0 = (r.dx - phase0.min_dx) as usize;
        let dst = &mut grid[row * bw + col0..row * bw + col0 + usize::from(r.width)];
        if r.alpha_col == SOLID {
            dst.fill(u32::MAX);
        } else {
            let src = &phase0.alphas[r.alpha_col as usize * 4..][..usize::from(r.width) * 4];
            for (d, bytes) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
                *d = u32::from_le_bytes(*bytes);
            }
        }
    }

    let base = BaseGlyph {
        dx: phase0.min_dx,
        dy: phase0.min_dy,
        width: bw as u16,
        rows: bh_rows as u16,
        grid,
        phases: [u32::MAX; 4],
    };
    (base, phase0)
}

/// Shift a `y_phase == 0` base glyph down by `y_phase` (1..=3) integer pixels
/// using one bitwise shift-or per 4-pixel column, preserving 4px strip alignment.
fn shift_phase(base: &BaseGlyph, y_phase: u8) -> CachedGlyph {
    if base.width == 0 || base.rows == 0 {
        return CachedGlyph::empty();
    }
    let w = usize::from(base.width);
    let rows = usize::from(base.rows);
    let out_rows = rows + 1;
    let sh_up = u32::from(y_phase) * 8;
    let sh_dn = 32 - sh_up;
    let mut runs = Vec::with_capacity(out_rows * 2);
    let mut alphas = Vec::with_capacity(out_rows * w * 4);
    let mut row_buf = [0u32; 256];

    for r in 0..out_rows {
        let cur_row = (r < rows).then(|| &base.grid[r * w..(r + 1) * w]);
        let prev_row = (r > 0).then(|| &base.grid[(r - 1) * w..r * w]);
        let mut first = w;
        let mut last = 0usize;
        for c in 0..w {
            let cur = cur_row.map_or(0, |s| s[c]);
            let prev = prev_row.map_or(0, |s| s[c]);
            let v = (cur << sh_up) | (prev >> sh_dn);
            row_buf[c] = v;
            if v != 0 {
                if first == w {
                    first = c;
                }
                last = c + 1;
            }
        }
        if first >= last {
            continue;
        }
        let dy = base.dy + (r as i32) * 4;
        let mut c = first;
        while c < last {
            while c < last && row_buf[c] == 0 {
                c += 1;
            }
            if c >= last {
                break;
            }
            if row_buf[c] == u32::MAX {
                let start = c;
                while c < last && row_buf[c] == u32::MAX {
                    c += 1;
                }
                if c - start >= 4 {
                    runs.push(CachedRun {
                        dx: base.dx + start as i32,
                        dy,
                        width: (c - start) as u16,
                        alpha_col: SOLID,
                    });
                    continue;
                }
                c = start;
            }
            let start = c;
            while c < last {
                if row_buf[c] == 0 {
                    let mut z = c;
                    while z < last && row_buf[z] == 0 {
                        z += 1;
                    }
                    if z - c >= 4 || z == last {
                        break;
                    }
                    c = z;
                    continue;
                }
                if row_buf[c] == u32::MAX {
                    let mut s = c;
                    while s < last && row_buf[s] == u32::MAX {
                        s += 1;
                    }
                    if s - c >= 4 {
                        break;
                    }
                    c = s;
                    continue;
                }
                c += 1;
            }
            let len = c - start;
            let alpha_col = (alphas.len() / 4) as u32;
            for &v in &row_buf[start..c] {
                alphas.extend_from_slice(&v.to_le_bytes());
            }
            runs.push(CachedRun {
                dx: base.dx + start as i32,
                dy,
                width: len as u16,
                alpha_col,
            });
        }
    }
    CachedGlyph::from_runs(runs, alphas)
}

/// Document-wide glyph outline and analytic strip cache shared across all
/// simple pages so turning pages or taking consecutive snapshots reuses
/// already-fitted and already-rasterized glyphs.
pub(crate) struct GlyphCache {
    hinting: HintingCache,
    unhinted: FxHashMap<u128, Outline>,
    hinted: FxHashMap<(u128, u32), Option<Outline>>,
    base_map: FxHashMap<BaseGlyphKey, u32>,
    base_table: Vec<BaseGlyph>,
    glyph_table: Vec<CachedGlyph>,
    raster_bytes: usize,
    /// Incremented whenever any outline map is cleared so `Rasterizer`s
    /// never skip re-populating outlines after eviction.
    generation: u64,
}

impl Default for GlyphCache {
    fn default() -> Self {
        Self {
            hinting: HintingCache::new(),
            unhinted: FxHashMap::default(),
            hinted: FxHashMap::default(),
            base_map: FxHashMap::default(),
            base_table: Vec::new(),
            glyph_table: Vec::new(),
            raster_bytes: 0,
            generation: next_glyph_gen(),
        }
    }
}

impl GlyphCache {
    fn clear_rasters(&mut self) {
        self.base_map.clear();
        self.base_table.clear();
        self.glyph_table.clear();
        self.raster_bytes = 0;
    }

    pub(crate) fn clear(&mut self) {
        self.hinting = HintingCache::new();
        self.unhinted.clear();
        self.hinted.clear();
        self.clear_rasters();
        self.generation = next_glyph_gen();
    }
    fn ensure_outline(&mut self, page: &Page, index: usize, ppem_bits: u32) {
        let gkey = page.glyph_keys[index];
        if ppem_bits != 0 {
            let hinted_exists = self
                .hinted
                .entry((gkey, ppem_bits))
                .or_insert_with(|| {
                    let glyph = &page.glyphs[index];
                    let ppem = f32::from_bits(ppem_bits);
                    glyph.hinted_outline(ppem, &self.hinting).map(|path| {
                        let bounds = path.bounding_box();
                        Outline {
                            path,
                            bounds,
                            snap: true,
                        }
                    })
                })
                .is_some();
            if hinted_exists {
                return;
            }
        }
        self.unhinted.entry(gkey).or_insert_with(|| {
            let path = page.glyphs[index].outline();
            let bounds = path.bounding_box();
            Outline {
                path,
                bounds,
                snap: false,
            }
        });
    }

    fn get_outline(&self, gkey: u128, ppem_bits: u32) -> &Outline {
        if ppem_bits != 0
            && let Some(Some(o)) = self.hinted.get(&(gkey, ppem_bits))
        {
            return o;
        }
        &self.unhinted[&gkey]
    }
}

#[derive(Default)]
pub(crate) struct Rasterizer {
    fitted_zoom: f64,
    fitted_generation: u64,
}

enum Draw<'a> {
    CachedGlyph {
        glyph_id: u32,
        ix: i32,
        iy_tile: i32,
        color: u32,
    },
    PendingGlyph {
        base_id: u32,
        y_phase: u8,
        ix: i32,
        iy_tile: i32,
        color: u32,
    },
    Glyph {
        glyph_key: u128,
        ppem_bits: u32,
        transform: Affine,
        color: Color,
        bounds: Rect,
    },
    Path(&'a crate::build::Path, Rect, Option<Box<Stroke>>),
    Clip(&'a BezPath, Fill),
    Rect(Rect),
    Pop,
}

fn ppem_bits(horizontal: bool, transform: Affine, zoom: f64) -> u32 {
    let [_, b, _, d, _, _] = transform.as_coeffs();
    let size = d.abs() * UNITS_PER_EM * zoom;
    let ppem = if horizontal && b == 0. && HINTED_SIZES.contains(&size) {
        size as f32
    } else {
        0.
    };
    ppem.to_bits()
}

impl Rasterizer {
    #[cfg(not(target_arch = "wasm32"))]
    pub fn fit(&mut self, page: &Page, glyphs: &mut GlyphCache, zoom: f64) {
        self.fit_with_hinting(page, glyphs, zoom, true);
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn fit_with_hinting(
        &mut self,
        page: &Page,
        glyphs: &mut GlyphCache,
        zoom: f64,
        hint: bool,
    ) {
        let _ = self.fit_with_hinting_cancellable(page, glyphs, zoom, hint, None);
    }

    pub fn fit_with_hinting_cancellable(
        &mut self,
        page: &Page,
        glyphs: &mut GlyphCache,
        zoom: f64,
        hint: bool,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> bool {
        let is_cancelled = || cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed));
        if is_cancelled() {
            return false;
        }
        let key_zoom = if hint { zoom } else { -zoom };
        if key_zoom == self.fitted_zoom && self.fitted_generation == glyphs.generation {
            return true;
        }
        if glyphs.hinted.len() > MAX_HINTED_OUTLINES {
            glyphs.hinted.clear();
            glyphs.hinting = HintingCache::new();
            glyphs.generation = next_glyph_gen();
        }
        if glyphs.unhinted.len() > MAX_UNHINTED_OUTLINES {
            glyphs.unhinted.clear();
            glyphs.generation = next_glyph_gen();
        }
        if glyphs.base_table.len() > MAX_CACHED_BASES
            || glyphs.raster_bytes >= MAX_GLYPH_RASTER_BYTES * 3 / 4
        {
            glyphs.clear_rasters();
        }
        for (i, op) in page.ops.iter().enumerate() {
            if i & 255 == 0 && is_cancelled() {
                self.fitted_zoom = 0.0;
                return false;
            }
            if let Op::Glyph {
                index,
                transform,
                horizontal,
                ..
            } = op
            {
                let pb = if hint {
                    ppem_bits(*horizontal, *transform, zoom)
                } else {
                    0
                };
                glyphs.ensure_outline(page, *index, pb);
            }
        }
        self.fitted_zoom = key_zoom;
        self.fitted_generation = glyphs.generation;
        true
    }

    pub fn page(
        &mut self,
        out: &mut Coverage,
        page: &Page,
        glyphs: &mut GlyphCache,
        paper: Rect,
        zoom: f64,
    ) {
        let _ = self.page_with_hinting_cancellable(out, page, glyphs, paper, zoom, true, None);
    }

    /// Rasterizes `page` into `out`, aborting promptly and returning `false`
    /// if `cancel` is set. Caches remain consistent after cancellation.
    #[allow(clippy::too_many_arguments)]
    pub fn page_with_hinting_cancellable(
        &mut self,
        out: &mut Coverage,
        page: &Page,
        glyphs: &mut GlyphCache,
        paper: Rect,
        zoom: f64,
        hint: bool,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> bool {
        let is_cancelled = || cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed));
        if is_cancelled() {
            return false;
        }
        let (w, _h) = out.size;
        let onto = Affine::translate(paper.origin().to_vec2()) * Affine::scale(zoom);
        let white = out.white;
        let [r, g, b, _] = out.paper;
        let needs_drawing = |band: &Band| {
            !band.cached
                && (white
                    || (paper.y1 > f64::from(band.top)
                        && paper.y0 < f64::from(band.top) + ROWS as f64))
        };

        let mut dirty_count = 0usize;
        let mut dirty_y0 = f64::INFINITY;
        let mut dirty_y1 = f64::NEG_INFINITY;
        for band in &out.bands {
            if needs_drawing(band) {
                dirty_count += 1;
                dirty_y0 = dirty_y0.min(f64::from(band.top));
                dirty_y1 = dirty_y1.max(f64::from(band.top) + ROWS as f64);
            }
        }
        if dirty_count == 0 {
            return true;
        }
        let dirty_viewport = Rect::new(0., dirty_y0, w.into(), dirty_y1);
        let band_y_mod4 = out.bands.first().map_or(0, |b| b.top.rem_euclid(4));
        let sub_y_steps: u8 = if hint { 4 } else { 2 };
        let sub_y_f = f64::from(sub_y_steps);

        if !self.fit_with_hinting_cancellable(page, glyphs, zoom, hint, cancel) {
            return false;
        }
        if glyphs.base_table.len() >= MAX_CACHED_BASES
            || glyphs.raster_bytes >= MAX_GLYPH_RASTER_BYTES
        {
            glyphs.clear_rasters();
        }
        let mut draws = Vec::with_capacity(page.ops.len().min(4096));
        let mut clip_starts: Vec<usize> = Vec::new();
        let mut missing_keys: Vec<BaseGlyphKey> = Vec::new();
        let mut missing_map: FxHashMap<BaseGlyphKey, u32> = FxHashMap::default();
        let existing_bases = glyphs.base_table.len() as u32;
        let mut projected_bytes = glyphs.raster_bytes;
        let mut budget_hit = false;

        for op in &page.ops {
            match op {
                Op::Glyph {
                    index,
                    transform,
                    color,
                    rgba,
                    horizontal,
                } => {
                    let pb = if hint {
                        ppem_bits(*horizontal, *transform, zoom)
                    } else {
                        0
                    };
                    let gkey = page.glyph_keys[*index];
                    let outline = glyphs.get_outline(gkey, pb);
                    let [a, b, c, d, e, f] = (onto * *transform).as_coeffs();
                    let baseline = if hint && outline.snap {
                        (transform.as_coeffs()[5] * zoom).round() + paper.y0
                    } else {
                        f
                    };
                    let glyph_transform = Affine::new([a, b, c, d, e, baseline]);
                    let bounds = glyph_transform.transform_rect_bbox(outline.bounds);
                    if bounds
                        .inflate(0.5, 0.5)
                        .intersect(dirty_viewport)
                        .is_zero_area()
                    {
                        continue;
                    }
                    if bounds.width() <= MAX_CACHED_GLYPH && bounds.height() <= MAX_CACHED_GLYPH {
                        let sx_steps = (e * SUBPIXEL_X).round() as i64;
                        let ix = sx_steps.div_euclid(SUBPIXEL_X as i64) as i32;
                        let sub_x = sx_steps.rem_euclid(SUBPIXEL_X as i64) as u8;
                        let rel_f = baseline - f64::from(band_y_mod4);
                        let sy_steps = (rel_f * sub_y_f).round() as i64;
                        let iy = sy_steps.div_euclid(i64::from(sub_y_steps)) as i32;
                        let sub_y = sy_steps.rem_euclid(i64::from(sub_y_steps)) as u8;
                        let qe = sx_steps as f64 / SUBPIXEL_X;
                        let qf = sy_steps as f64 / sub_y_f + f64::from(band_y_mod4);
                        let qbounds = Rect::new(
                            bounds.x0 + (qe - e),
                            bounds.y0 + (qf - baseline),
                            bounds.x1 + (qe - e),
                            bounds.y1 + (qf - baseline),
                        );
                        if qbounds
                            .inflate(1e-4, 1e-4)
                            .intersect(dirty_viewport)
                            .is_zero_area()
                        {
                            continue;
                        }
                        let iy_tile = iy.div_euclid(4) * 4;
                        let y_phase = iy.rem_euclid(4) as u8;
                        let base_key = BaseGlyphKey {
                            glyph_key: gkey,
                            ppem_bits: pb,
                            linear: [a.to_bits(), b.to_bits(), c.to_bits(), d.to_bits()],
                            sub_x,
                            sub_y,
                            sub_y_steps,
                        };
                        if let Some(&base_id) = glyphs.base_map.get(&base_key) {
                            let base = &glyphs.base_table[base_id as usize];
                            let phase_id = base.phases[y_phase as usize];
                            if phase_id != u32::MAX {
                                draws.push(Draw::CachedGlyph {
                                    glyph_id: phase_id,
                                    ix,
                                    iy_tile,
                                    color: *rgba,
                                });
                            } else {
                                let est = base.grid.len() * 4 + 256;
                                if projected_bytes + est <= MAX_GLYPH_RASTER_BYTES {
                                    projected_bytes += est;
                                    draws.push(Draw::PendingGlyph {
                                        base_id,
                                        y_phase,
                                        ix,
                                        iy_tile,
                                        color: *rgba,
                                    });
                                } else {
                                    budget_hit = true;
                                    draws.push(Draw::Glyph {
                                        glyph_key: gkey,
                                        ppem_bits: pb,
                                        transform: glyph_transform,
                                        color: *color,
                                        bounds,
                                    });
                                }
                            }
                        } else if let Some(&base_id) = missing_map.get(&base_key) {
                            let est = if y_phase == 0 {
                                0
                            } else {
                                (bounds.width().ceil() as usize + 4)
                                    * (bounds.height().ceil() as usize + 4)
                                    + 256
                            };
                            if projected_bytes + est <= MAX_GLYPH_RASTER_BYTES {
                                projected_bytes += est;
                                draws.push(Draw::PendingGlyph {
                                    base_id,
                                    y_phase,
                                    ix,
                                    iy_tile,
                                    color: *rgba,
                                });
                            } else {
                                budget_hit = true;
                                draws.push(Draw::Glyph {
                                    glyph_key: gkey,
                                    ppem_bits: pb,
                                    transform: glyph_transform,
                                    color: *color,
                                    bounds,
                                });
                            }
                        } else {
                            let cells = (bounds.width().ceil() as usize + 4)
                                * (bounds.height().ceil() as usize + 4);
                            let est = cells * 2 + if y_phase == 0 { 512 } else { cells + 768 };
                            if (existing_bases as usize + missing_keys.len()) < MAX_CACHED_BASES
                                && projected_bytes + est <= MAX_GLYPH_RASTER_BYTES
                            {
                                let base_id = existing_bases + missing_keys.len() as u32;
                                missing_map.insert(base_key, base_id);
                                missing_keys.push(base_key);
                                projected_bytes += est;
                                draws.push(Draw::PendingGlyph {
                                    base_id,
                                    y_phase,
                                    ix,
                                    iy_tile,
                                    color: *rgba,
                                });
                            } else {
                                budget_hit = true;
                                draws.push(Draw::Glyph {
                                    glyph_key: gkey,
                                    ppem_bits: pb,
                                    transform: glyph_transform,
                                    color: *color,
                                    bounds,
                                });
                            }
                        }
                    } else {
                        if bounds.intersect(dirty_viewport).is_zero_area() {
                            continue;
                        }
                        draws.push(Draw::Glyph {
                            glyph_key: gkey,
                            ppem_bits: pb,
                            transform: glyph_transform,
                            color: *color,
                            bounds,
                        });
                    }
                }
                Op::Path(p) => {
                    let transform = onto * p.transform;
                    let mut bounds = transform.transform_rect_bbox(p.bbox);
                    let pen = if let DrawMode::Stroke(s) | DrawMode::FillAndStroke(_, s) = &p.mode {
                        let min_w = if hint || p.listed {
                            MIN_PATH_STROKE
                        } else if s.line_width == 0.0 {
                            1.0
                        } else {
                            0.0
                        };
                        let pen = device::stroke(s, p.transform, min_w, zoom);
                        let reach = pen.width
                            * pen.miter_limit.max(2.)
                            * transform.as_coeffs()[..4]
                                .iter()
                                .map(|f| f.abs())
                                .sum::<f64>();
                        bounds = bounds.inflate(reach, reach);
                        Some(Box::new(pen))
                    } else {
                        None
                    };
                    if bounds.intersect(dirty_viewport).is_zero_area() {
                        continue;
                    }
                    draws.push(Draw::Path(p, bounds, pen));
                }
                Op::Clip(p, f) => {
                    clip_starts.push(draws.len());
                    draws.push(Draw::Clip(p, *f));
                }
                Op::Rect(r) => {
                    clip_starts.push(draws.len());
                    draws.push(Draw::Rect(onto.transform_rect_bbox(*r)));
                }
                Op::Pop => {
                    if let Some(start) = clip_starts.pop() {
                        if draws.len() == start + 1 {
                            draws.pop();
                        } else {
                            draws.push(Draw::Pop);
                        }
                    } else {
                        draws.push(Draw::Pop);
                    }
                }
            }
        }

        // Rasterize all missing base glyphs in parallel (at most 1 per (glyph, sub_x, sub_y)).
        if is_cancelled() {
            return false;
        }
        if !missing_keys.is_empty() {
            let hinted_ref = &glyphs.hinted;
            let unhinted_ref = &glyphs.unhinted;
            let lookup = |k: &BaseGlyphKey| -> &Outline {
                if k.ppem_bits != 0
                    && let Some(Some(o)) = hinted_ref.get(&(k.glyph_key, k.ppem_bits))
                {
                    return o;
                }
                &unhinted_ref[&k.glyph_key]
            };

            let built: Vec<(BaseGlyph, CachedGlyph)> = {
                #[cfg(not(target_arch = "wasm32"))]
                if missing_keys.len() >= 16
                    && let Some(pool) = POOL.as_ref()
                {
                    pool.install(|| {
                        missing_keys
                            .par_iter()
                            .map_init(
                                || {
                                    (
                                        StripGenerator::new(16, 16, Level::new()),
                                        StripStorage::default(),
                                    )
                                },
                                |(generator, storage), &k| {
                                    rasterize_base(lookup(&k), k, generator, storage)
                                },
                            )
                            .collect()
                    })
                } else {
                    let mut generator = StripGenerator::new(16, 16, Level::new());
                    let mut storage = StripStorage::default();
                    missing_keys
                        .iter()
                        .map(|&k| rasterize_base(lookup(&k), k, &mut generator, &mut storage))
                        .collect()
                }
                #[cfg(target_arch = "wasm32")]
                {
                    let mut generator = StripGenerator::new(16, 16, Level::new());
                    let mut storage = StripStorage::default();
                    missing_keys
                        .iter()
                        .map(|&k| rasterize_base(lookup(&k), k, &mut generator, &mut storage))
                        .collect()
                }
            };

            for (key, (mut base, phase0)) in missing_keys.into_iter().zip(built) {
                glyphs.raster_bytes += base.bytes() + phase0.bytes();
                let phase0_id = glyphs.glyph_table.len() as u32;
                glyphs.glyph_table.push(phase0);
                base.phases[0] = phase0_id;
                let base_id = glyphs.base_table.len() as u32;
                glyphs.base_table.push(base);
                glyphs.base_map.insert(key, base_id);
            }
        }

        // Resolve any PendingGlyph draws by deriving shifted y_phase variants (15-50ns each).
        for draw in &mut draws {
            if let Draw::PendingGlyph {
                base_id,
                y_phase,
                ix,
                iy_tile,
                color,
            } = *draw
            {
                let base = &mut glyphs.base_table[base_id as usize];
                let mut glyph_id = base.phases[y_phase as usize];
                if glyph_id == u32::MAX {
                    let shifted = shift_phase(base, y_phase);
                    glyphs.raster_bytes += shifted.bytes();
                    glyph_id = glyphs.glyph_table.len() as u32;
                    glyphs.glyph_table.push(shifted);
                    base.phases[y_phase as usize] = glyph_id;
                }
                *draw = Draw::CachedGlyph {
                    glyph_id,
                    ix,
                    iy_tile,
                    color,
                };
            }
        }

        let glyph_table = &glyphs.glyph_table;
        let hinted_map = &glyphs.hinted;
        let unhinted_map = &glyphs.unhinted;
        let glyph_table_len = glyph_table.len();
        let w_i32 = w as i32;

        let draw_band = |band: &mut Band| {
            if !needs_drawing(band) || is_cancelled() {
                return;
            }
            for &id in &band.used_glyphs {
                if let Some(slot) = band.glyph_offsets.get_mut(id as usize) {
                    *slot = u32::MAX;
                }
            }
            band.used_glyphs.clear();
            if band.glyph_offsets.len() < glyph_table_len {
                band.glyph_offsets.resize(glyph_table_len, u32::MAX);
            }
            let y = f64::from(band.top);
            let h_i32 = band.size.1 as i32;
            let bottom = y + f64::from(band.size.1);
            let band_tile_y = band.top - band_y_mod4;

            let shift = Affine::translate((0., -y));
            let local = shift * onto;
            let sheet = shift.transform_rect_bbox(paper);

            if white {
                // Clear to the paper and shade just the exposed margins.
                let rect = Rect::new(0., 0., f64::from(w), f64::from(band.size.1));
                if !sheet.contains_rect(rect) {
                    let cutout = rect.path_elements(0.).chain(sheet.path_elements(0.));
                    band.generator.generate_filled_path(
                        cutout,
                        Fill::EvenOdd,
                        Affine::IDENTITY,
                        None,
                        &mut band.storage,
                        None,
                    );
                    band.emit(Color::from_rgb8(82, 82, 82));
                }
            } else {
                band.generator
                    .generate_filled_rect_fast(&sheet, &mut band.storage, None);
                band.emit(Color::from_rgb8(r, g, b));
            }
            let first = band.runs.len();
            let mut clips = Vec::new();
            let band_bounds = Rect::new(0., y, w.into(), bottom);
            let mut outer = band_bounds.intersect(paper);
            let mut crosses_sheet = false;
            for (op_idx, draw) in draws.iter().enumerate() {
                if op_idx & 255 == 0 && is_cancelled() {
                    return;
                }
                match draw {
                    Draw::Clip(..) | Draw::Rect(_) => {
                        clips.push((band.runs.len(), draw, outer));
                        if let Draw::Rect(rect) = *draw {
                            outer = outer.intersect(rect);
                        }
                    }
                    Draw::Pop => {
                        if let Some((start, shape, parent)) = clips.pop() {
                            outer = parent;
                            band.clip(start, shape, parent, shift, local);
                        }
                    }
                    &Draw::CachedGlyph {
                        glyph_id,
                        ix,
                        iy_tile,
                        color,
                    } => {
                        let g = &glyph_table[glyph_id as usize];
                        if g.runs.is_empty() {
                            continue;
                        }
                        let local_iy = iy_tile - band_tile_y;
                        let local_y0 = local_iy + g.min_dy;
                        let local_y1 = local_iy + g.max_dy_end;
                        if local_y1 <= 0 || local_y0 >= h_i32 {
                            continue;
                        }
                        let run_x0 = ix + g.min_dx;
                        let run_x1 = ix + g.max_dx_end;
                        let run_y0 = band.top + local_y0;
                        let run_y1 = band.top + local_y1;
                        let inside_paper = f64::from(run_x0) >= paper.x0
                            && f64::from(run_x1) <= paper.x1
                            && f64::from(run_y0) >= paper.y0
                            && f64::from(run_y1) <= paper.y1;
                        crosses_sheet |= !inside_paper;

                        if clips.is_empty() && inside_paper && run_x0 >= 0 && run_x1 <= w_i32 {
                            let base = if g.alphas.is_empty() {
                                0
                            } else {
                                let slot = &mut band.glyph_offsets[glyph_id as usize];
                                if *slot == u32::MAX {
                                    let off = (band.storage.alphas.len() / 4) as u32;
                                    band.storage.alphas.extend_from_slice(&g.alphas);
                                    *slot = off;
                                    band.used_glyphs.push(glyph_id);
                                }
                                *slot
                            };
                            for run in &g.runs {
                                let ry = local_iy + run.dy;
                                if ry < 0 || ry >= h_i32 {
                                    continue;
                                }
                                let rx = (ix + run.dx) as u32;
                                let offset = if run.alpha_col == SOLID {
                                    SOLID
                                } else {
                                    base + run.alpha_col
                                };
                                band.runs.push([
                                    rx | ((ry as u32) << 16),
                                    u32::from(run.width),
                                    offset,
                                    color,
                                ]);
                            }
                        } else {
                            for run in &g.runs {
                                let ry = local_iy + run.dy;
                                if ry < 0 || ry >= h_i32 {
                                    continue;
                                }
                                let raw_x = ix + run.dx;
                                let rx0 = raw_x.max(0);
                                let rx1 = (raw_x + i32::from(run.width)).min(w_i32);
                                if rx0 >= rx1 {
                                    continue;
                                }
                                let clipped_w = (rx1 - rx0) as u32;
                                let offset = if run.alpha_col == SOLID {
                                    SOLID
                                } else {
                                    let clip_left = (rx0 - raw_x) as usize;
                                    let off = (band.storage.alphas.len() / 4) as u32;
                                    let s = (run.alpha_col as usize + clip_left) * 4;
                                    band.storage.alphas.extend_from_slice(
                                        &g.alphas[s..s + clipped_w as usize * 4],
                                    );
                                    off
                                };
                                band.runs.push([
                                    (rx0 as u32) | ((ry as u32) << 16),
                                    clipped_w,
                                    offset,
                                    color,
                                ]);
                            }
                        }
                    }
                    Draw::PendingGlyph { .. } => unreachable!(),
                    &Draw::Glyph {
                        glyph_key,
                        ppem_bits,
                        transform,
                        color,
                        bounds,
                    } => {
                        if bounds.y1 <= y || bounds.y0 >= bottom {
                            continue;
                        }
                        crosses_sheet |= !paper.contains_rect(bounds);
                        let outline = if ppem_bits != 0
                            && let Some(Some(o)) = hinted_map.get(&(glyph_key, ppem_bits))
                        {
                            o
                        } else {
                            &unhinted_map[&glyph_key]
                        };
                        band.generator.generate_filled_path(
                            &outline.path,
                            Fill::NonZero,
                            shift * transform,
                            None,
                            &mut band.storage,
                            None,
                        );
                        band.emit(color);
                    }
                    Draw::Path(p, bounds, pen) => {
                        if bounds.y1 <= y || bounds.y0 >= bottom {
                            continue;
                        }
                        crosses_sheet |= !paper.contains_rect(*bounds);
                        let transform = local * p.transform;
                        if let DrawMode::Fill(rule) | DrawMode::FillAndStroke(rule, _) = &p.mode {
                            let [a, b, c, d, _, _] = transform.as_coeffs();
                            let axis_aligned = (b == 0.0 && c == 0.0) || (a == 0.0 && d == 0.0);
                            if let Some(rect) = p.rect
                                && axis_aligned
                            {
                                let r = transform.transform_rect_bbox(rect);
                                band.generator.generate_filled_rect_fast(
                                    &r,
                                    &mut band.storage,
                                    None,
                                );
                            } else {
                                band.generator.generate_filled_path(
                                    &p.path,
                                    device::fill_rule(*rule),
                                    transform,
                                    None,
                                    &mut band.storage,
                                    None,
                                );
                            }
                            band.emit(p.color);
                        }
                        if let Some(stroke) = pen.as_deref() {
                            band.generator.generate_stroked_path(
                                &p.path,
                                stroke,
                                transform,
                                None,
                                &mut band.storage,
                                None,
                            );
                            band.emit(p.color);
                        }
                    }
                }
            }
            for (start, shape, parent) in clips.into_iter().rev() {
                band.clip(start, shape, parent, shift, local);
            }
            if crosses_sheet
                && !sheet.contains_rect(Rect::new(0., 0., w.into(), f64::from(band.size.1)))
            {
                band.clip(first, &Draw::Rect(paper), band_bounds, shift, local);
            }
        };

        #[cfg(not(target_arch = "wasm32"))]
        if dirty_count > 1
            && let Some(pool) = POOL.as_ref()
        {
            pool.install(|| out.bands.par_iter_mut().for_each(draw_band));
        } else {
            out.bands.iter_mut().for_each(draw_band);
        }
        #[cfg(target_arch = "wasm32")]
        out.bands.iter_mut().for_each(draw_band);

        if budget_hit || glyphs.raster_bytes > MAX_GLYPH_RASTER_BYTES {
            glyphs.clear_rasters();
        }
        !is_cancelled()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::Drawing;
    use hayro_interpret::InterpreterCache;
    use hayro_interpret::hayro_syntax::Pdf;
    use std::sync::Arc;

    fn two_page_text_pdf() -> Pdf {
        let p0 = "BT /F 12 Tf 20 700 Td (ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789) Tj ET";
        let p1 = "BT /F 12 Tf 20 700 Td (abcdefghijklmnopqrstuvwxyz0123456789!@#$%^&*()) Tj ET";
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 400 800] /Resources << /Font << /F 5 0 R >> >> >>".into(),
            "<< /Type /Page /Parent 2 0 R /Contents 6 0 R >>".into(),
            "<< /Type /Page /Parent 2 0 R /Contents 7 0 R >>".into(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
            format!("<< /Length {} >>\nstream\n{p0}\nendstream", p0.len()),
            format!("<< /Length {} >>\nstream\n{p1}\nendstream", p1.len()),
        ];
        let mut pdf = "%PDF-1.7\n".to_string();
        let mut xref = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
        for (i, object) in objects.iter().enumerate() {
            xref.push_str(&format!("{:010} 00000 n \n", pdf.len()));
            pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", i + 1));
        }
        pdf.push_str(&format!(
            "{xref}trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
            objects.len() + 1,
            pdf.len()
        ));
        Pdf::new(Arc::new(pdf.into_bytes())).unwrap()
    }

    #[test]
    fn evicting_hinted_outlines_does_not_panic_on_revisit() {
        let pdf = two_page_text_pdf();
        let icache = InterpreterCache::new();
        let Drawing::Simple(mut p0) = crate::build::Page::read_content(
            &pdf,
            0,
            &icache,
            hayro_interpret::RenderContent::PAGE,
        ) else {
            panic!("expected simple page 0");
        };
        let Drawing::Simple(mut p1) = crate::build::Page::read_content(
            &pdf,
            1,
            &icache,
            hayro_interpret::RenderContent::PAGE,
        ) else {
            panic!("expected simple page 1");
        };
        let mut glyphs = GlyphCache::default();
        let mut cov = Coverage::default();
        let paper = Rect::new(0., 0., 400., 800.);

        // Fit page 0 with hinting at zoom 2.0: all horizontal glyphs land in
        // `glyphs.hinted` (not `glyphs.unhinted`). Then also insert ONLY the
        // first glyph into `glyphs.unhinted` so a buggy fast path that only
        // checks `page.glyph_keys.first()` would skip refitting after eviction.
        cov.reset_snapshot(400, 800, Color::WHITE);
        p0.1.page(&mut cov, &p0.0, &mut glyphs, paper, 2.0);
        assert!(cov.bands.iter().any(|b| !b.runs.is_empty()));
        glyphs.ensure_outline(&p0.0, 0, 0);
        assert!(glyphs.unhinted.contains_key(&p0.0.glyph_keys[0]));
        assert!(
            p0.0.glyph_keys
                .iter()
                .skip(1)
                .any(|k| !glyphs.unhinted.contains_key(k))
        );

        // Drive `glyphs.hinted` past MAX_HINTED_OUTLINES so eviction fires.
        for step in 0..130 {
            let z = 1.0 + step as f64 * 0.03;
            p1.1.fit_with_hinting(&p1.0, &mut glyphs, z, true);
        }
        assert!(glyphs.hinted.len() <= MAX_HINTED_OUTLINES);

        // Revisiting page 0 at its previously fitted zoom must re-populate any
        // evicted hinted outlines instead of panicking in `get_outline`.
        cov.reset_snapshot(400, 800, Color::WHITE);
        p0.1.page(&mut cov, &p0.0, &mut glyphs, paper, 2.0);
        assert!(cov.bands.iter().any(|b| !b.runs.is_empty()));
    }

    #[test]
    fn large_glyph_rasters_stay_within_byte_budget() {
        // Large ~110px glyphs rendered across many zoom levels must stay within
        // `MAX_GLYPH_RASTER_BYTES` instead of growing unboundedly.
        let mut content = String::from("0 g BT /F 96 Tf\n");
        let chars = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
        for (i, ch) in chars.chars().enumerate() {
            let x = 10.0 + (i % 10) as f64 * 80.0;
            let y = 700.0 - (i / 10) as f64 * 105.0 + (i as f64 * 0.37);
            content.push_str(&format!("1 0 0 1 {x:.2} {y:.2} Tm ({ch}) Tj\n"));
        }
        content.push_str("ET\n");
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 900 800] /Resources << /Font << /F 4 0 R >> >> >>".into(),
            "<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>".into(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ),
        ];
        let mut raw = "%PDF-1.7\n".to_string();
        let mut xref = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
        for (i, object) in objects.iter().enumerate() {
            xref.push_str(&format!("{:010} 00000 n \n", raw.len()));
            raw.push_str(&format!("{} 0 obj\n{object}\nendobj\n", i + 1));
        }
        raw.push_str(&format!(
            "{xref}trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
            objects.len() + 1,
            raw.len()
        ));
        let pdf = Pdf::new(Arc::new(raw.into_bytes())).unwrap();
        let icache = InterpreterCache::new();
        let Drawing::Simple(mut p0) = crate::build::Page::read_content(
            &pdf,
            0,
            &icache,
            hayro_interpret::RenderContent::PAGE,
        ) else {
            panic!("expected simple page");
        };
        let mut glyphs = GlyphCache::default();
        let mut cov = Coverage::default();

        for step in 0..40 {
            let zoom = 1.0 + step as f64 * 0.015;
            let paper = Rect::new(0., 0., 900. * zoom, 800. * zoom);
            cov.reset_snapshot(1024, 1024, Color::WHITE);
            p0.1.page(&mut cov, &p0.0, &mut glyphs, paper, zoom);
            let actual: usize = glyphs
                .base_table
                .iter()
                .map(BaseGlyph::bytes)
                .sum::<usize>()
                + glyphs
                    .glyph_table
                    .iter()
                    .map(CachedGlyph::bytes)
                    .sum::<usize>();
            assert_eq!(glyphs.raster_bytes, actual);
            assert!(
                glyphs.raster_bytes <= MAX_GLYPH_RASTER_BYTES,
                "raster_bytes={} exceeded budget {} at step {step}",
                glyphs.raster_bytes,
                MAX_GLYPH_RASTER_BYTES
            );
            assert!(cov.bands.iter().any(|b| !b.runs.is_empty()));
        }
    }
}
