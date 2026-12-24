//! Software rendering without a wgpu adapter.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::build::{Drawing, Page as BuiltPage};
use crate::cache::{BaseSnapshot, ContextGuard, CoverageGuard, MAX_SNAPSHOT_PAGES, SnapshotKey};
use crate::coverage::{Band, Coverage, GlyphCache, ROWS, Rasterizer, SOLID};
use crate::document::{Content, PdfRenderer, RendererContent};
use crate::laid::Laid;
use crate::{Document, Link, OutlineEntry, Part, Renderer, Viewport};
use hayro::vello_cpu::{
    Image, ImageSource, PixelMetadata, Pixmap, PixmapMut, RasterizerSettings, TargetInit,
    peniko::{self, ImageAlphaType, ImageQuality, ImageSampler},
};
use hayro_interpret::hayro_syntax::object::dict::keys::{
    ANNOTS, AP, AS, EXT_G_STATE, F, GROUP, N, PATTERN, RECT, RESOURCES, XOBJECT,
};
use hayro_interpret::hayro_syntax::object::{Array, Dict, Name, Object, Rect as PdfRect, Stream};
use hayro_interpret::hayro_syntax::page::Page;
use hayro_interpret::util::{RectExt, TransformExt};
use hayro_interpret::{InterpreterSettings, RenderContent};
use vello::kurbo::{Affine, Rect, Size};
use vello::peniko::Color;

/// A viewer that draws directly to an RGBA pixel buffer on the CPU.
pub type CpuViewer = Viewport<Cpu>;

/// Software framebuffer owned by a [`CpuViewer`].
pub struct Cpu {
    pixels: Vec<[u8; 4]>,
}

impl CpuViewer {
    pub fn new(document: Document) -> Self {
        Self::with_backend(document, Cpu { pixels: Vec::new() })
    }
    pub fn open(&mut self, document: Document) {
        self.coverage = Coverage::default();
        self.replace(document);
    }

    /// Lays an EPUB or Markdown document out again with `options`, keeping
    /// what is at the top of the viewport there. Returns false, changing
    /// nothing, for a document whose pages are the file's own.
    pub fn relayout(&mut self, options: &crate::LayoutOptions) -> bool {
        let Some((document, location)) = self.relaid(options) else {
            return false;
        };
        self.open(document);
        self.go_to_location(location);
        true
    }

    /// Replaces the document's layer as [`Document::set_layer`] does, so the
    /// next render shows the edits.
    pub fn set_layer(&mut self, edits: &[crate::Edit]) -> Result<(), crate::EditError> {
        self.relayer(edits)
    }

