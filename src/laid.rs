//! Documents of every format but PDF: a [`Source`] of pages and what drawing
//! its display lists needs.
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};

use feuillet_page::{
    DisplayList, GlyphRun, ImageOp, Op, Part, PathPaint, PixelRect, Raster, RunGlyph, Source,
};
use hayro::vello_cpu::{
    Image as CpuImage, ImageSource, PixelMetadata, Pixmap, RenderContext,
    peniko::{ImageAlphaType as CpuAlphaType, ImageQuality as CpuQuality, ImageSampler},
};
use rustc_hash::FxHashMap;
use vello::Scene;
use vello::kurbo::{Affine, BezPath, Rect, Shape, Stroke};
use vello::peniko::{
    Blob, Color, Fill, ImageAlphaType, ImageBrush, ImageData, ImageFormat, ImageQuality,
};

use crate::build::{Drawing, Page};
use crate::cache::SnapshotCache;
use crate::coverage::GlyphCache;
use crate::device::{HINTED_SIZES, UNITS_PER_EM};
use crate::fonts::{Faces, FontGlyph};
use crate::theme::Theme;

/// What documents relaid from one file share: opened fonts and decoded
/// pixels.
#[derive(Default)]
pub(crate) struct Shared {
    pub faces: Faces,
    rasters: Rasters,
}

/// Glyph outlines in page points with their bounds, by face key and glyph.
type OutlineMap = FxHashMap<(u128, u32), Option<Arc<(BezPath, Rect)>>>;

pub(crate) struct Laid {
    pub source: Arc<dyn Source>,
    /// The file as opened.
    pub bytes: Arc<[u8]>,
    pub shared: Arc<Shared>,
    pub theme: Option<Theme>,
    drawings: Mutex<VecDeque<(usize, Arc<DisplayList>)>>,
    outlines: Mutex<OutlineMap>,
    pub snapshots: SnapshotCache,
    pub snapshot_state: Mutex<SnapshotState>,
}

/// Pages and caches for snapshots, as `OwnedSourceCache` keeps them for a PDF.
#[derive(Default)]
pub(crate) struct SnapshotState {
    pub pages: FxHashMap<usize, Drawing>,
    pub glyphs: GlyphCache,
}

// SAFETY: what keeps these from being `Send` is hayro's: the `Rc` inside the
// glyph cache's `HintingCache` and PDF glyphs on pages. A display list's page
// holds only font glyphs, so the hinting cache is never used or cloned out,
// and the state is only reached through its mutex, one thread at a time.
unsafe impl Send for SnapshotState {}

const MAX_DRAWINGS: usize = 24;
const MAX_OUTLINES: usize = 8192;

/// A page's edges moved to whole pixels.
pub(crate) fn whole(paper: Rect) -> Rect {
    Rect::new(
        paper.x0.round(),
        paper.y0.round(),
        paper.x1.round(),
        paper.y1.round(),
    )
}

impl Laid {
    pub(crate) fn new(
        source: Arc<dyn Source>,
        bytes: Arc<[u8]>,
        shared: Arc<Shared>,
        theme: Option<Theme>,
    ) -> Self {
        Self {
            source,
            bytes,
            shared,
            theme,
            drawings: Mutex::default(),
            outlines: Mutex::default(),
            snapshots: SnapshotCache::default(),
            snapshot_state: Mutex::default(),
        }
    }

    /// A page's display list, kept for the pages drawn last.
    pub(crate) fn drawing(&self, page: usize) -> Arc<DisplayList> {
        if let Ok(mut drawings) = self.drawings.lock()
            && let Some(i) = drawings.iter().position(|(p, _)| *p == page)
        {
            let entry = drawings.remove(i).unwrap();
            let list = entry.1.clone();
            drawings.push_back(entry);
            return list;
        }
        let list = self.source.drawing(page);
        let list = Arc::new(match self.theme {
            Some(theme) => theme.list(list),
            None => list,
        });
        if let Ok(mut drawings) = self.drawings.lock() {
            if drawings.len() >= MAX_DRAWINGS {
                drawings.pop_front();
            }
            drawings.push_back((page, list.clone()));
        }
        list
    }

