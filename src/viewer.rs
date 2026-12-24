use crate::build::{Origin, Pages};
use crate::document::Content;
use crate::{
    Destination, Document, Edit, LayoutOptions, Location, coverage::Coverage, gpu::Compositor,
};
use rustc_hash::FxHashMap;
use std::ops::Range;
use vello::kurbo::{Affine, Point, Rect, Size, Vec2};
use vello::peniko::{Color, Fill};
use vello::{AaConfig, AaSupport, RenderParams, Renderer, RendererOptions, Scene, wgpu};

/// The space between two pages, in points.
const GAP: f64 = 12.0;
/// Smallest supported number of physical pixels per point.
pub const MIN_ZOOM: f64 = 0.05;
/// Largest supported number of physical pixels per point.
pub const MAX_ZOOM: f64 = 64.0;
const BACKGROUND: Color = Color::from_rgb8(0x52, 0x52, 0x52);

/// Layout and input shared by the GPU and CPU viewers. All coordinates are physical pixels.
pub struct Viewport<T> {
    pub(crate) backend: T,
    pub(crate) coverage: Coverage,
    pub(crate) document: Document,
    /// Started on first use; releases the shown PDF before `set_layer` so the
    /// document can reuse its arena tail without restarting the worker thread.
    drawings: Option<Pages>,
    pages: Vec<Rect>,
    extent: Size,
    pub(crate) size: (u32, u32),
    zoom: f64,
    scroll: Vec2,
    shown: Option<((u32, u32), f64, Vec2)>,
    /// The location last gone to, by a relayout or a `go_to`, kept until
    /// the user scrolls or zooms the view so that the next relayout starts
    /// from it, not from where the end of the document clamped the view.
    anchor: Option<Location>,
}

fn edit_page(edit: &Edit) -> usize {
    match edit {
        Edit::Add { page, .. } | Edit::Replace { page, .. } | Edit::Remove { page, .. } => *page,
    }
}

impl<T> Viewport<T> {
    pub(crate) fn with_backend(document: Document, backend: T) -> Self {
        let (pages, extent) = column(&document);
        Self {
            backend,
            coverage: Coverage::default(),
            document,
            drawings: None,
            pages,
            extent,
            size: (1, 1),
            zoom: 1.,
            scroll: Vec2::ZERO,
            shown: None,
            anchor: None,
        }
    }
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// The document shown, with its layer.
    pub fn document(&self) -> &Document {
        &self.document
    }

    /// Replaces the document's layer as [`Document::set_layer`] does and drops
    /// cached drawings for the pages whose annotations changed.
    pub(crate) fn relayer(&mut self, edits: &[crate::Edit]) -> Result<(), crate::EditError> {
        let Content::Pdf(pdf) = &mut self.document.content else {
            return self.document.set_layer(edits);
        };
        let mut dirty_pages: Vec<usize> = pdf
            .layer
            .edits
            .iter()
            .chain(edits.iter())
            .map(edit_page)
            .collect();
        dirty_pages.sort_unstable();
        dirty_pages.dedup();

        // Release the shown PDF first so the document can reuse its arena tail.
        if let Some(ref mut drawings) = self.drawings {
            drawings.release_pdf();
        }
        self.coverage.invalidate();
        self.shown = None;
        let result = pdf.set_layer(edits);
        if let Some(ref mut drawings) = self.drawings {
            drawings.set_pdf(pdf.pdf.clone(), Some(dirty_pages));
        }
        result
    }

    /// Shows another document from its first page, at the same zoom.
    pub(crate) fn replace(&mut self, document: Document) {
        (self.pages, self.extent) = column(&document);
        self.drawings = None;
        self.document = document;
        self.shown = None;
        self.scroll = Vec2::ZERO;
        self.anchor = None;
    }

    /// Sets the size of the viewport, and so of the rendered texture, in pixels.
    pub fn resize(&mut self, width: u32, height: u32) {
        self.size = (width.max(1), height.max(1));
        self.clamp_scroll();
    }

    /// Pixels per point.
    pub fn zoom(&self) -> f64 {
        self.zoom
    }