    /// Returns tightly packed, opaque RGBA8 rows, from the top left.
    pub fn render(&mut self) -> Result<&[u8], crate::RenderError> {
        if !self.is_final() {
            let prev_white = self.coverage.white_clear();
            let shift = self.row_shift();
            self.prepare()?;
            let (width, height) = self.size;
            let w = width as usize;
            let h = height as usize;
            let resized = self.backend.pixels.len() != w * h;
            if resized {
                self.backend.pixels.resize(w * h, [0; 4]);
            }
            let mut dirty = 0..h;
            if !resized
                && prev_white == self.coverage.white_clear()
                && let Some(shift) = shift
            {
                // Move only complete, pixel-aligned rows. Retained bands and
                // complex pages are anchored to integer pixels, so shifting
                // already-rendered rows is identical to redrawing them.
                let rows = shift.unsigned_abs() as usize;
                let offset = rows * w;
                let end = self.backend.pixels.len();
                if shift > 0 {
                    self.backend.pixels.copy_within(..end - offset, offset);
                    dirty.end = rows;
                } else {
                    self.backend.pixels.copy_within(offset.., 0);
                    dirty.start = h - rows;
                }
            }

            let mut clear = self.coverage.complex.is_empty();
            if !clear {
                // Align the dirty band vertically to 4px strip rows for vello_cpu.
                let dirty_start = dirty.start & !3;
                let dirty_end = dirty.end.next_multiple_of(4).min(h);
                dirty = dirty_start..dirty_end;
                let dy0 = dirty_start as f64;
                let dy1 = dirty_end as f64;

                let mut cx0 = w;
                let mut cx1 = 0usize;
                for &(_, paper) in &self.coverage.complex {
                    if paper.y1 <= dy0 || paper.y0 >= dy1 {
                        continue;
                    }
                    let px0 = (paper.x0.floor().max(0.0) as usize).min(w) & !3;
                    let px1 = ((paper.x1.ceil().max(0.0) as usize).min(w))
                        .next_multiple_of(4)
                        .min(w);
                    cx0 = cx0.min(px0);
                    cx1 = cx1.max(px1);
                }

                if cx1 > cx0 && dirty_end > dirty_start {
                    let dirty_h = (dirty_end - dirty_start) as u16;
                    let cw = cx1 - cx0;
                    let dx0 = cx0 as f64;
                    let mut guard = ContextGuard::checkout(cw as u16, dirty_h);
                    let (ctx, resources) = guard.parts();
                    let zoom = self.zoom();
                    match &self.document.content {
                        Content::Pdf(document) => {
                            let has_edits = !document.layer.edits.is_empty();
                            let mut source_cache = document.source_caches.checkout();
                            let annot_cache = has_edits.then(hayro::RenderCache::new);
                            let page_settings = InterpreterSettings {
                                render_content: RenderContent::PAGE,
                                ..Default::default()
                            };
                            let annot_settings = InterpreterSettings {
                                render_content: RenderContent::ANNOTATIONS,
                                ..Default::default()
                            };
                            let render_settings = hayro::RenderSettings::default();

                            for &(i, paper) in &self.coverage.complex {
                                if paper.y1 <= dy0 || paper.y0 >= dy1 {
                                    continue;
                                }
                                let shifted_paper = Rect::new(
                                    paper.x0 - dx0,
                                    paper.y0 - dy0,
                                    paper.x1 - dx0,
                                    paper.y1 - dy0,
                                );
                                ctx.take_current_state();
                                ctx.reset_mask();
                                ctx.set_paint(Color::WHITE);
                                ctx.fill_rect(&shifted_paper);
                                if !has_edits {
                                    source_cache.with_render(i, |page, cache| {
                                        let transform =
                                            Affine::translate(shifted_paper.origin().to_vec2())
                                                * Affine::scale(zoom)
                                                * page.initial_transform(true).to_kurbo();
                                        hayro::render_into(
                                            page,
                                            cache,
                                            &Default::default(),
                                            &render_settings,
                                            ctx,
                                            transform,
                                        );
                                    });
                                } else {
                                    source_cache.with_render(i, |page, cache| {
                                        let transform =
                                            Affine::translate(shifted_paper.origin().to_vec2())
                                                * Affine::scale(zoom)
                                                * page.initial_transform(true).to_kurbo();
                                        hayro::render_into(
                                            page,
                                            cache,
                                            &page_settings,
                                            &render_settings,
                                            ctx,
                                            transform,
                                        );
                                    });
                                    let page = &document.pdf.pages()[i];
                                    let transform =
                                        Affine::translate(shifted_paper.origin().to_vec2())
                                            * Affine::scale(zoom)
                                            * page.initial_transform(true).to_kurbo();
                                    hayro::render_into(
                                        page,
                                        annot_cache.as_ref().unwrap(),
                                        &annot_settings,
                                        &render_settings,
                                        ctx,
                                        transform,
                                    );
                                }
                            }
                        }
                        Content::Laid(laid) => {
                            let visible = Rect::new(0., 0., cw as f64, f64::from(dirty_h));
                            for &(i, paper) in &self.coverage.complex {
                                if paper.y1 <= dy0 || paper.y0 >= dy1 {
                                    continue;
                                }
                                let shifted_paper = Rect::new(
                                    paper.x0 - dx0,
                                    paper.y0 - dy0,
                                    paper.x1 - dx0,
                                    paper.y1 - dy0,
                                );
                                ctx.take_current_state();
                                ctx.reset_mask();
                                ctx.set_paint(laid.color());
                                ctx.fill_rect(&shifted_paper);
                                let to_device = Affine::translate(shifted_paper.origin().to_vec2())
                                    * Affine::scale(zoom);
                                laid.paint(
                                    i,
                                    ctx,
                                    to_device,
                                    shifted_paper,
                                    visible.intersect(shifted_paper),
                                );
                            }
                        }
                    }
                    ctx.flush();
                    let bg = Color::from_rgb8(82, 82, 82);
                    let dst = &mut self.backend.pixels[dirty_start * w..dirty_end * w];
                    ctx.render_with(
                        PixmapMut::new(width as u16, dirty_h, bytemuck::cast_slice_mut(dst))
                            .unwrap(),
                        resources,
                        RasterizerSettings {
                            target_init: TargetInit::Clear(bg),
                            offset: (cx0 as i32, 0),
                            ..Default::default()
                        },
                    );
                } else {
                    clear = true;
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            use rayon::prelude::*;
            let bands = &self.coverage.bands;
            let background = if self.coverage.white_clear() {
                self.coverage.paper
            } else {
                [82, 82, 82, 255]
            };
            let paint = |(i, pixels): (usize, &mut [[u8; 4]])| {
                let first = i * ROWS;
                let start = first.max(dirty.start);
                let end = (first + pixels.len() / w).min(dirty.end);
                if end <= start {
                    return;
                }
                let pixels = &mut pixels[(start - first) * w..(end - first) * w];
                if clear {
                    fill(pixels, background);
                }
                let y = start as i32;
                for band in bands[i..].iter().take(2) {
                    compose(band, pixels, y);
                }
            };
            let stride = w * ROWS;
            #[cfg(not(target_arch = "wasm32"))]
            {
                let dirty_rows = dirty.end.saturating_sub(dirty.start);
                if dirty_rows > ROWS
                    && let Some(pool) = crate::coverage::POOL.as_ref()
                {
                    pool.install(|| {
                        self.backend
                            .pixels
                            .par_chunks_mut(stride)
                            .enumerate()
                            .for_each(paint)
                    });
                } else if dirty_rows > 0 {
                    let first_chunk = dirty.start / ROWS;
                    let last_chunk = (dirty.end - 1) / ROWS;
                    for (offset, pixels) in self.backend.pixels[first_chunk * stride..]
                        .chunks_mut(stride)
                        .enumerate()
                        .take(last_chunk - first_chunk + 1)
                    {
                        paint((first_chunk + offset, pixels));
                    }
                }
            }
            #[cfg(target_arch = "wasm32")]
            self.backend
                .pixels
                .chunks_mut(stride)
                .enumerate()
                .for_each(paint);
            self.finish();
        }
        Ok(bytemuck::cast_slice(&self.backend.pixels))
    }
}

#[inline(always)]
fn blend(pixel: &mut [u8; 4], color: [u8; 4], alpha: u8) {
    if alpha == 0 {
        return;
    }
    if alpha == 255 {
        *pixel = [color[0], color[1], color[2], 255];
        return;
    }
    let a = u16::from(alpha);
    let inv = 255 - a;
    pixel[0] = ((u16::from(pixel[0]) * inv + u16::from(color[0]) * a + 127) / 255) as u8;
    pixel[1] = ((u16::from(pixel[1]) * inv + u16::from(color[1]) * a + 127) / 255) as u8;
    pixel[2] = ((u16::from(pixel[2]) * inv + u16::from(color[2]) * a + 127) / 255) as u8;
}

fn compose(data: &Band, pixels: &mut [[u8; 4]], top: i32) {
    compose_strided(data, pixels, data.size.0 as usize, top, false);
}

fn compose_strided(data: &Band, pixels: &mut [[u8; 4]], stride_px: usize, top: i32, bgra: bool) {
    let w = data.size.0 as usize;
    let h = (pixels.len() / stride_px) as i32;
    let alphas = &data.storage.alphas;
    for &[pos, width, offset, rgba] in &data.runs {
        let x = (pos & 65535) as usize;
        let y = (pos >> 16) as i32 + data.top - top;
        if y + 4 <= 0 || y >= h {
            continue;
        }
        let raw = rgba.to_le_bytes();
        let color = if bgra {
            [raw[2], raw[1], raw[0], raw[3]]
        } else {
            raw
        };
        let width = (width as usize).min(w - x);
        let row_start = (-y).max(0);
        let row_end = 4.min(h - y);

        if offset == SOLID {
            for row in row_start..row_end {
                let start = (y + row) as usize * stride_px + x;
                let dst = &mut pixels[start..start + width];
                if color[3] == 255 {
                    dst.fill(color);
                } else {
                    for pixel in dst {
                        blend(pixel, color, color[3]);
                    }
                }
            }
            continue;
        }

        let sample_start = offset as usize * 4;
        let samples = &alphas[sample_start..sample_start + width * 4];
        let cols = samples.as_chunks::<4>().0;

        if color == [0, 0, 0, 255] {
            for row in row_start..row_end {
                let start = (y + row) as usize * stride_px + x;
                let r = row as usize;
                let dst = &mut pixels[start..start + width];
                for (pixel, sample) in dst.iter_mut().zip(cols) {
                    let a = sample[r];
                    if a == 0 {
                        continue;
                    }
                    if *pixel == [255; 4] {
                        let v = 255 - a;
                        *pixel = [v, v, v, 255];
                    } else {
                        blend(pixel, color, a);
                    }
                }
            }
        } else if color[3] == 255 {
            for row in row_start..row_end {
                let start = (y + row) as usize * stride_px + x;
                let r = row as usize;
                let dst = &mut pixels[start..start + width];
                for (pixel, sample) in dst.iter_mut().zip(cols) {
                    blend(pixel, color, sample[r]);
                }
            }
        } else {
            let ca = u16::from(color[3]);
            for row in row_start..row_end {
                let start = (y + row) as usize * stride_px + x;
                let r = row as usize;
                let dst = &mut pixels[start..start + width];
                for (pixel, sample) in dst.iter_mut().zip(cols) {
                    let alpha = ((u16::from(sample[r]) * ca + 127) / 255) as u8;
                    blend(pixel, color, alpha);
                }
            }
        }
    }
}

/// A standalone, opaque RGBA8 image. Rows start at the top and have no padding.
pub struct Snapshot {
    pub width: u16,
    pub height: u16,
    pub pixels: Vec<u8>,
}

/// Thread-safe cancellation token passed to cancellable render and text APIs.
#[derive(Clone, Default)]
pub struct CancelToken(pub(crate) Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Pixel channel order for [`RenderTarget`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    /// Opaque 8-bit RGBA (`[R, G, B, 255]`).
    Rgba8,
    /// Opaque 8-bit BGRA (`[B, G, R, 255]`), matching macOS `32BGRA` IOSurfaces.
    Bgra8,
}

/// Caller-owned pixel buffer rendered into without an intermediate full-page
/// copy.
pub struct RenderTarget<'a> {
    pub pixels: &'a mut [u8],
    /// Distance in bytes between consecutive rows. Must be a multiple of 4 and
    /// at least `width * 4`.
    pub stride: usize,
    pub format: PixelFormat,
}

/// Why a cancellable snapshot, direct render, or text extraction did not finish.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SnapshotError {
    #[error("invalid page, region, or target buffer")]
    Invalid,
    #[error("render cancelled")]
    Cancelled,
}

pub(crate) const ANNOT_HIDDEN: u32 = 1 << 1;
pub(crate) const ANNOT_NO_VIEW: u32 = 1 << 5;

fn appearance_stream<'a>(annot: &Dict<'a>) -> Option<Stream<'a>> {
    match annot.get::<Dict<'_>>(AP)?.get::<Object<'_>>(N)? {
        Object::Stream(stream) => Some(stream),
        Object::Dict(states) => annot
            .get::<Name<'_>>(AS)
            .and_then(|state| states.get::<Stream<'_>>(state))
            .or_else(|| states.get::<Stream<'_>>(b"Off")),
        _ => None,
    }
}

/// Conservative check for whether an annotation appearance stream may read the
/// page backdrop (e.g. Multiply blend modes, transparency groups, XObjects,
/// shadings, or patterns), including through inherited page resources.
fn stream_may_read_backdrop(stream: &Stream<'_>) -> bool {
    if stream.dict().get::<Dict<'_>>(GROUP).is_some() {
        return true;
    }
    if let Some(res) = stream.dict().get::<Dict<'_>>(RESOURCES)
        && (res.get::<Dict<'_>>(EXT_G_STATE).is_some()
            || res.get::<Dict<'_>>(XOBJECT).is_some()
            || res.get::<Dict<'_>>(PATTERN).is_some())
    {
        return true;
    }
    let Ok(decoded) = stream.decoded() else {
        return true;
    };
    decoded
        .windows(2)
        .any(|w| matches!(w, b"gs" | b"Do" | b"sh"))
        || decoded.windows(3).any(|w| matches!(w, b"scn" | b"SCN"))
}

/// Compute the pixel bounding box of all visible annotations with an appearance
/// stream on `page`, and whether any of them may read the page backdrop
/// (e.g. Multiply highlights, transparency groups, XObjects, or patterns).
fn annotation_dirty_bounds(
    page: &Page<'_>,
    transform: Affine,
    width: u16,
    height: u16,
) -> Option<(u16, u16, u16, u16, bool)> {
    let annot_arr = page.raw().get::<Array<'_>>(ANNOTS)?;
    let viewport = Rect::new(0.0, 0.0, f64::from(width), f64::from(height));
    let mut dirty: Option<Rect> = None;
    let mut needs_backdrop = false;

    for annot in annot_arr.filter_iter::<Dict<'_>>() {
        let flags = annot.get::<u32>(F).unwrap_or(0);
        if flags & (ANNOT_HIDDEN | ANNOT_NO_VIEW) != 0 {
            continue;
        }
        let Some(stream) = appearance_stream(&annot) else {
            continue;
        };
        let Some(rect) = annot.get::<PdfRect>(RECT) else {
            continue;
        };
        let clipped = transform
            .transform_rect_bbox(rect.to_kurbo())
            .inflate(2.0, 2.0)
            .intersect(viewport);
        if clipped.is_zero_area() {
            continue;
        }
        dirty = Some(match dirty {
            Some(acc) => acc.union(clipped),
            None => clipped,
        });
        if !needs_backdrop && stream_may_read_backdrop(&stream) {
            needs_backdrop = true;
        }
    }

    let dirty = dirty?;
    let x0 = (dirty.x0.floor().max(0.0) as u16).min(width);
    let y0 = (dirty.y0.floor().max(0.0) as u16).min(height);
    let x1 = (dirty.x1.ceil().max(0.0) as u16).min(width);
    let y1 = (dirty.y1.ceil().max(0.0) as u16).min(height);
    (x1 > x0 && y1 > y0).then_some((x0, y0, x1, y1, needs_backdrop))
}

#[inline]
fn is_cancelled(cancel: Option<&CancelToken>) -> bool {
    cancel.is_some_and(CancelToken::is_cancelled)
}