    /// What pages are drawn on.
    pub(crate) fn color(&self) -> Color {
        self.theme.map_or(Color::WHITE, |theme| {
            let [r, g, b] = theme.paper;
            Color::from_rgb8(r, g, b)
        })
    }

    /// What a page draws in front of its backgrounds and borders.
    pub(crate) fn ink(&self, page: usize) -> DisplayList {
        let list = self.source.ink(page);
        match self.theme {
            Some(theme) => theme.list(list),
            None => list,
        }
    }

    /// The parts of a page that a new layout moves.
    pub(crate) fn parts(&self, page: usize) -> Vec<Part> {
        let mut parts = self.source.parts(page);
        if let Some(theme) = self.theme {
            for part in &mut parts {
                *part = theme.part(*part);
            }
        }
        parts
    }

    /// Starts drawing a frame, or a snapshot or scene of one page.
    pub(crate) fn new_frame(&self) {
        self.shared.rasters.new_frame();
    }

    /// A page's drawing for the coverage rasterizer.
    pub(crate) fn read(&self, page: usize) -> Drawing {
        Page::from_list(&self.drawing(page), &self.shared.faces)
    }

    /// The pixels a page fills under `to_device`, drawn on its own: whole
    /// ones, since one half covered at an edge would show as a line where
    /// pages meet.
    pub(crate) fn paper(&self, page: usize, to_device: Affine) -> Rect {
        whole(to_device.transform_rect_bbox(self.source.page_size(page).to_rect()))
    }

    /// Draws a page's display list onto `canvas`, with `to_device` from page
    /// points to its pixels. Only what falls in `visible`, in pixels, needs to
    /// be drawn; pictures are decoded for it at the resolution shown. Nothing
    /// is drawn outside `paper`, the pixels the page fills.
    pub(crate) fn paint(
        &self,
        page: usize,
        canvas: &mut impl Canvas,
        to_device: Affine,
        paper: Rect,
        visible: Rect,
    ) {
        self.paint_list(&self.drawing(page).ops, canvas, to_device, paper, visible);
    }

    /// Draws a display list's ops as [`Laid::paint`] does a page's.
    pub(crate) fn paint_list(
        &self,
        ops: &[Op],
        canvas: &mut impl Canvas,
        to_device: Affine,
        paper: Rect,
        visible: Rect,
    ) {
        canvas.push_clip(paper, Affine::IDENTITY);
        // Clips the list opens, so that one it doesn't close, or closes
        // twice, can't undo the page's.
        let mut depth = 0usize;
        for op in ops {
            match op {
                Op::Glyphs(run) => self.paint_run(run, canvas, to_device),
                Op::Rect { rect, color } => {
                    canvas.fill(&rect.to_path(0.1), to_device, *color, Fill::NonZero)
                }
                Op::Path(path) => match &path.paint {
                    PathPaint::Fill(rule) => {
                        canvas.fill(&path.path, to_device * path.transform, path.color, *rule)
                    }
                    PathPaint::Stroke(stroke) => {
                        let transform = to_device * path.transform;
                        let stroke = crate::device::listed_stroke(stroke, transform);
                        canvas.stroke(&path.path, transform, path.color, &stroke)
                    }
                },
                Op::Image(image) => {
                    for piece in self.shared.rasters.pieces(image, to_device, visible) {
                        canvas.image(&piece, to_device * image.transform * piece.transform);
                    }
                }
                Op::PushClip(rect) => {
                    canvas.push_clip(*rect, to_device);
                    depth += 1;
                }
                Op::PopClip if depth > 0 => {
                    canvas.pop_clip();
                    depth -= 1;
                }
                Op::PopClip => {}
            }
        }
        for _ in 0..=depth {
            canvas.pop_clip();
        }
    }