    /// Zooms so that what is under `anchor`, a point of the viewport in pixels, stays there.
    pub fn zoom_to(&mut self, zoom: f64, anchor: Point) {
        if !zoom.is_finite() || !anchor.is_finite() {
            return;
        }
        let zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        // Recomputing the scroll for the same zoom only adds rounding, which
        // can move a half-pixel origin by a whole pixel.
        if zoom == self.zoom {
            return;
        }
        let under_anchor = (anchor.to_vec2() - self.logical_origin()) / self.zoom;
        self.moving(|v| {
            v.zoom = zoom;
            v.scroll = under_anchor * zoom - anchor.to_vec2();
        });
    }

    /// Zooms so that the widest page fills the viewport's width.
    pub fn fit_width(&mut self) {
        if self.extent.width > 0.0 {
            self.zoom_to(f64::from(self.size.0) / self.extent.width, Point::ZERO);
        }
    }

    /// Scrolls by a distance in pixels.
    pub fn scroll_by(&mut self, delta: Vec2) {
        if !delta.is_finite() {
            return;
        }
        self.moving(|v| v.scroll += delta);
    }

    /// The page at the middle of the viewport.
    pub fn page(&self) -> usize {
        let middle = (f64::from(self.size.1) / 2.0 - self.origin().y) / self.zoom;
        self.pages
            .partition_point(|page| page.y1 < middle)
            .min(self.pages.len().saturating_sub(1))
    }

    /// Scrolls a page's top edge to the top of the viewport.
    pub fn go_to(&mut self, page: usize) {
        self.go_to_destination(Destination { page, point: None });
    }

    /// The location of what is at the top of the viewport, to come back to
    /// with [`Viewport::go_to_location`], also after a relayout.
    pub fn location(&self) -> Location {
        // Unrounded, so that a location gone to reads back the same.
        let top = -self.logical_origin().y / self.zoom;
        let page = self
            .pages
            .partition_point(|page| page.y1 <= top)
            .min(self.pages.len().saturating_sub(1));
        let y0 = self.pages.get(page).map_or(0., |p| p.y0);
        self.document.locate(page, (top - y0).max(0.))
    }

    /// Scrolls a destination to the top of the viewport: its point, or the
    /// top of its page. A point left or right of the viewport is brought to
    /// its left edge; one already in view keeps its place across. A
    /// relayout keeps the destination at the top until the user scrolls or
    /// zooms.
    pub fn go_to_destination(&mut self, to: Destination) {
        if let Some(page) = self.pages.get(to.page) {
            let y = to
                .point
                .map_or(0., |point| point.y.clamp(0., page.height()));
            self.scroll.y = (page.y0 + y) * self.zoom;
            if let Some(point) = to.point {
                let x = (page.x0 + point.x.clamp(0., page.width())) * self.zoom
                    + self.logical_origin().x;
                if !(0. ..f64::from(self.size.0)).contains(&x) {
                    self.scroll.x += x;
                }
            }
            self.clamp_scroll();
            self.anchor = Some(self.document.locate(to.page, y));
        }
    }

    /// Scrolls to where a location is in the document shown. A relayout
    /// keeps it at the top until the user scrolls or zooms.
    pub fn go_to_location(&mut self, location: Location) {
        self.go_to_destination(self.document.resolve(location));
        self.anchor = Some(location);
    }

    /// The document laid out on other pages, for [`Viewer::relayout`] and
    /// [`CpuViewer::relayout`](crate::CpuViewer::relayout).
    pub(crate) fn relaid(&self, options: &LayoutOptions) -> Option<(Document, Location)> {
        let location = self.anchor.unwrap_or_else(|| self.location());
        Some((self.document.relaid(options)?, location))
    }

    fn key(&self) -> ((u32, u32), f64, Vec2) {
        (self.size, self.zoom, self.origin())
    }
    /// Whether a successful render has drawn the current viewport.
    pub fn is_final(&self) -> bool {
        self.shown == Some(self.key())
    }

    pub(crate) fn row_shift(&self) -> Option<i32> {
        let (size, zoom, origin) = self.shown?;
        let delta = self.origin() - origin;
        (size == self.size
            && zoom == self.zoom
            && delta.x == 0.
            && delta.y.abs() < f64::from(size.1) / 2.)
            .then_some(delta.y as i32)
    }

    pub(crate) fn finish(&mut self) {
        self.shown = Some(self.key());
    }