fn swap_rb_row(row: &mut [[u8; 4]]) {
    for px in row {
        px.swap(0, 2);
    }
}

fn swap_rb_strided(buf: &mut [u8], width: usize, height: usize, stride: usize) {
    let stride_px = stride / 4;
    let dst: &mut [[u8; 4]] = bytemuck::cast_slice_mut(buf);
    #[cfg(not(target_arch = "wasm32"))]
    {
        use rayon::prelude::*;
        if height > ROWS
            && let Some(pool) = crate::coverage::POOL.as_ref()
        {
            pool.install(|| {
                dst.par_chunks_mut(stride_px * ROWS).for_each(|chunk| {
                    for row in chunk.chunks_mut(stride_px) {
                        swap_rb_row(&mut row[..width]);
                    }
                });
            });
            return;
        }
    }
    for row in dst.chunks_mut(stride_px).take(height) {
        swap_rb_row(&mut row[..width]);
    }
}

fn blit_rgba_to_strided(
    src: &[u8],
    width: usize,
    height: usize,
    dst: &mut [u8],
    stride: usize,
    format: PixelFormat,
) {
    let row_bytes = width * 4;
    match format {
        PixelFormat::Rgba8 => {
            if stride == row_bytes {
                dst[..src.len()].copy_from_slice(src);
            } else {
                for row in 0..height {
                    let s = row * row_bytes;
                    let d = row * stride;
                    dst[d..d + row_bytes].copy_from_slice(&src[s..s + row_bytes]);
                }
            }
        }
        PixelFormat::Bgra8 => {
            let copy_row = |src_row: &[u8], dst_row: &mut [u8]| {
                let s: &[[u8; 4]] = bytemuck::cast_slice(src_row);
                let d: &mut [[u8; 4]] = bytemuck::cast_slice_mut(dst_row);
                for (dp, &sp) in d.iter_mut().zip(s) {
                    *dp = [sp[2], sp[1], sp[0], sp[3]];
                }
            };
            #[cfg(not(target_arch = "wasm32"))]
            {
                use rayon::prelude::*;
                if height > ROWS
                    && let Some(pool) = crate::coverage::POOL.as_ref()
                {
                    pool.install(|| {
                        dst.par_chunks_mut(stride)
                            .zip(src.par_chunks(row_bytes))
                            .for_each(|(dst_row, src_row)| {
                                copy_row(src_row, &mut dst_row[..row_bytes]);
                            });
                    });
                    return;
                }
            }
            for row in 0..height {
                let s = row * row_bytes;
                let d = row * stride;
                copy_row(&src[s..s + row_bytes], &mut dst[d..d + row_bytes]);
            }
        }
    }
}

fn fill_rows(chunk: &mut [[u8; 4]], color: [u8; 4], width: usize, stride_px: usize) {
    if stride_px == width {
        fill(chunk, color);
    } else {
        for row in chunk.chunks_mut(stride_px) {
            fill(&mut row[..width], color);
        }
    }
}

fn fill(pixels: &mut [[u8; 4]], color: [u8; 4]) {
    if color == [255; 4] {
        bytemuck::cast_slice_mut::<_, u8>(pixels).fill(255);
    } else {
        pixels.fill(color);
    }
}