    fn paint_run(&self, run: &GlyphRun, canvas: &mut impl Canvas, to_device: Affine) {
        let Some(face) = self.shared.faces.face(&run.font, &run.coords) else {
            return;
        };
        let [a, b, c, d, ..] = (to_device * run.transform).as_coeffs();
        let upright = b == 0. && c == 0. && run.skew == 0. && a > 0. && d > 0.;
        let ppem = f64::from(run.size) * d;
        let hint = upright && HINTED_SIZES.contains(&ppem);
        for glyph in &run.glyphs {
            let glyph_font = face.glyph(glyph.id);
            let Some(outline) = self.outline(&glyph_font, if hint { ppem as f32 } else { 0. })
            else {
                continue;
            };
            let mut transform = to_device * glyph_transform(run, glyph);
            if hint {
                let [a, b, c, d, e, f] = transform.as_coeffs();
                transform = Affine::new([a, b, c, d, e, f.round()]);
            }
            canvas.fill(&outline.0, transform, run.color, Fill::NonZero);
        }
    }

    fn outline(&self, glyph: &FontGlyph, ppem: f32) -> Option<Arc<(BezPath, Rect)>> {
        let key = (glyph.key(), ppem.to_bits());
        if let Some(found) = self.outlines.lock().ok()?.get(&key) {
            return found.clone();
        }
        let path = if ppem > 0. {
            glyph
                .hinted_outline(ppem)
                .unwrap_or_else(|| glyph.outline())
        } else {
            glyph.outline()
        };
        let outline = (!path.elements().is_empty()).then(|| {
            let bounds = path.bounding_box();
            Arc::new((path, bounds))
        });
        let mut outlines = self.outlines.lock().ok()?;
        if outlines.len() >= MAX_OUTLINES {
            outlines.clear();
        }
        outlines.insert(key, outline.clone());
        outline
    }
}

/// From a glyph's outline (1000 units per em, y up) to the page.
pub(crate) fn glyph_transform(run: &GlyphRun, glyph: &RunGlyph) -> Affine {
    run.transform
        * Affine::translate((f64::from(glyph.x), f64::from(glyph.y)))
        * Affine::scale(f64::from(run.size) / UNITS_PER_EM)
        * Affine::new([1., 0., f64::from(run.skew), -1., 0., 0.])
}

/// Where a display list is drawn by the full renderer: a vello scene or a
/// vello_cpu context.
pub(crate) trait Canvas {
    fn fill(&mut self, path: &BezPath, transform: Affine, color: Color, rule: Fill);
    fn stroke(&mut self, path: &BezPath, transform: Affine, color: Color, stroke: &Stroke);
    /// A decoded piece of a picture, its pixel space taken to the device.
    fn image(&mut self, piece: &Piece, transform: Affine);
    fn push_clip(&mut self, rect: Rect, transform: Affine);
    fn pop_clip(&mut self);
}

impl Canvas for Scene {
    fn fill(&mut self, path: &BezPath, transform: Affine, color: Color, rule: Fill) {
        Scene::fill(self, rule, transform, color, None, path);
    }
    fn stroke(&mut self, path: &BezPath, transform: Affine, color: Color, stroke: &Stroke) {
        Scene::stroke(self, stroke, transform, color, None, path);
    }
    fn image(&mut self, piece: &Piece, transform: Affine) {
        let brush = ImageBrush::new(ImageData {
            data: piece.pixels.clone(),
            format: ImageFormat::Rgba8,
            alpha_type: ImageAlphaType::Alpha,
            width: piece.width,
            height: piece.height,
        })
        .with_quality(ImageQuality::Medium);
        self.draw_image(&brush, transform);
    }
    fn push_clip(&mut self, rect: Rect, transform: Affine) {
        self.push_clip_layer(Fill::NonZero, transform, &rect);
    }
    fn pop_clip(&mut self) {
        self.pop_layer();
    }
}