    fn place(&self, page: &Rect) -> Rect {
        let corner = self.origin() + (page.origin().to_vec2() * self.zoom).round();
        let mut place = Rect::from_origin_size(corner.to_point(), page.size() * self.zoom);
        // A continuous layout's page ends on the row where the next starts.
        if self.document.is_continuous() {
            place.y1 = self.origin().y + (page.y1 * self.zoom).round();
        }
        place
    }

    pub(crate) fn prepare(&mut self) -> Result<(), crate::RenderError> {
        if self.size.0.max(self.size.1) > 32768
            || u64::from(self.size.0) * u64::from(self.size.1) > 128 * 1024 * 1024
        {
            return Err(crate::RenderError::Size);
        }
        let (_, h) = self.size;
        let visible: Range<usize> = self.pages.partition_point(|p| self.place(p).y1 <= 0.)
            ..self
                .pages
                .partition_point(|p| self.place(p).y0 < f64::from(h));
        let request = crate::build::Request {
            origin: self.origin(),
            size: self.size,
            zoom: self.zoom,
            paper: self.document.paper(),
            visible: visible.map(|i| (i, self.place(&self.pages[i]))).collect(),
        };
        let document = &self.document;
        if let Content::Laid(laid) = &document.content {
            laid.new_frame();
        }
        let drawings = self.drawings.get_or_insert_with(|| {
            Pages::new(match &document.content {
                Content::Pdf(pdf) => Origin::Pdf(pdf.pdf.clone()),
                Content::Laid(laid) => Origin::Laid(laid.clone()),
            })
        });
        self.coverage = drawings.prepare(request, std::mem::take(&mut self.coverage))?;
        Ok(())
    }
    /// Where the column's top left corner falls in the viewport, in whole pixels so that
    /// text keeps its edges. A column smaller than the viewport is centered in it.
    fn origin(&self) -> Vec2 {
        self.logical_origin().round()
    }

    // Preserve fractional motion across small zoom steps. Only presentation
    // snaps to device pixels.
    fn logical_origin(&self) -> Vec2 {
        let along = |viewport: u32, content: f64, scroll: f64| {
            let viewport = f64::from(viewport);
            if content <= viewport {
                (viewport - content) / 2.0
            } else {
                -scroll
            }
        };
        let content = self.extent * self.zoom;
        Vec2::new(
            along(self.size.0, content.width, self.scroll.x),
            along(self.size.1, content.height, self.scroll.y),
        )
    }

    /// Changes the zoom or scroll for the user, keeping them in bounds; the
    /// location kept for a relayout is let go once the view actually moves.
    fn moving(&mut self, change: impl FnOnce(&mut Self)) {
        let before = (self.zoom, self.scroll);
        change(self);
        self.clamp_scroll();
        if (self.zoom, self.scroll) != before {
            self.anchor = None;
        }
    }

    fn clamp_scroll(&mut self) {
        let content = self.extent * self.zoom;
        let furthest = |viewport: u32, content: f64| (content - f64::from(viewport)).max(0.0);
        self.scroll.x = self
            .scroll
            .x
            .clamp(0.0, furthest(self.size.0, content.width));
        self.scroll.y = self
            .scroll
            .y
            .clamp(0.0, furthest(self.size.1, content.height));
    }
}

/// Stacks the pages in a column, each centered on the widest: where each sits and the size of
/// the whole, in points.
fn column(document: &Document) -> (Vec<Rect>, Size) {
    let sizes: Vec<Size> = (0..document.page_count())
        .map(|page| document.page_size(page))
        .collect();
    let width = sizes.iter().map(|size| size.width).fold(0.0, f64::max);
    let gap = if document.is_continuous() { 0.0 } else { GAP };
    let mut y = 0.0;
    let pages = sizes
        .iter()
        .map(|size| {
            let page = Rect::from_origin_size(((width - size.width) / 2.0, y), *size);
            y = page.y1 + gap;
            page
        })
        .collect();
    (pages, Size::new(width, (y - gap).max(0.0)))
}

/// A GPU viewer. The host owns the device, queue, and presentation.
pub type Viewer = Viewport<Gpu>;

