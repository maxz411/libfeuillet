use crate::{Document, build::Pages, coverage::Coverage, gpu::Compositor};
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
    /// Started on first use, so it can be dropped before the document's layer
    /// is replaced: its worker holds the PDF shown.
    drawings: Option<Pages>,
    pages: Vec<Rect>,
    extent: Size,
    pub(crate) size: (u32, u32),
    zoom: f64,
    scroll: Vec2,
    shown: Option<((u32, u32), f64, Vec2)>,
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
    /// the drawings made without it.
    pub(crate) fn relayer(&mut self, edits: &[crate::Edit]) -> Result<(), crate::EditError> {
        // Release the shown PDF first so the document can reuse its arena tail.
        // The worker lets go of it once it sees the channel close.
        self.drawings = None;
        self.coverage = Coverage::default();
        self.shown = None;
        self.document.set_layer(edits)
    }

    /// Shows another document from its first page, at the same zoom.
    pub(crate) fn replace(&mut self, document: Document) {
        (self.pages, self.extent) = column(&document);
        self.drawings = None;
        self.document = document;
        self.shown = None;
        self.scroll = Vec2::ZERO;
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
        let under_anchor = (anchor.to_vec2() - self.logical_origin()) / self.zoom;
        self.zoom = zoom;
        self.scroll = under_anchor * zoom - anchor.to_vec2();
        self.clamp_scroll();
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
        self.scroll += delta;
        self.clamp_scroll();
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
        if let Some(page) = self.pages.get(page) {
            self.scroll.y = page.y0 * self.zoom;
            self.clamp_scroll();
        }
    }

    fn key(&self) -> ((u32, u32), f64, Vec2) {
        (self.size, self.zoom, self.origin())
    }
    /// Whether a successful render has drawn the current viewport.
    pub fn is_final(&self) -> bool {
        self.shown == Some(self.key())
    }

    #[cfg(target_arch = "wasm32")]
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
        Rect::from_origin_size(corner.to_point(), page.size() * self.zoom)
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
            visible: visible.map(|i| (i, self.place(&self.pages[i]))).collect(),
        };
        let drawings = self
            .drawings
            .get_or_insert_with(|| Pages::new(self.document.pdf.clone()));
        self.coverage = drawings.prepare(
            &self.document.pdf,
            request,
            std::mem::take(&mut self.coverage),
        )?;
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
    let mut y = 0.0;
    let pages = sizes
        .iter()
        .map(|size| {
            let page = Rect::from_origin_size(((width - size.width) / 2.0, y), *size);
            y = page.y1 + GAP;
            page
        })
        .collect();
    (pages, Size::new(width, (y - GAP).max(0.0)))
}

/// A GPU viewer. The host owns the device, queue, and presentation.
pub type Viewer = Viewport<Gpu>;

/// GPU resources owned by a [`Viewer`].
pub struct Gpu {
    compositor: Compositor,
    renderer: Option<Renderer>,
    frame: Option<wgpu::Texture>,
    complex: std::collections::HashMap<usize, (f64, Scene)>,
}

impl Viewer {
    pub fn new(device: &wgpu::Device, document: Document) -> Result<Self, vello::Error> {
        Ok(Self::with_backend(
            document,
            Gpu {
                compositor: Compositor::new(device),
                renderer: None,
                frame: None,
                complex: Default::default(),
            },
        ))
    }

    pub fn open(&mut self, document: Document) {
        self.backend.complex.clear();
        self.coverage = Coverage::default();
        self.replace(document);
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
        // The render can fail after reallocating or writing the target.
        self.shown = None;
        self.prepare()?;
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        if self.backend.frame.as_ref().is_none_or(|f| f.size() != size) {
            self.backend.frame = Some(frame(device, size));
        }
        let frame = self.backend.frame.as_ref().unwrap();
        let target = frame.create_view(&Default::default());
        let complex = &self.coverage.complex;
        let zoom = self.zoom;
        self.backend
            .complex
            .retain(|i, (z, _)| *z == zoom && complex.iter().any(|(idx, ..)| i == idx));
        if !complex.is_empty() {
            let mut scene = Scene::new();
            for &(index, paper, _) in complex {
                scene.fill(Fill::NonZero, Affine::IDENTITY, Color::WHITE, None, &paper);
                let onto = Affine::translate(paper.origin().to_vec2()) * Affine::scale(zoom);
                let (_, drawing) = self
                    .backend
                    .complex
                    .entry(index)
                    .or_insert_with(|| (zoom, self.document.page_scene(index, zoom)));
                scene.append(drawing, Some(onto));
            }
            // Defer the compute shaders until a page needs compositing beyond
            // solid fills. This also keeps WebGPU startup off the first text frame.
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
        }
        self.backend
            .compositor
            .draw(device, queue, &target, &self.coverage, complex.is_empty())?;
        self.shown = Some(self.key());
        Ok(frame)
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