impl Canvas for RenderContext {
    fn fill(&mut self, path: &BezPath, transform: Affine, color: Color, rule: Fill) {
        self.set_transform(transform);
        self.set_fill_rule(rule);
        self.set_paint(color);
        self.fill_path(path);
    }
    fn stroke(&mut self, path: &BezPath, transform: Affine, color: Color, stroke: &Stroke) {
        self.set_transform(transform);
        self.set_stroke(stroke.clone());
        self.set_paint(color);
        self.stroke_path(path);
    }
    fn image(&mut self, piece: &Piece, transform: Affine) {
        let pixmap = piece.pixmap();
        self.set_transform(transform);
        self.set_paint_transform(Affine::IDENTITY);
        self.set_paint(CpuImage {
            image: ImageSource::Pixmap(pixmap),
            sampler: ImageSampler {
                quality: CpuQuality::Medium,
                ..Default::default()
            },
        });
        self.fill_rect(&Rect::new(
            0.,
            0.,
            f64::from(piece.width),
            f64::from(piece.height),
        ));
    }
    fn push_clip(&mut self, rect: Rect, transform: Affine) {
        self.set_transform(transform);
        self.push_clip_rect(&rect);
    }
    fn pop_clip(&mut self) {
        self.pop_clip();
    }
}

/// A decoded part of a picture.
pub(crate) struct Piece {
    /// RGBA, not premultiplied.
    pixels: Blob<u8>,
    width: u32,
    height: u32,
    /// From the piece's pixels to the raster's. Not to the page: relaid
    /// documents share pieces and may place the picture elsewhere.
    transform: Affine,
    pixmap: OnceLock<Arc<Pixmap>>,
}

impl Piece {
    /// The memory it holds, the CPU renderer's copy of its pixels included.
    fn bytes(&self) -> usize {
        let copies = 1 + usize::from(self.pixmap.get().is_some());
        self.width as usize * self.height as usize * 4 * copies
    }

    /// Its pixels for the CPU renderer, copied the first time.
    fn pixmap(&self) -> Arc<Pixmap> {
        self.pixmap
            .get_or_init(|| {
                Arc::new(Pixmap::from_parts(
                    self.pixels.data().to_vec(),
                    self.width as u16,
                    self.height as u16,
                    PixelMetadata {
                        may_have_transparency: true,
                        alpha_type: CpuAlphaType::Alpha,
                    },
                ))
            })
            .clone()
    }
}

/// Recently decoded pieces of pictures, by what they are a piece of.
#[derive(Default)]
struct Rasters(Mutex<RasterLru>);

#[derive(Default)]
struct RasterLru {
    /// Oldest first, each marked if the current frame draws it.
    pieces: VecDeque<(PieceKey, Arc<Piece>, bool)>,
}