/// GPU resources owned by a [`Viewer`].
pub struct Gpu {
    compositor: Compositor,
    renderer: Option<Renderer>,
    frame: Option<wgpu::Texture>,
    prev_frame: Option<wgpu::Texture>,
    strip: Option<wgpu::Texture>,
    complex: FxHashMap<usize, (f64, Scene)>,
}

impl Viewer {
    pub fn new(device: &wgpu::Device, document: Document) -> Result<Self, vello::Error> {
        #[cfg(not(target_arch = "wasm32"))]
        let renderer = Some(Renderer::new(
            device,
            RendererOptions {
                antialiasing_support: AaSupport::area_only(),
                ..Default::default()
            },
        )?);
        #[cfg(target_arch = "wasm32")]
        let renderer = None;

        Ok(Self::with_backend(
            document,
            Gpu {
                compositor: Compositor::new(device),
                renderer,
                frame: None,
                prev_frame: None,
                strip: None,
                complex: FxHashMap::default(),
            },
        ))
    }

    pub fn open(&mut self, document: Document) {
        self.backend.complex.clear();
        self.coverage = Coverage::default();
        self.replace(document);
    }

    /// Lays an EPUB or Markdown document out again with `options`, keeping
    /// what is at the top of the viewport there. Returns false, changing
    /// nothing, for a document whose pages are the file's own.
    pub fn relayout(&mut self, options: &LayoutOptions) -> bool {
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
        self.relayer(edits)?;
        self.backend.complex.clear();
        Ok(())
    }