#[allow(clippy::too_many_arguments)]
fn compose_simple_into(
    (built_page, rasterizer, glyphs, coverage): (
        &mut BuiltPage,
        &mut Rasterizer,
        &mut GlyphCache,
        &mut Coverage,
    ),
    (width, height): (u16, u16),
    (paper, color): (Rect, Color),
    scale: f64,
    dst: &mut [u8],
    stride: usize,
    format: PixelFormat,
    cancel: Option<&CancelToken>,
) -> Result<(), SnapshotError> {
    let cancel_ref = cancel.map(|c| c.0.as_ref());
    coverage.reset_snapshot(u32::from(width), u32::from(height), color);
    if !rasterizer.page_with_hinting_cancellable(
        coverage, built_page, glyphs, paper, scale, false, cancel_ref,
    ) {
        return Err(SnapshotError::Cancelled);
    }
    let w = usize::from(width);
    let stride_px = stride / 4;
    let bgra = format == PixelFormat::Bgra8;
    let mut color = coverage.paper;
    if bgra {
        color.swap(0, 2);
    }
    let bands = &coverage.bands;
    let chunk_elems = stride_px * ROWS;
    let dst_pixels: &mut [[u8; 4]] = bytemuck::cast_slice_mut(dst);
    #[cfg(not(target_arch = "wasm32"))]
    {
        use rayon::prelude::*;
        if bands.len() > 1
            && let Some(pool) = crate::coverage::POOL.as_ref()
        {
            pool.install(|| {
                dst_pixels
                    .par_chunks_mut(chunk_elems)
                    .enumerate()
                    .for_each(|(i, chunk)| {
                        if is_cancelled(cancel) {
                            return;
                        }
                        fill_rows(chunk, color, w, stride_px);
                        compose_strided(&bands[i], chunk, stride_px, (i * ROWS) as i32, bgra);
                    });
            });
        } else {
            for (i, chunk) in dst_pixels.chunks_mut(chunk_elems).enumerate() {
                if is_cancelled(cancel) {
                    return Err(SnapshotError::Cancelled);
                }
                fill_rows(chunk, color, w, stride_px);
                compose_strided(&bands[i], chunk, stride_px, (i * ROWS) as i32, bgra);
            }
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        for (i, chunk) in dst_pixels.chunks_mut(chunk_elems).enumerate() {
            if is_cancelled(cancel) {
                return Err(SnapshotError::Cancelled);
            }
            fill_rows(chunk, color, w, stride_px);
            compose_strided(&bands[i], chunk, stride_px, (i * ROWS) as i32, bgra);
        }
    }
    if is_cancelled(cancel) {
        return Err(SnapshotError::Cancelled);
    }
    Ok(())
}

fn clone_pixels(src: &[u8]) -> Vec<u8> {
    src.to_vec()
}

/// A snapshot's size in pixels and scale in pixels per point, or `None` for
/// an invalid region.
fn snapshot_size(bounds: Rect, region: Rect, edge: u16) -> Option<(u16, u16, f64)> {
    if !(1..=4096).contains(&edge)
        || !region.is_finite()
        || region.width() <= 0.
        || region.height() <= 0.
        || region.intersect(bounds) != region
    {
        return None;
    }
    let scale = f64::from(edge) / region.width().max(region.height());
    if !scale.is_finite() {
        return None;
    }
    let width = (region.width() * scale).round().max(1.) as u16;
    let height = (region.height() * scale).round().max(1.) as u16;
    Some((width, height, scale))
}

fn validate_target(width: u16, height: u16, target: &RenderTarget<'_>) -> Option<usize> {
    let w = usize::from(width);
    let h = usize::from(height);
    let min_stride = w.checked_mul(4)?;
    if target.stride < min_stride || !target.stride.is_multiple_of(4) {
        return None;
    }
    let required = target.stride.checked_mul(h)?;
    if target.pixels.len() < required {
        return None;
    }
    Some(required)
}

impl Document {
    /// Exact `(width, height)` in pixels that [`Self::snapshot`] or
    /// [`Self::render_into`] will produce for `region` and `edge`.
    pub fn snapshot_dimensions(&self, index: usize, region: Rect, edge: u16) -> Option<(u16, u16)> {
        self.renderer().snapshot_dimensions(index, region, edge)
    }

    /// Render a region in displayed page points, without rasterizing the rest of
    /// the page. The longest edge is `edge` pixels. Invalid regions return None.
    pub fn snapshot(&self, index: usize, region: Rect, edge: u16) -> Option<Snapshot> {
        self.renderer().snapshot(index, region, edge)
    }

    /// Render a region in displayed page points into an owned RGBA8 buffer,
    /// aborting promptly if `cancel` is set.
    pub fn snapshot_cancellable(
        &self,
        index: usize,
        region: Rect,
        edge: u16,
        cancel: Option<&CancelToken>,
    ) -> Result<Snapshot, SnapshotError> {
        self.renderer()
            .snapshot_cancellable(index, region, edge, cancel)
    }

    /// Render a region directly into a caller-owned buffer.
    pub fn render_into(
        &self,
        index: usize,
        region: Rect,
        edge: u16,
        target: &mut RenderTarget<'_>,
        cancel: Option<&CancelToken>,
    ) -> Result<(u16, u16), SnapshotError> {
        self.renderer()
            .render_into(index, region, edge, target, cancel)
    }
}

impl Renderer {
    pub fn page_count(&self) -> usize {
        match &self.content {
            RendererContent::Pdf(pdf) => pdf.pdf.pages().len(),
            RendererContent::Laid(laid) => laid.source.page_count(),
        }
    }

    /// Displayed size of a page in points (after rotation for a PDF).
    pub fn page_size(&self, page: usize) -> Size {
        match &self.content {
            RendererContent::Pdf(pdf) => {
                let (width, height) = pdf.pdf.pages()[page].render_dimensions();
                Size::new(f64::from(width), f64::from(height))
            }
            RendererContent::Laid(laid) => laid.source.page_size(page),
        }
    }

    /// The table of contents, top level first.
    pub fn outline(&self) -> Vec<OutlineEntry> {
        match &self.content {
            RendererContent::Pdf(pdf) => {
                let pages = pdf
                    .page_objects
                    .get_or_init(|| crate::navigation::page_objects(&pdf.source));
                crate::navigation::Navigator::new(&pdf.source, pages).outline()
            }
            RendererContent::Laid(laid) => laid.source.outline(),
        }
    }

    /// A page's links, later ones on top where they overlap. An invalid page
    /// has none.
    pub fn links(&self, page: usize) -> Vec<Link> {
        if page >= self.page_count() {
            return Vec::new();
        }
        match &self.content {
            RendererContent::Pdf(pdf) => {
                let pages = pdf
                    .page_objects
                    .get_or_init(|| crate::navigation::page_objects(&pdf.source));
                crate::navigation::Navigator::new(&pdf.source, pages).links(page)
            }
            RendererContent::Laid(laid) => laid.source.links(page),
        }
    }

    /// Exact `(width, height)` in pixels that [`Self::snapshot`] or
    /// [`Self::render_into`] will produce for `region` and `edge`.
    pub fn snapshot_dimensions(&self, index: usize, region: Rect, edge: u16) -> Option<(u16, u16)> {
        if index >= self.page_count() {
            return None;
        }
        let bounds = self.page_size(index).to_rect();
        let (width, height, _) = snapshot_size(bounds, region, edge)?;
        Some((width, height))
    }

    /// Render a region in displayed page points into an owned RGBA8 buffer.
    pub fn snapshot(&self, index: usize, region: Rect, edge: u16) -> Option<Snapshot> {
        self.snapshot_cancellable(index, region, edge, None).ok()
    }

    /// Render a region in displayed page points into an owned RGBA8 buffer,
    /// aborting promptly if `cancel` is set.
    pub fn snapshot_cancellable(
        &self,
        index: usize,
        region: Rect,
        edge: u16,
        cancel: Option<&CancelToken>,
    ) -> Result<Snapshot, SnapshotError> {
        if is_cancelled(cancel) {
            return Err(SnapshotError::Cancelled);
        }
        match &self.content {
            RendererContent::Pdf(pdf) => pdf.snapshot_cancellable(index, region, edge, cancel),
            RendererContent::Laid(laid) => laid_snapshot(laid, index, region, edge, cancel),
        }
    }

    /// Render a region directly into a caller-owned pixel buffer (e.g. a locked
    /// IOSurface) without allocating an intermediate full-page image on
    /// unannotated pages. Preserves trailing stride padding bytes
    /// `[width * 4, stride)` on return (including on cancellation) and never
    /// writes past `height * stride`. The padding is copied aside while the
    /// page draws, so keep `stride` close to `width * 4`.
    ///
    /// On [`SnapshotError::Cancelled`], pixel contents in `target` (within the
    /// rendered `width * 4` bytes per row) are unspecified and internal caches
    /// remain consistent.
    pub fn render_into(
        &self,
        index: usize,
        region: Rect,
        edge: u16,
        target: &mut RenderTarget<'_>,
        cancel: Option<&CancelToken>,
    ) -> Result<(u16, u16), SnapshotError> {
        if is_cancelled(cancel) {
            return Err(SnapshotError::Cancelled);
        }
        match &self.content {
            RendererContent::Pdf(pdf) => pdf.render_into(index, region, edge, target, cancel),
            RendererContent::Laid(laid) => {
                laid_render_into(laid, index, region, edge, target, cancel)
            }
        }
    }
}

impl Renderer {
    /// The parts of a page that a new layout moves, back to front, in page
    /// points. Empty for a page that isn't laid out here.
    pub fn parts(&self, page: usize) -> Vec<Part> {
        match &self.content {
            RendererContent::Laid(laid) if page < laid.source.page_count() => laid.parts(page),
            _ => Vec::new(),
        }
    }

    /// As [`Renderer::render_into`], but only what the page draws in front
    /// of its backgrounds and borders, on transparent pixels with their
    /// colour premultiplied. Invalid for a PDF.
    pub fn render_ink_into(
        &self,
        index: usize,
        region: Rect,
        edge: u16,
        target: &mut RenderTarget<'_>,
        cancel: Option<&CancelToken>,
    ) -> Result<(u16, u16), SnapshotError> {
        let RendererContent::Laid(laid) = &self.content else {
            return Err(SnapshotError::Invalid);
        };
        if index >= laid.source.page_count() {
            return Err(SnapshotError::Invalid);
        }
        if is_cancelled(cancel) {
            return Err(SnapshotError::Cancelled);
        }
        let bounds = laid.source.page_size(index).to_rect();
        let (width, height, scale) =
            snapshot_size(bounds, region, edge).ok_or(SnapshotError::Invalid)?;
        let required = validate_target(width, height, target).ok_or(SnapshotError::Invalid)?;
        let mut guard = ContextGuard::checkout(width, height);
        let (ctx, resources) = guard.parts();
        let to_device = Affine::scale(scale) * Affine::translate(-region.origin().to_vec2());
        let visible = Rect::new(0., 0., f64::from(width), f64::from(height));
        laid.new_frame();
        laid.paint_list(
            &laid.ink(index).ops,
            ctx,
            to_device,
            laid.paper(index, to_device),
            visible,
        );
        ctx.flush();
        if is_cancelled(cancel) {
            return Err(SnapshotError::Cancelled);
        }
        render_vello_into(
            ctx,
            resources,
            width,
            height,
            &mut target.pixels[..required],
            target.stride,
            target.format,
            Color::TRANSPARENT,
            cancel,
        )?;
        Ok((width, height))
    }
}

fn laid_snapshot(
    laid: &Laid,
    index: usize,
    region: Rect,
    edge: u16,
    cancel: Option<&CancelToken>,
) -> Result<Snapshot, SnapshotError> {
    if index >= laid.source.page_count() {
        return Err(SnapshotError::Invalid);
    }
    let bounds = laid.source.page_size(index).to_rect();
    let (width, height, scale) =
        snapshot_size(bounds, region, edge).ok_or(SnapshotError::Invalid)?;
    let key = SnapshotKey {
        page: index,
        region: [
            region.x0.to_bits(),
            region.y0.to_bits(),
            region.x1.to_bits(),
            region.y1.to_bits(),
        ],
        edge,
    };
    let base = if let Some(cached) = laid.snapshots.get(key) {
        cached
    } else {
        let mut pixels = laid
            .snapshots
            .take_buffer(usize::from(width) * usize::from(height) * 4);
        laid_render_direct(
            laid,
            index,
            region,
            bounds,
            (width, height, scale),
            &mut pixels,
            usize::from(width) * 4,
            PixelFormat::Rgba8,
            cancel,
        )?;
        let base = Arc::new(BaseSnapshot {
            width,
            height,
            pixels,
        });
        laid.snapshots.insert(key, Arc::clone(&base));
        base
    };
    Ok(Snapshot {
        width: base.width,
        height: base.height,
        pixels: clone_pixels(&base.pixels),
    })
}

fn laid_render_into(
    laid: &Laid,
    index: usize,
    region: Rect,
    edge: u16,
    target: &mut RenderTarget<'_>,
    cancel: Option<&CancelToken>,
) -> Result<(u16, u16), SnapshotError> {
    if index >= laid.source.page_count() {
        return Err(SnapshotError::Invalid);
    }
    let bounds = laid.source.page_size(index).to_rect();
    let (width, height, scale) =
        snapshot_size(bounds, region, edge).ok_or(SnapshotError::Invalid)?;
    let required = validate_target(width, height, target).ok_or(SnapshotError::Invalid)?;
    let dst = &mut target.pixels[..required];
    let key = SnapshotKey {
        page: index,
        region: [
            region.x0.to_bits(),
            region.y0.to_bits(),
            region.x1.to_bits(),
            region.y1.to_bits(),
        ],
        edge,
    };
    if let Some(cached) = laid.snapshots.get(key) {
        blit_rgba_to_strided(
            &cached.pixels,
            usize::from(width),
            usize::from(height),
            dst,
            target.stride,
            target.format,
        );
        return Ok((width, height));
    }
    laid_render_direct(
        laid,
        index,
        region,
        bounds,
        (width, height, scale),
        dst,
        target.stride,
        target.format,
        cancel,
    )?;
    Ok((width, height))
}

#[allow(clippy::too_many_arguments)]
fn laid_render_direct(
    laid: &Laid,
    index: usize,
    region: Rect,
    bounds: Rect,
    (width, height, scale): (u16, u16, f64),
    dst: &mut [u8],
    stride: usize,
    format: PixelFormat,
    cancel: Option<&CancelToken>,
) -> Result<(), SnapshotError> {
    if is_cancelled(cancel) {
        return Err(SnapshotError::Cancelled);
    }
    let mut state_guard = laid
        .snapshot_state
        .lock()
        .map_err(|_| SnapshotError::Invalid)?;
    let state = &mut *state_guard;
    if !state.pages.contains_key(&index) && state.pages.len() >= MAX_SNAPSHOT_PAGES {
        state.pages.clear();
        state.glyphs.clear();
    }
    let drawing = state.pages.entry(index).or_insert_with(|| laid.read(index));
    match drawing {
        Drawing::Simple(pair) => {
            let (page, rasterizer) = &mut **pair;
            let mut paper = Rect::from_origin_size(
                (-region.x0 * scale, -region.y0 * scale),
                bounds.size() * scale,
            );
            // The origin also places the drawing, so only the far edges move.
            let whole = crate::laid::whole(paper);
            (paper.x1, paper.y1) = (whole.x1, whole.y1);
            let mut coverage = CoverageGuard::checkout();
            compose_simple_into(
                (page, rasterizer, &mut state.glyphs, &mut coverage),
                (width, height),
                (paper, laid.color()),
                scale,
                dst,
                stride,
                format,
                cancel,
            )
        }
        Drawing::Full => {
            drop(state_guard);
            let mut guard = ContextGuard::checkout(width, height);
            let (ctx, resources) = guard.parts();
            let to_device = Affine::scale(scale) * Affine::translate(-region.origin().to_vec2());
            let visible = Rect::new(0., 0., f64::from(width), f64::from(height));
            laid.new_frame();
            laid.paint(index, ctx, to_device, laid.paper(index, to_device), visible);
            if is_cancelled(cancel) {
                return Err(SnapshotError::Cancelled);
            }
            ctx.flush();
            if is_cancelled(cancel) {
                return Err(SnapshotError::Cancelled);
            }
            render_vello_into(
                ctx,
                resources,
                width,
                height,
                dst,
                stride,
                format,
                laid.color(),
                cancel,
            )
        }
    }
}

struct PaddingGuard<'a> {
    dst: &'a mut [u8],
    row_bytes: usize,
    stride: usize,
    saved: Vec<u8>,
}