impl RasterLru {
    /// Lets the oldest pieces go until the rest fit [`MAX_RASTER_BYTES`],
    /// keeping those the current frame draws.
    fn trim(&mut self) {
        let mut bytes: usize = self.pieces.iter().map(|(_, piece, _)| piece.bytes()).sum();
        let mut i = 0;
        while bytes > MAX_RASTER_BYTES && i < self.pieces.len() {
            if self.pieces[i].2 {
                i += 1;
            } else if let Some((_, old, _)) = self.pieces.remove(i) {
                bytes -= old.bytes();
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PieceKey {
    raster: u128,
    reduction: u32,
    region: PixelRect,
}

/// How much of the pictures decoded for earlier frames is kept.
#[cfg(not(target_arch = "wasm32"))]
const MAX_RASTER_BYTES: usize = 192 * 1024 * 1024;
#[cfg(target_arch = "wasm32")]
const MAX_RASTER_BYTES: usize = 48 * 1024 * 1024;
/// The largest side decoded at once, within vello's image atlas.
const MAX_PIECE: u32 = 4096;
/// Pieces are cut on a grid this many decoded pixels wide, so scrolling and
/// panning reuse them.
const GRID: u32 = 512;

impl Rasters {
    /// Starts a frame: the pieces the last one drew are no longer kept
    /// beyond the cap.
    fn new_frame(&self) {
        if let Ok(mut lru) = self.0.lock() {
            for entry in &mut lru.pieces {
                entry.2 = false;
            }
            lru.trim();
        }
    }

    /// The part of an image that `visible` (in device pixels) shows, decoded
    /// at the resolution `to_device` (from page points) shows it at, in
    /// pieces of at most [`MAX_PIECE`] pixels a side.
    fn pieces(&self, image: &ImageOp, to_device: Affine, visible: Rect) -> Vec<Arc<Piece>> {
        let raster = &image.raster;
        let (width, height) = raster.size();
        if width == 0 || height == 0 {
            return Vec::new();
        }
        let to_pixels = to_device * image.transform;
        let [a, b, c, d, ..] = to_pixels.as_coeffs();
        let shown = a.hypot(b).max(c.hypot(d));
        if !shown.is_finite() || shown <= 0. || to_pixels.determinant() == 0. {
            return Vec::new();
        }
        let area = to_pixels
            .inverse()
            .transform_rect_bbox(visible)
            .intersect(Rect::new(0., 0., width.into(), height.into()));
        if area.is_zero_area() || !area.is_finite() {
            return Vec::new();
        }
        // The coarsest power of two that still has a pixel per pixel shown:
        // the transform alone decides it.
        let mut reduction = 1u32;
        while reduction < 1 << 12 && f64::from(reduction * 2) * shown <= 1. {
            reduction *= 2;
        }
        let cell = GRID * reduction;
        let (x0, y0) = (
            (area.x0.max(0.) as u32 / cell) * cell,
            (area.y0.max(0.) as u32 / cell) * cell,
        );
        let x1 = (area.x1.ceil() as u32)
            .div_ceil(cell)
            .saturating_mul(cell)
            .min(width);
        let y1 = (area.y1.ceil() as u32)
            .div_ceil(cell)
            .saturating_mul(cell)
            .min(height);
        // Cut on a grid of MAX_PIECE decoded pixels, a multiple of GRID.
        let tile = MAX_PIECE.saturating_mul(reduction);
        let mut pieces = Vec::new();
        let mut decoded = Vec::new();
        let mut y = y0;
        while y < y1 {
            let bottom = ((y / tile).saturating_add(1)).saturating_mul(tile).min(y1);
            let mut x = x0;
            while x < x1 {
                let right = ((x / tile).saturating_add(1)).saturating_mul(tile).min(x1);
                let part = PixelRect {
                    x,
                    y,
                    width: right - x,
                    height: bottom - y,
                };
                if let Some((piece, new)) = self.piece(&**raster, reduction, part) {
                    if let Some(key) = new {
                        decoded.push((key, piece.clone()));
                    }
                    pieces.push(piece);
                }
                x = right;
            }
            y = bottom;
        }
        // The cap decides only which older pieces stay: never the ones this
        // frame draws.
        if let Ok(mut lru) = self.0.lock() {
            for (key, piece) in decoded {
                // Another renderer may have decoded it meanwhile.
                if let Some(kept) = lru.pieces.iter_mut().find(|(kept, ..)| *kept == key) {
                    kept.2 = true;
                } else {
                    lru.pieces.push_back((key, piece, true));
                }
            }
            lru.trim();
        }
        pieces
    }

    /// A region of a picture decoded at `reduction`: from the cache if it was
    /// decoded lately, or decoded now with the key to keep it under.
    fn piece(
        &self,
        raster: &dyn Raster,
        reduction: u32,
        region: PixelRect,
    ) -> Option<(Arc<Piece>, Option<PieceKey>)> {
        if region.width == 0 || region.height == 0 {
            return None;
        }
        let key = PieceKey {
            raster: raster.key(),
            reduction,
            region,
        };
        if let Ok(mut lru) = self.0.lock()
            && let Some(i) = lru.pieces.iter().position(|(k, _, _)| *k == key)
        {
            let mut entry = lru.pieces.remove(i).unwrap();
            entry.2 = true;
            let piece = entry.1.clone();
            lru.pieces.push_back(entry);
            return Some((piece, None));
        }

        let decoded = reduction.min(raster.max_reduction().max(1));
        let decoded = 1 << decoded.ilog2();
        let mut pixels = Vec::new();
        let (w, h) = raster.render(region, decoded, &mut pixels)?;
        if (w, h)
            != (
                region.width.div_ceil(decoded),
                region.height.div_ceil(decoded),
            )
            || pixels.len() != w as usize * h as usize * 4
        {
            return None;
        }
        let (pixels, w, h) = shrink(pixels, w, h, reduction / decoded);
        let piece = Arc::new(Piece {
            transform: Affine::translate((f64::from(region.x), f64::from(region.y)))
                * Affine::scale_non_uniform(
                    f64::from(region.width) / f64::from(w),
                    f64::from(region.height) / f64::from(h),
                ),
            pixels: Blob::new(Arc::new(pixels)),
            width: w,
            height: h,
            pixmap: OnceLock::new(),
        });
        Some((piece, Some(key)))
    }
}

/// Averages `factor` by `factor` blocks of straight RGBA pixels, weighting
/// colour by alpha.
fn shrink(pixels: Vec<u8>, width: u32, height: u32, factor: u32) -> (Vec<u8>, u32, u32) {
    if factor <= 1 {
        return (pixels, width, height);
    }
    let (w, h) = (width.div_ceil(factor), height.div_ceil(factor));
    let mut out = vec![0u8; w as usize * h as usize * 4];
    for y in 0..h {
        for x in 0..w {
            let mut sum = [0u64; 4];
            let mut count = 0u64;
            for sy in y * factor..((y + 1) * factor).min(height) {
                for sx in x * factor..((x + 1) * factor).min(width) {
                    let p = &pixels[(sy as usize * width as usize + sx as usize) * 4..][..4];
                    let alpha = u64::from(p[3]);
                    for (s, &v) in sum.iter_mut().zip(&p[..3]) {
                        *s += u64::from(v) * alpha;
                    }
                    sum[3] += alpha;
                    count += 1;
                }
            }
            let o = &mut out[(y as usize * w as usize + x as usize) * 4..][..4];
            for (o, s) in o.iter_mut().zip(&sum[..3]) {
                if let Some(v) = (s + sum[3] / 2).checked_div(sum[3]) {
                    *o = v as u8;
                }
            }
            o[3] = ((sum[3] + count / 2) / count.max(1)) as u8;
        }
    }
    (out, w, h)
}

#[cfg(test)]
mod tests {
    use feuillet_page::{Destination, Format, Link, Location, OutlineEntry, TextLayer};
    use hayro::vello_cpu::{PixmapMut, RasterizerSettings, TargetInit};
    use vello::kurbo::Size;

    use super::*;
    use crate::cache::ContextGuard;

    /// A 100 point square page whose rectangle runs off its right edge.
    struct Spill;

    impl Source for Spill {
        fn format(&self) -> Format {
            Format::Markdown
        }
        fn page_count(&self) -> usize {
            1
        }
        fn page_size(&self, _: usize) -> Size {
            Size::new(100., 100.)
        }
        fn drawing(&self, _: usize) -> DisplayList {
            DisplayList {
                ops: vec![Op::Rect {
                    rect: Rect::new(50., 40., 150., 60.),
                    color: Color::BLACK,
                }],
            }
        }
        fn text(&self, _: usize) -> TextLayer {
            TextLayer::default()
        }
        fn links(&self, _: usize) -> Vec<Link> {
            Vec::new()
        }
        fn outline(&self) -> Vec<OutlineEntry> {
            Vec::new()
        }
        fn locate(&self, _: usize, _: f64) -> Location {
            Location::default()
        }
        fn resolve(&self, _: Location) -> Destination {
            Destination {
                page: 0,
                point: None,
            }
        }
    }

    /// Painted onto a canvas wider than the page, as the GPU viewer and
    /// `page_scene` do, nothing shows past the page's edge.
    #[test]
    fn paints_only_the_page() {
        let laid = Laid::new(
            Arc::new(Spill),
            Arc::from([].as_slice()),
            Arc::default(),
            None,
        );
        let mut guard = ContextGuard::checkout(200, 100);
        let (ctx, resources) = guard.parts();
        let paper = laid.paper(0, Affine::IDENTITY);
        laid.paint(
            0,
            ctx,
            Affine::IDENTITY,
            paper,
            Rect::new(0., 0., 200., 100.),
        );
        ctx.flush();
        let mut pixels = vec![0u8; 200 * 100 * 4];
        ctx.render_with(
            PixmapMut::new(200, 100, bytemuck::cast_slice_mut(&mut pixels)).unwrap(),
            resources,
            RasterizerSettings {
                target_init: TargetInit::Clear(Color::WHITE),
                ..Default::default()
            },
        );
        let at = |x: usize| pixels[(50 * 200 + x) * 4];
        assert_eq!((at(90), at(110)), (0, 255));
    }

    /// A picture that records the reductions it is decoded at.
    struct Large(Mutex<Vec<u32>>);

    impl Raster for Large {
        fn size(&self) -> (u32, u32) {
            (7000, 4000)
        }
        fn key(&self) -> u128 {
            0x1a
        }
        fn max_reduction(&self) -> u32 {
            1
        }
        fn render(
            &self,
            region: PixelRect,
            reduction: u32,
            out: &mut Vec<u8>,
        ) -> Option<(u32, u32)> {
            self.0.lock().unwrap().push(reduction);
            let (w, h) = (
                region.width.div_ceil(reduction),
                region.height.div_ceil(reduction),
            );
            out.resize(w as usize * h as usize * 4, 255);
            Some((w, h))
        }
    }

    /// Shown pixel for pixel, a picture is decoded in full however much of
    /// it is in view, even more than the cache keeps.
    #[test]
    fn decodes_at_the_shown_resolution_whatever_the_size() {
        let large = Arc::new(Large(Mutex::default()));
        let image = ImageOp {
            raster: large.clone(),
            transform: Affine::IDENTITY,
        };
        let rasters = Rasters::default();
        let visible = Rect::new(0., 0., 7000., 4000.);
        let pieces = rasters.pieces(&image, Affine::IDENTITY, visible);
        let decoded: usize = pieces.iter().map(|p| p.bytes()).sum();
        assert!(decoded > MAX_RASTER_BYTES / 2);
        assert_eq!(decoded, 7000 * 4000 * 4);
        assert!(large.0.lock().unwrap().iter().all(|&r| r == 1));
        assert!(pieces.iter().all(|p| p.width.max(p.height) <= MAX_PIECE));
    }

    /// The pieces a frame drew are kept beyond the cap only until the next
    /// frame, with the CPU renderer's copies counted.
    #[test]
    fn keeps_a_frames_pieces_beyond_the_cap_for_that_frame() {
        let total = |rasters: &Rasters| -> usize {
            let lru = rasters.0.lock().unwrap();
            lru.pieces.iter().map(|(_, piece, _)| piece.bytes()).sum()
        };
        let image = ImageOp {
            raster: Arc::new(Large(Mutex::default())),
            transform: Affine::IDENTITY,
        };
        let rasters = Rasters::default();
        let visible = Rect::new(0., 0., 7000., 4000.);
        // Drawn by the CPU renderer: two copies, over the cap.
        for piece in rasters.pieces(&image, Affine::IDENTITY, visible) {
            piece.pixmap();
        }
        assert!(total(&rasters) > MAX_RASTER_BYTES);
        // A frame that draws no pictures keeps nothing beyond the cap.
        rasters.new_frame();
        assert!(total(&rasters) <= MAX_RASTER_BYTES);
    }
}