    /// Draw every visible page at the requested zoom, returning a sampleable RGBA8 texture.
    pub fn render(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> Result<&wgpu::Texture, crate::RenderError> {
        let (width, height) = self.size;
        if width.max(height) > device.limits().max_texture_dimension_2d {
            return Err(crate::RenderError::Size);
        }
        if self.is_final()
            && let Some(ref frame) = self.backend.frame
        {
            return Ok(frame);
        }
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let shift = self.row_shift();
        let has_prev_frame = self
            .backend
            .frame
            .as_ref()
            .is_some_and(|f| f.size() == size);

        // The render can fail after reallocating or writing the target.
        self.shown = None;
        self.prepare()?;

        let complex = &self.coverage.complex;
        let zoom = self.zoom;

        if has_prev_frame
            && let Some(shift) = shift
            && let rows = shift.unsigned_abs()
            && rows > 0
            && rows < height
        {
            let (dirty_y0, dirty_y1) = if shift > 0 {
                (0, rows)
            } else {
                (height - rows, height)
            };
            let dirty_h = dirty_y1 - dirty_y0;
            let dy0 = f64::from(dirty_y0);
            let dy1 = f64::from(dirty_y1);

            let has_dirty_complex = complex
                .iter()
                .any(|&(_, paper)| paper.y1 > dy0 && paper.y0 < dy1);

            if has_dirty_complex {
                let mut scene = Scene::new();
                for &(index, paper) in complex {
                    if paper.y1 <= dy0 || paper.y0 >= dy1 {
                        continue;
                    }
                    let shifted = Rect::new(paper.x0, paper.y0 - dy0, paper.x1, paper.y1 - dy0);
                    scene.fill(
                        Fill::NonZero,
                        Affine::IDENTITY,
                        self.document.paper(),
                        None,
                        &shifted,
                    );
                    let onto = Affine::translate(shifted.origin().to_vec2()) * Affine::scale(zoom);
                    // Pictures are decoded for what shows, so other formats paint
                    // the visible part each frame from their cached pieces.
                    if let Content::Laid(laid) = &self.document.content {
                        let visible =
                            shifted.intersect(Rect::new(0., 0., f64::from(width), dy1 - dy0));
                        laid.paint(index, &mut scene, onto, shifted, visible);
                        continue;
                    }
                    let needs_build = self
                        .backend
                        .complex
                        .get(&index)
                        .is_none_or(|(z, _)| *z != zoom);
                    if needs_build {
                        let drawing = self.document.page_scene(index, zoom);
                        self.backend.complex.insert(index, (zoom, drawing));
                    }
                    let (_, drawing) = &self.backend.complex[&index];
                    scene.append(drawing, Some(onto));
                }
                let strip_size = wgpu::Extent3d {
                    width,
                    height: dirty_h,
                    depth_or_array_layers: 1,
                };
                if self
                    .backend
                    .strip
                    .as_ref()
                    .is_none_or(|s| s.size() != strip_size)
                {
                    self.backend.strip = Some(frame(device, strip_size));
                }
                let strip_view = self
                    .backend
                    .strip
                    .as_ref()
                    .unwrap()
                    .create_view(&Default::default());
                let renderer = match &mut self.backend.renderer {
                    Some(renderer) => renderer,
                    slot @ None => slot.insert(Renderer::new(
                        device,
                        RendererOptions {
                            antialiasing_support: AaSupport::area_only(),
                            ..Default::default()
                        },
                    )?),
                };
                renderer.render_to_texture(
                    device,
                    queue,
                    &scene,
                    &strip_view,
                    &RenderParams {
                        base_color: BACKGROUND,
                        width,
                        height: dirty_h,
                        antialiasing_method: AaConfig::Area,
                    },
                )?;
            }

            if complex.is_empty() {
                self.backend.complex.clear();
            } else {
                self.backend
                    .complex
                    .retain(|i, (z, _)| *z == zoom && complex.iter().any(|&(idx, _)| *i == idx));
            }

            if self
                .backend
                .prev_frame
                .as_ref()
                .is_none_or(|f| f.size() != size)
            {
                self.backend.prev_frame = Some(frame(device, size));
            }
            std::mem::swap(&mut self.backend.frame, &mut self.backend.prev_frame);
            let prev = self.backend.prev_frame.as_ref().unwrap();
            let curr = self.backend.frame.as_ref().unwrap();
            let target = curr.create_view(&Default::default());
            let strip = has_dirty_complex.then(|| self.backend.strip.as_ref().unwrap());
            self.backend.compositor.draw_shifted(
                device,
                queue,
                prev,
                curr,
                &target,
                strip,
                &self.coverage,
                shift,
            )?;
            self.shown = Some(self.key());
            return Ok(curr);
        }

        if self.backend.frame.as_ref().is_none_or(|f| f.size() != size) {
            self.backend.frame = Some(frame(device, size));
        }
        let frame_tex = self.backend.frame.as_ref().unwrap();
        let target = frame_tex.create_view(&Default::default());
        if !complex.is_empty() {
            let mut scene = Scene::new();
            for &(index, paper) in complex {
                let color = self.document.paper();
                scene.fill(Fill::NonZero, Affine::IDENTITY, color, None, &paper);
                let onto = Affine::translate(paper.origin().to_vec2()) * Affine::scale(zoom);
                if let Content::Laid(laid) = &self.document.content {
                    let visible =
                        paper.intersect(Rect::new(0., 0., f64::from(width), f64::from(height)));
                    laid.paint(index, &mut scene, onto, paper, visible);
                    continue;
                }
                let needs_build = self
                    .backend
                    .complex
                    .get(&index)
                    .is_none_or(|(z, _)| *z != zoom);
                if needs_build {
                    let drawing = self.document.page_scene(index, zoom);
                    self.backend.complex.insert(index, (zoom, drawing));
                }
                let (_, drawing) = &self.backend.complex[&index];
                scene.append(drawing, Some(onto));
            }
            self.backend
                .complex
                .retain(|i, (z, _)| *z == zoom && complex.iter().any(|&(idx, _)| *i == idx));

            let renderer = match &mut self.backend.renderer {
                Some(renderer) => renderer,
                slot @ None => slot.insert(Renderer::new(
                    device,
                    RendererOptions {
                        antialiasing_support: AaSupport::area_only(),
                        ..Default::default()
                    },
                )?),
            };
            renderer.render_to_texture(
                device,
                queue,
                &scene,
                &target,
                &RenderParams {
                    base_color: BACKGROUND,
                    width,
                    height,
                    antialiasing_method: AaConfig::Area,
                },
            )?;
        } else {
            self.backend.complex.clear();
        }
        self.backend
            .compositor
            .draw(device, queue, &target, &self.coverage, complex.is_empty())?;
        self.shown = Some(self.key());
        Ok(frame_tex)
    }
}
fn frame(device: &wgpu::Device, size: wgpu::Extent3d) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("feuillet viewport"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::STORAGE_BINDING
            | wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}