impl<'a> PaddingGuard<'a> {
    fn save(dst: &'a mut [u8], row_bytes: usize, stride: usize, height: usize) -> Self {
        let pad = stride - row_bytes;
        let mut saved = Vec::new();
        if pad > 0 {
            saved.reserve_exact(pad * height);
            for row in dst.chunks_exact(stride).take(height) {
                saved.extend_from_slice(&row[row_bytes..]);
            }
        }
        Self {
            dst,
            row_bytes,
            stride,
            saved,
        }
    }

    fn dst_mut(&mut self) -> &mut [u8] {
        self.dst
    }
}

impl Drop for PaddingGuard<'_> {
    fn drop(&mut self) {
        let pad = self.stride - self.row_bytes;
        if pad == 0 {
            return;
        }
        for (row, saved_row) in self
            .dst
            .chunks_exact_mut(self.stride)
            .zip(self.saved.chunks_exact(pad))
        {
            row[self.row_bytes..].copy_from_slice(saved_row);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_vello_into(
    ctx: &mut hayro::vello_cpu::RenderContext,
    resources: &mut hayro::vello_cpu::Resources,
    width: u16,
    height: u16,
    dst: &mut [u8],
    stride: usize,
    format: PixelFormat,
    clear: Color,
    cancel: Option<&CancelToken>,
) -> Result<(), SnapshotError> {
    let w = usize::from(width);
    let h = usize::from(height);
    let stride_px = stride / 4;
    let bgra = format == PixelFormat::Bgra8;
    if let Ok(stride_u16) = u16::try_from(stride_px) {
        {
            // `TargetInit::Clear` clears the whole `stride_u16`-wide pixmap
            // including row padding; save and restore each row's trailing
            // padding via a drop guard so bytes past `width * 4` are preserved
            // on every exit path, including cancellation and panics.
            let mut guard = PaddingGuard::save(dst, w * 4, stride, h);
            let pixmap = PixmapMut::new(
                stride_u16,
                height,
                bytemuck::cast_slice_mut(guard.dst_mut()),
            )
            .ok_or(SnapshotError::Invalid)?;
            ctx.render_with(
                pixmap,
                resources,
                RasterizerSettings {
                    target_init: TargetInit::Clear(clear),
                    ..Default::default()
                },
            );
        }
        if is_cancelled(cancel) {
            return Err(SnapshotError::Cancelled);
        }
        if bgra {
            swap_rb_strided(dst, w, h, stride);
        }
    } else {
        let mut tmp = vec![0u8; w * h * 4];
        let pixmap = PixmapMut::new(width, height, bytemuck::cast_slice_mut(&mut tmp))
            .ok_or(SnapshotError::Invalid)?;
        ctx.render_with(
            pixmap,
            resources,
            RasterizerSettings {
                target_init: TargetInit::Clear(clear),
                ..Default::default()
            },
        );
        if is_cancelled(cancel) {
            return Err(SnapshotError::Cancelled);
        }
        blit_rgba_to_strided(&tmp, w, h, dst, stride, format);
    }
    Ok(())
}

struct PdfSnapshotGeometry {
    width: u16,
    height: u16,
    scale: f64,
    bounds: Rect,
    transform: Affine,
    key: SnapshotKey,
}

impl PdfRenderer {
    fn snapshot_geometry(
        &self,
        index: usize,
        region: Rect,
        edge: u16,
    ) -> Option<PdfSnapshotGeometry> {
        let page = self.pdf.pages().get(index)?;
        let (pw, ph) = page.render_dimensions();
        let bounds = Size::new(f64::from(pw), f64::from(ph)).to_rect();
        let (width, height, scale) = snapshot_size(bounds, region, edge)?;
        let transform = Affine::scale(scale)
            * Affine::translate(-region.origin().to_vec2())
            * page.initial_transform(true).to_kurbo();
        let key = SnapshotKey {
            page: index,
            region: [
                region.x0.to_bits(),
                region.y0.to_bits(),
                region.x1.to_bits(),
                region.y1.to_bits(),
            ],
            edge,
        };
        Some(PdfSnapshotGeometry {
            width,
            height,
            scale,
            bounds,
            transform,
            key,
        })
    }

    fn snapshot_cancellable(
        &self,
        index: usize,
        region: Rect,
        edge: u16,
        cancel: Option<&CancelToken>,
    ) -> Result<Snapshot, SnapshotError> {
        let geom = self
            .snapshot_geometry(index, region, edge)
            .ok_or(SnapshotError::Invalid)?;
        let page = &self.pdf.pages()[index];
        let base = self.render_or_get_base(index, region, &geom, cancel)?;
        let Some(annot) = annotation_dirty_bounds(page, geom.transform, geom.width, geom.height)
        else {
            return Ok(Snapshot {
                width: base.width,
                height: base.height,
                pixels: clone_pixels(&base.pixels),
            });
        };

        let mut pixels = clone_pixels(&base.pixels);
        let (x0, y0, x1, y1, needs_backdrop) = annot;
        let sub_pixels = self.render_annotations_subrect(
            page,
            &pixels,
            geom.width,
            geom.transform,
            (x0, y0, x1, y1, needs_backdrop),
            cancel,
        )?;
        let row_bytes = usize::from(geom.width) * 4;
        let bw = usize::from(x1 - x0);
        let bh = usize::from(y1 - y0);
        let sub_row_bytes = bw * 4;
        for row in 0..bh {
            let dst_off = (usize::from(y0) + row) * row_bytes + usize::from(x0) * 4;
            let src_off = row * sub_row_bytes;
            pixels[dst_off..dst_off + sub_row_bytes]
                .copy_from_slice(&sub_pixels[src_off..src_off + sub_row_bytes]);
        }

        Ok(Snapshot {
            width: geom.width,
            height: geom.height,
            pixels,
        })
    }

    fn render_into(
        &self,
        index: usize,
        region: Rect,
        edge: u16,
        target: &mut RenderTarget<'_>,
        cancel: Option<&CancelToken>,
    ) -> Result<(u16, u16), SnapshotError> {
        let geom = self
            .snapshot_geometry(index, region, edge)
            .ok_or(SnapshotError::Invalid)?;
        let required =
            validate_target(geom.width, geom.height, target).ok_or(SnapshotError::Invalid)?;
        let w = usize::from(geom.width);
        let h = usize::from(geom.height);
        let dst = &mut target.pixels[..required];

        let page = &self.pdf.pages()[index];
        let annot = annotation_dirty_bounds(page, geom.transform, geom.width, geom.height);

        if annot.is_none() {
            // Unannotated page: render straight into the caller's target without
            // an intermediate full-page allocation.
            if let Some(cached) = self.snapshots.get(geom.key) {
                blit_rgba_to_strided(&cached.pixels, w, h, dst, target.stride, target.format);
                return Ok((geom.width, geom.height));
            }
            self.render_base_directly(
                index,
                region,
                &geom,
                dst,
                target.stride,
                target.format,
                cancel,
            )?;
            return Ok((geom.width, geom.height));
        }

        // Annotated page: cache the invariant PAGE base so annotation edits
        // reuse it across `set_layer`, then composite only the dirty bbox.
        let base = self.render_or_get_base(index, region, &geom, cancel)?;
        let (x0, y0, x1, y1, needs_backdrop) = annot.unwrap();
        let sub_pixels = self.render_annotations_subrect(
            page,
            &base.pixels,
            geom.width,
            geom.transform,
            (x0, y0, x1, y1, needs_backdrop),
            cancel,
        )?;
        if is_cancelled(cancel) {
            return Err(SnapshotError::Cancelled);
        }

        blit_rgba_to_strided(&base.pixels, w, h, dst, target.stride, target.format);

        let bw = usize::from(x1 - x0);
        let bh = usize::from(y1 - y0);
        let sub_row_bytes = bw * 4;
        for row in 0..bh {
            let src_off = row * sub_row_bytes;
            let dst_off = (usize::from(y0) + row) * target.stride + usize::from(x0) * 4;
            match target.format {
                PixelFormat::Rgba8 => {
                    dst[dst_off..dst_off + sub_row_bytes]
                        .copy_from_slice(&sub_pixels[src_off..src_off + sub_row_bytes]);
                }
                PixelFormat::Bgra8 => {
                    let s: &[[u8; 4]] =
                        bytemuck::cast_slice(&sub_pixels[src_off..src_off + sub_row_bytes]);
                    let d: &mut [[u8; 4]] =
                        bytemuck::cast_slice_mut(&mut dst[dst_off..dst_off + sub_row_bytes]);
                    for (dp, &sp) in d.iter_mut().zip(s) {
                        *dp = [sp[2], sp[1], sp[0], sp[3]];
                    }
                }
            }
        }

        Ok((geom.width, geom.height))
    }

    #[allow(clippy::too_many_arguments)]
    fn render_base_directly(
        &self,
        index: usize,
        region: Rect,
        geom: &PdfSnapshotGeometry,
        dst: &mut [u8],
        stride: usize,
        format: PixelFormat,
        cancel: Option<&CancelToken>,
    ) -> Result<(), SnapshotError> {
        let cancel_arc = cancel.map(|c| &c.0);
        let mut source_cache = self.source_caches.checkout();
        let simple = source_cache
            .snapshot_drawing_cancellable(index, cancel_arc)
            .map_err(|()| SnapshotError::Cancelled)?;

        if let Some((built_page, rasterizer, glyphs)) = simple {
            let paper = Rect::from_origin_size(
                (-region.x0 * geom.scale, -region.y0 * geom.scale),
                geom.bounds.size() * geom.scale,
            );
            let mut coverage = CoverageGuard::checkout();
            return compose_simple_into(
                (built_page, rasterizer, glyphs, &mut coverage),
                (geom.width, geom.height),
                (paper, Color::WHITE),
                geom.scale,
                dst,
                stride,
                format,
                cancel,
            );
        }

        let mut guard = ContextGuard::checkout(geom.width, geom.height);
        let (ctx, resources) = guard.parts();
        let page_settings = InterpreterSettings {
            render_content: RenderContent::PAGE,
            cancel: cancel_arc.cloned(),
            ..Default::default()
        };
        let page_render_settings = hayro::RenderSettings {
            hinting: false,
            glyph_caching: true,
            ..Default::default()
        };
        source_cache.try_with_render(index, |src_page, cache| {
            if is_cancelled(cancel) {
                return Err(SnapshotError::Cancelled);
            }
            hayro::render_into(
                src_page,
                cache,
                &page_settings,
                &page_render_settings,
                ctx,
                geom.transform,
            );
            if is_cancelled(cancel) {
                return Err(SnapshotError::Cancelled);
            }
            Ok(())
        })?;
        ctx.flush();
        if is_cancelled(cancel) {
            return Err(SnapshotError::Cancelled);
        }
        render_vello_into(
            ctx,
            resources,
            geom.width,
            geom.height,
            dst,
            stride,
            format,
            Color::WHITE,
            cancel,
        )
    }

    fn render_or_get_base(
        &self,
        index: usize,
        region: Rect,
        geom: &PdfSnapshotGeometry,
        cancel: Option<&CancelToken>,
    ) -> Result<Arc<BaseSnapshot>, SnapshotError> {
        if let Some(cached) = self.snapshots.get(geom.key) {
            return Ok(cached);
        }
        let w = usize::from(geom.width);
        let h = usize::from(geom.height);
        let mut pixels = self.snapshots.take_buffer(w * h * 4);
        self.render_base_directly(
            index,
            region,
            geom,
            &mut pixels,
            w * 4,
            PixelFormat::Rgba8,
            cancel,
        )?;
        let base = Arc::new(BaseSnapshot {
            width: geom.width,
            height: geom.height,
            pixels,
        });
        self.snapshots.insert(geom.key, Arc::clone(&base));
        Ok(base)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_annotations_subrect(
        &self,
        page: &Page<'_>,
        base_rgba: &[u8],
        width: u16,
        transform: Affine,
        (x0, y0, x1, y1, needs_backdrop): (u16, u16, u16, u16, bool),
        cancel: Option<&CancelToken>,
    ) -> Result<Vec<u8>, SnapshotError> {
        if is_cancelled(cancel) {
            return Err(SnapshotError::Cancelled);
        }
        let bw = x1 - x0;
        let bh = y1 - y0;
        let row_bytes = usize::from(width) * 4;
        let sub_row_bytes = usize::from(bw) * 4;
        let mut sub_pixels = vec![0u8; sub_row_bytes * usize::from(bh)];
        for row in 0..usize::from(bh) {
            let src_off = (usize::from(y0) + row) * row_bytes + usize::from(x0) * 4;
            let dst_off = row * sub_row_bytes;
            sub_pixels[dst_off..dst_off + sub_row_bytes]
                .copy_from_slice(&base_rgba[src_off..src_off + sub_row_bytes]);
        }

        let sub_transform = Affine::translate((-f64::from(x0), -f64::from(y0))) * transform;
        let mut guard = ContextGuard::checkout(bw, bh);
        let (ctx, resources) = guard.parts();

        if needs_backdrop {
            let bg_pixmap = Pixmap::from_parts(
                sub_pixels.clone(),
                bw,
                bh,
                PixelMetadata {
                    may_have_transparency: false,
                    alpha_type: ImageAlphaType::AlphaPremultiplied,
                },
            );
            ctx.set_transform(Affine::IDENTITY);
            ctx.set_paint_transform(Affine::IDENTITY);
            ctx.set_paint(Image {
                image: ImageSource::Pixmap(Arc::new(bg_pixmap)),
                sampler: ImageSampler {
                    x_extend: peniko::Extend::Pad,
                    y_extend: peniko::Extend::Pad,
                    quality: ImageQuality::Low,
                    alpha: 1.0,
                },
            });
            ctx.fill_rect(&Rect::new(0.0, 0.0, f64::from(bw), f64::from(bh)));
        }

        let annot_settings = InterpreterSettings {
            render_content: RenderContent::ANNOTATIONS,
            cancel: cancel.map(|c| Arc::clone(&c.0)),
            ..Default::default()
        };
        let annot_render_settings = hayro::RenderSettings {
            hinting: false,
            glyph_caching: false,
            ..Default::default()
        };
        hayro::render_into(
            page,
            &hayro::RenderCache::new(),
            &annot_settings,
            &annot_render_settings,
            ctx,
            sub_transform,
        );
        if is_cancelled(cancel) {
            return Err(SnapshotError::Cancelled);
        }
        ctx.flush();
        if is_cancelled(cancel) {
            return Err(SnapshotError::Cancelled);
        }

        let target_init = if needs_backdrop {
            TargetInit::Clear(Color::WHITE)
        } else {
            TargetInit::SrcOver
        };
        ctx.render_with(
            PixmapMut::new(bw, bh, bytemuck::cast_slice_mut(&mut sub_pixels))
                .ok_or(SnapshotError::Invalid)?,
            resources,
            RasterizerSettings {
                target_init,
                ..Default::default()
            },
        );
        if is_cancelled(cancel) {
            return Err(SnapshotError::Cancelled);
        }
        Ok(sub_pixels)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Annotation, Edit, Kind};
    use vello::kurbo::Point;

    #[test]
    fn cached_snapshot_with_annotations_matches_direct_render() {
        let content = "BT /F 12 Tf 40 700 Td (Hello highlighted antialiased world!) Tj ET\n\
                       q /GA gs 0.2 0.5 0.9 rg 30 680 200 40 re f Q\n";
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 300 800] /Resources << /Font << /F 4 0 R >> /ExtGState << /GA << /ca 0.35 >> >> >> >>".into(),
            "<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>".into(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
            format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
        ];
        let mut pdf = "%PDF-1.7\n".to_string();
        let mut xref = "xref\n0 6\n0000000000 65535 f \n".to_string();
        for (i, object) in objects.iter().enumerate() {
            xref.push_str(&format!("{:010} 00000 n \n", pdf.len()));
            pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", i + 1));
        }
        pdf.push_str(&format!(
            "{xref}trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
            pdf.len()
        ));
        let mut doc = Document::new(pdf.into_bytes()).unwrap();
        let full = doc.page_size(0).to_rect();
        // Warm base cache
        let _ = doc.snapshot(0, full, 800).unwrap();
        // Add highlight + ink
        doc.set_layer(&[
            Edit::Add {
                page: 0,
                annotation: Annotation {
                    quads: vec![[
                        Point::new(35., 85.),
                        Point::new(250., 85.),
                        Point::new(35., 115.),
                        Point::new(250., 115.),
                    ]],
                    ..Annotation::new(Kind::Highlight, [1.0, 0.9, 0.1])
                },
            },
            Edit::Add {
                page: 0,
                annotation: Annotation {
                    ink: vec![vec![Point::new(40., 90.), Point::new(220., 110.)]],
                    width: 3.0,
                    ..Annotation::new(Kind::Ink, [0.9, 0.1, 0.1])
                },
            },
        ])
        .unwrap();
        let cached = doc.snapshot(0, full, 800).unwrap();

        // Direct reference render using hayro::render_into
        let page = &doc.pdf().unwrap().pdf.pages()[0];
        let scale = 800.0 / full.width().max(full.height());
        let mut ctx = hayro::vello_cpu::RenderContext::new(cached.width, cached.height);
        let transform = Affine::scale(scale) * page.initial_transform(true).to_kurbo();
        hayro::render_into(
            page,
            &hayro::RenderCache::new(),
            &Default::default(),
            &hayro::RenderSettings {
                hinting: false,
                glyph_caching: true,
                ..Default::default()
            },
            &mut ctx,
            transform,
        );
        ctx.flush();
        let mut direct = vec![0u8; cached.pixels.len()];
        ctx.render_with(
            PixmapMut::new(
                cached.width,
                cached.height,
                bytemuck::cast_slice_mut(&mut direct),
            )
            .unwrap(),
            &mut hayro::vello_cpu::Resources::new(),
            RasterizerSettings {
                target_init: TargetInit::Clear(Color::WHITE),
                ..Default::default()
            },
        );

        let max_diff = cached
            .pixels
            .iter()
            .zip(&direct)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0);
        assert!(max_diff <= 1, "max channel diff was {max_diff}");
    }

    #[test]
    fn document_stays_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Document>();
    }

    fn build_test_pdf(objects: &[String]) -> Vec<u8> {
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
        pdf.into_bytes()
    }

    fn render_direct(doc: &Document, page_index: usize, edge: u16, glyph_caching: bool) -> Vec<u8> {
        let page = &doc.pdf().unwrap().pdf.pages()[page_index];
        let bounds = doc.page_size(page_index).to_rect();
        let scale = f64::from(edge) / bounds.width().max(bounds.height());
        let width = (bounds.width() * scale).round().max(1.) as u16;
        let height = (bounds.height() * scale).round().max(1.) as u16;
        let mut ctx = hayro::vello_cpu::RenderContext::new(width, height);
        let transform = Affine::scale(scale) * page.initial_transform(true).to_kurbo();
        hayro::render_into(
            page,
            &hayro::RenderCache::new(),
            &Default::default(),
            &hayro::RenderSettings {
                hinting: false,
                glyph_caching,
                ..Default::default()
            },
            &mut ctx,
            transform,
        );
        ctx.flush();
        let mut out = vec![0u8; usize::from(width) * usize::from(height) * 4];
        ctx.render_with(
            PixmapMut::new(width, height, bytemuck::cast_slice_mut(&mut out)).unwrap(),
            &mut hayro::vello_cpu::Resources::new(),
            RasterizerSettings {
                target_init: TargetInit::Clear(Color::WHITE),
                ..Default::default()
            },
        );
        out
    }

    #[test]
    fn partial_snapshot_band_nonrectangular_clip_does_not_panic() {
        // 100x101 page with a triangular clip reaching the bottom row (y=100 in
        // screen space = y=0 in PDF space).
        let content = "q 0 0 m 100 0 l 100 101 l h W n 0.8 0.1 0.2 rg 0 0 100 101 re f Q\n";
        let bytes = build_test_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 100 101] >>".into(),
            "<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>".into(),
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ),
        ]);
        let doc = Document::new(bytes).unwrap();
        let snap = doc.snapshot(0, doc.page_size(0).to_rect(), 101).unwrap();
        assert_eq!((snap.width, snap.height), (100, 101));
        assert_eq!(snap.pixels.len(), 100 * 101 * 4);
        // Bottom row (row 100) must contain the clipped red fill and match direct render.
        let direct = render_direct(&doc, 0, 101, false);
        let row100 = &snap.pixels[100 * 100 * 4..];
        assert!(
            row100
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[0] > 180 && p[1] < 80)
        );
        let max_diff = snap
            .pixels
            .iter()
            .zip(&direct)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0);
        assert!(max_diff <= 2, "max channel diff was {max_diff}");
    }

    #[test]
    fn snapshot_annotation_with_inherited_multiply_blends_with_page() {
        // Page has a blue fill and defines /ExtGState /GM (Multiply) in page
        // resources. The annotation appearance stream has NO /Resources of its
        // own and inherits /GM from the page.
        let page_content = "0.2 0.4 0.8 rg 0 0 200 200 re f\n";
        let ap_content = "q /GM gs 1 1 0 rg 0 0 100 100 re f Q\n";
        let bytes = build_test_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 200] /Resources << /ExtGState << /GM << /BM /Multiply >> >> >> >>".into(),
            "<< /Type /Page /Parent 2 0 R /Contents 4 0 R /Annots [5 0 R] >>".into(),
            format!(
                "<< /Length {} >>\nstream\n{page_content}\nendstream",
                page_content.len()
            ),
            "<< /Type /Annot /Subtype /Square /Rect [50 50 150 150] /AP << /N 6 0 R >> >>".into(),
            format!(
                "<< /Type /XObject /Subtype /Form /BBox [0 0 100 100] /Length {} >>\nstream\n{ap_content}\nendstream",
                ap_content.len()
            ),
        ]);
        let doc = Document::new(bytes).unwrap();
        let snap = doc.snapshot(0, doc.page_size(0).to_rect(), 200).unwrap();
        let direct = render_direct(&doc, 0, 200, false);
        // Center pixel (100, 100): blue (0.2, 0.4, 0.8) multiplied by yellow (1, 1, 0)
        // must be dark green ~(51, 102, 0), NOT opaque yellow (255, 255, 0).
        let center = &snap.pixels[(100 * 200 + 100) * 4..][..4];
        assert!(center[0] < 80 && center[1] > 80 && center[1] < 130 && center[2] < 10);
        let max_diff = snap
            .pixels
            .iter()
            .zip(&direct)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0);
        assert!(max_diff <= 1, "max channel diff was {max_diff}");
    }

    #[test]
    fn unhinted_glyph_near_band_boundary_is_not_culled() {
        // Snapshot uses 128px bands and sub_y_steps = 2 (rounds baseline to nearest
        // 0.5 px, up to -0.25 px upward). Place a glyph 'H' across several fractional
        // offsets right below y = 128 so one starts around y = 128.10 while its
        // quantized baseline shifts up into row 127 (band 0).
        let mut content = String::from("0 g BT /F 20 Tf\n");
        for i in 0..10 {
            let x = 10.0 + i as f64 * 18.0;
            // In a 260pt tall page, PDF y = 260 - screen_y.
            // Helvetica 'H' cap height is ~0.718 * 20 = 14.36pt.
            // Screen top = baseline - 14.36. For top ≈ 128.10, baseline ≈ 142.46 -> PDF y ≈ 117.54.
            let pdf_y = 117.20 + i as f64 * 0.08;
            content.push_str(&format!("1 0 0 1 {x:.2} {pdf_y:.2} Tm (H) Tj\n"));
        }
        content.push_str("ET\n");
        let bytes = build_test_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 260] /Resources << /Font << /F 4 0 R >> >> >>".into(),
            "<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>".into(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ),
        ]);
        let doc = Document::new(bytes).unwrap();
        // Full 260px snapshot splits bands at y = 128.
        let full = doc.snapshot(0, doc.page_size(0).to_rect(), 260).unwrap();
        // Single-band cropped snapshot covering y = 64..192 has NO band split at y = 128.
        let crop = doc
            .snapshot(0, Rect::new(0.0, 64.0, 200.0, 192.0), 200)
            .unwrap();
        assert_eq!(crop.height, 128);
        // Row 127 in `full` corresponds to row 63 in `crop` (64 + 63 = 127).
        let full_row127 = &full.pixels[127 * 200 * 4..128 * 200 * 4];
        let crop_row127 = &crop.pixels[63 * 200 * 4..64 * 200 * 4];
        assert!(
            full_row127.as_chunks::<4>().0.iter().any(|p| p[0] < 255),
            "expected glyph coverage on row 127"
        );
        assert_eq!(full_row127, crop_row127);
    }

    #[test]
    fn complex_snapshot_nested_form_stroked_text_matches_direct() {
        // Page -> Form A (/FA Do) -> Form B (/FB Do) with fill-and-stroke text (2 Tr)
        // at a fractional baseline.
        let page_content = "q /FA Do Q\n";
        let form_a = "q /FB Do Q\n";
        let form_b = "0 g 1 0 0 RG 1.2 w BT /F 24 Tf 2 Tr 20 100.37 Td (Stroked!) Tj ET\n";
        let bytes = build_test_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 240 200] /Resources << /XObject << /FA 4 0 R >> >> >>".into(),
            "<< /Type /Page /Parent 2 0 R /Contents 7 0 R >>".into(),
            format!(
                "<< /Type /XObject /Subtype /Form /BBox [0 0 240 200] /Resources << /XObject << /FB 5 0 R >> >> /Length {} >>\nstream\n{form_a}\nendstream",
                form_a.len()
            ),
            format!(
                "<< /Type /XObject /Subtype /Form /BBox [0 0 240 200] /Resources << /Font << /F 6 0 R >> >> /Length {} >>\nstream\n{form_b}\nendstream",
                form_b.len()
            ),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
            format!(
                "<< /Length {} >>\nstream\n{page_content}\nendstream",
                page_content.len()
            ),
        ]);
        let doc = Document::new(bytes).unwrap();
        let snap = doc.snapshot(0, doc.page_size(0).to_rect(), 360).unwrap();
        let direct = render_direct(&doc, 0, 360, false);
        let max_diff = snap
            .pixels
            .iter()
            .zip(&direct)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0);
        assert!(max_diff <= 1, "max channel diff was {max_diff}");
    }

    #[test]
    fn incremental_scroll_gap_after_complex_page_clears_to_gray() {
        // 200px viewport, two 150x200 pages where page 0 is complex (Multiply ExtGState).
        // Scroll so page 0 ends at row 196 (next page still outside at y=208), then
        // scroll down 4px: newly exposed rows 196..200 are gap and must clear to gray,
        // NOT white, even though complex page 0 still covers >50% of the viewport.
        let p0 = "q /GM gs 0.2 0.4 0.8 rg 0 0 150 200 re f Q\n";
        let p1 = "0.8 0.2 0.2 rg 0 0 150 200 re f\n";
        let bytes = build_test_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 150 200] /Resources << /ExtGState << /GM << /BM /Multiply >> >> >> >>".into(),
            "<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>".into(),
            "<< /Type /Page /Parent 2 0 R /Contents 6 0 R >>".into(),
            format!("<< /Length {} >>\nstream\n{p0}\nendstream", p0.len()),
            format!("<< /Length {} >>\nstream\n{p1}\nendstream", p1.len()),
        ]);

        let mut live = CpuViewer::new(Document::new(bytes.clone()).unwrap());
        live.resize(150, 200);
        live.scroll_by(vello::kurbo::Vec2::new(0.0, 4.0));
        let _ = live.render().unwrap();
        live.scroll_by(vello::kurbo::Vec2::new(0.0, 4.0));
        let scrolled = live.render().unwrap().to_vec();

        let mut cold = CpuViewer::new(Document::new(bytes).unwrap());
        cold.resize(150, 200);
        cold.scroll_by(vello::kurbo::Vec2::new(0.0, 8.0));
        let fresh = cold.render().unwrap().to_vec();

        // Rows 192..200 are entirely in the gray page gap (82, 82, 82, 255).
        for row in 192..200 {
            let line = &scrolled[row * 150 * 4..(row + 1) * 150 * 4];
            assert!(
                line.as_chunks::<4>()
                    .0
                    .iter()
                    .all(|&px| px == [82, 82, 82, 255]),
                "row {row} was not gray gap"
            );
        }
        assert_eq!(scrolled, fresh);
    }

    #[test]
    fn fractional_margin_scroll_across_next_page_matches_cold() {
        // Matches web/smoke.mjs "fractional margin on next page": scrolling a
        // 100.5pt-wide page so the next page enters the 150x200 viewport flips
        // `white_clear` from true to false and must match a cold render exactly.
        let p0 =
            "1 0 0 rg 0 0 100 100 re f 0 g 4 50 92 0.4 re f BT /F 10 Tf 4 70.3 Td (Page) Tj ET";
        let p1 =
            "0 0 1 rg 0 0 100 100 re f 0 g 4 50 92 0.4 re f BT /F 10 Tf 4 70.3 Td (Page) Tj ET";
        let bytes = build_test_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 100.5 300] /Resources << /Font << /F 7 0 R >> >> >>".into(),
            "<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>".into(),
            "<< /Type /Page /Parent 2 0 R /Contents 6 0 R >>".into(),
            format!("<< /Length {} >>\nstream\n{p0}\nendstream", p0.len()),
            format!("<< /Length {} >>\nstream\n{p1}\nendstream", p1.len()),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
        ]);

        let mut view = CpuViewer::new(Document::new(bytes.clone()).unwrap());
        view.resize(150, 200);
        view.scroll_by(vello::kurbo::Vec2::new(0.0, 100.0));
        let _ = view.render().unwrap();
        view.scroll_by(vello::kurbo::Vec2::new(0.0, 20.0));
        let reused = view.render().unwrap().to_vec();

        view.open(Document::new(bytes).unwrap());
        view.scroll_by(vello::kurbo::Vec2::new(0.0, 120.0));
        let cold = view.render().unwrap().to_vec();

        assert_eq!(reused, cold);
    }

    #[test]
    fn complex_snapshot_tiling_pattern_stroked_text_matches_direct() {
        // Fill-and-stroke text (2 Tr) at a fractional origin inside a tiling pattern cell.
        let pattern_cell = "0 g 1 0 0 RG 1.2 w BT /F 18 Tf 2 Tr 4 12.37 Td (Pat!) Tj ET\n";
        let page_content = "q /Pattern cs /P1 scn 0 0 200 120 re f Q\n";
        let bytes = build_test_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 120] /Resources << /Pattern << /P1 4 0 R >> >> >>".into(),
            "<< /Type /Page /Parent 2 0 R /Contents 6 0 R >>".into(),
            format!(
                "<< /Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 60 40] /XStep 60 /YStep 40 /Resources << /Font << /F 5 0 R >> >> /Length {} >>\nstream\n{pattern_cell}\nendstream",
                pattern_cell.len()
            ),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
            format!(
                "<< /Length {} >>\nstream\n{page_content}\nendstream",
                page_content.len()
            ),
        ]);
        let doc = Document::new(bytes).unwrap();
        let snap = doc.snapshot(0, doc.page_size(0).to_rect(), 300).unwrap();
        let direct = render_direct(&doc, 0, 300, false);
        let max_diff = snap
            .pixels
            .iter()
            .zip(&direct)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0);
        assert!(max_diff <= 1, "max channel diff was {max_diff}");
    }

    #[test]
    fn complex_type3_extgstate_font_stroked_text_matches_direct() {
        // An image XObject makes the page complex up front, then an ExtGState /Font
        // selects a Type 3 font whose glyph procedure draws fill-and-stroke text
        // (2 Tr) at a fractional baseline. Both Document::snapshot and CpuViewer
        // must keep fill and stroke aligned without any pre-scan.
        let char_proc = "500 0 d0 0 g 1 0 0 RG 1.2 w BT /F1 20 Tf 2 Tr 0 0.37 Td (T3!) Tj ET\n";
        let page_content = "q 10 0 0 10 4 4 cm /Im1 Do Q\n\
                            q /GSFont gs BT 20 40.29 Td (a) Tj ET Q\n";
        let img = [20u8, 80, 160];
        let bytes = {
            let mut objects: Vec<Vec<u8>> = vec![
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 120] /Resources << /XObject << /Im1 4 0 R >> /ExtGState << /GSFont 5 0 R >> >> >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /Contents 9 0 R >>".to_vec(),
            ];
            let mut im = b"<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Length 3 >>\nstream\n".to_vec();
            im.extend_from_slice(&img);
            im.extend_from_slice(b"\nendstream");
            objects.push(im);
            // 5: ExtGState selecting Type 3 font (obj 6) at size 1.0
            objects.push(b"<< /Type /ExtGState /Font [6 0 R 1] >>".to_vec());
            // 6: Type 3 font whose /a CharProc draws fill-and-stroke text with /F1
            objects.push(
                b"<< /Type /Font /Subtype /Type3 /FontBBox [0 0 1000 1000] /FontMatrix [1 0 0 1 0 0] /CharProcs << /a 7 0 R >> /Encoding << /Type /Encoding /Differences [97 /a] >> /FirstChar 97 /LastChar 97 /Widths [500] /Resources << /Font << /F1 8 0 R >> >> >>".to_vec(),
            );
            objects.push(
                format!(
                    "<< /Length {} >>\nstream\n{char_proc}\nendstream",
                    char_proc.len()
                )
                .into_bytes(),
            );
            objects.push(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec());
            objects.push(
                format!(
                    "<< /Length {} >>\nstream\n{page_content}\nendstream",
                    page_content.len()
                )
                .into_bytes(),
            );

            let mut pdf = b"%PDF-1.7\n".to_vec();
            let mut xref = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
            for (i, obj) in objects.iter().enumerate() {
                xref.push_str(&format!("{:010} 00000 n \n", pdf.len()));
                pdf.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
                pdf.extend_from_slice(obj);
                pdf.extend_from_slice(b"\nendobj\n");
            }
            let xref_pos = pdf.len();
            pdf.extend_from_slice(xref.as_bytes());
            pdf.extend_from_slice(
                format!(
                    "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
                    objects.len() + 1
                )
                .as_bytes(),
            );
            pdf
        };

        let doc = Document::new(bytes.clone()).unwrap();
        let snap = doc.snapshot(0, doc.page_size(0).to_rect(), 300).unwrap();
        let direct_snap = render_direct(&doc, 0, 300, false);
        assert!(
            snap.pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[0] > 180 && p[1] < 80),
            "expected stroked red text inside Type 3 glyph"
        );
        let max_diff = snap
            .pixels
            .iter()
            .zip(&direct_snap)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0);
        assert!(max_diff <= 1, "snapshot max channel diff was {max_diff}");

        let mut viewer = CpuViewer::new(Document::new(bytes).unwrap());
        viewer.resize(300, 180);
        viewer.zoom_to(1.5, vello::kurbo::Point::ZERO);
        let frame = viewer.render().unwrap();
        let max_diff_cpu = frame
            .iter()
            .zip(&direct_snap)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0);
        assert!(
            max_diff_cpu <= 1,
            "CpuViewer max channel diff was {max_diff_cpu}"
        );
    }

    #[test]
    fn render_vello_into_restores_padding_when_cancelled() {
        let width: u16 = 63;
        let height: u16 = 47;
        let row_bytes = usize::from(width) * 4;
        let stride = row_bytes + 68;
        let mut ctx = hayro::vello_cpu::RenderContext::new(width, height);
        let mut resources = hayro::vello_cpu::Resources::new();
        ctx.set_paint(Color::from_rgb8(20, 80, 160));
        ctx.fill_rect(&Rect::new(0.0, 0.0, f64::from(width), f64::from(height)));
        ctx.flush();

        let mut dst = vec![0u8; stride * usize::from(height)];
        for y in 0..usize::from(height) {
            for (i, b) in dst[y * stride + row_bytes..(y + 1) * stride]
                .iter_mut()
                .enumerate()
            {
                *b = ((y.wrapping_mul(37) ^ i.wrapping_mul(13) ^ 0x5A) & 0xFF) as u8;
            }
        }

        let token = CancelToken::new();
        token.cancel();
        let err = render_vello_into(
            &mut ctx,
            &mut resources,
            width,
            height,
            &mut dst,
            stride,
            PixelFormat::Bgra8,
            Color::WHITE,
            Some(&token),
        )
        .unwrap_err();
        assert_eq!(err, SnapshotError::Cancelled);

        for y in 0..usize::from(height) {
            for (i, &b) in dst[y * stride + row_bytes..(y + 1) * stride]
                .iter()
                .enumerate()
            {
                let expected = ((y.wrapping_mul(37) ^ i.wrapping_mul(13) ^ 0x5A) & 0xFF) as u8;
                assert_eq!(b, expected, "padding byte clobbered at row={y} offset={i}");
            }
        }
    }
}
