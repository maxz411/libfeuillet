//! JavaScript bindings for a WebGPU canvas. The host owns layout, input and frame scheduling.

use std::sync::Arc;

use feuillet_page::peniko::{Blob, FontData};
use wasm_bindgen::prelude::*;
use web_sys::js_sys::{Array, Function, Object, Reflect, Uint8Array};
use web_sys::{HtmlCanvasElement, OffscreenCanvas};

use crate::kurbo::{Point, Size, Vec2};
use crate::{
    Action, Destination, Document, Format, LayoutOptions, Location, Margins, OpenOptions,
    OutlineEntry, Resources, wgpu,
};

#[wasm_bindgen(typescript_custom_section)]
const FORMAT_TYPES: &str = r#"
/** How to open a file: its password, or these options. */
export type Open = string | OpenOptions | undefined;
export interface OpenOptions {
  /** The file's format. Detected from its first bytes when left out, except Markdown, which must be named. */
  format?: "pdf" | "djvu" | "epub" | "markdown";
  /** For a protected PDF. */
  password?: string;
  /** The pages an EPUB or Markdown file is laid out into. */
  layout?: Layout;
  /**
   * Reads a file a Markdown document refers to, such as an image beside it, by its path relative
   * to the document ("images/plot.png"). Called synchronously while the file opens, once per path.
   * Return undefined if there is none.
   */
  resources?: (path: string) => Uint8Array | undefined | null;
  /** OpenType or TrueType fonts for EPUB and Markdown text. Pass at least one text face. */
  fonts?: Uint8Array[];
}
/**
 * Page size, margins and the size of normal text, in points. Missing or invalid values take
 * the defaults (US Letter, 72 by 90 point margins, 12 point text); values are kept in range.
 */
export interface Layout {
  pageWidth?: number;
  pageHeight?: number;
  marginTop?: number;
  marginRight?: number;
  marginBottom?: number;
  marginLeft?: number;
  fontSize?: number;
  /**
   * Lays each section out as one unbroken column, cut into pages of about the page's height
   * that are each exactly as tall as their share of it, so pages stacked with no gap read as
   * one column. Off by default.
   */
  continuous?: boolean;
}
/** A position in the content that survives a relayout. Store both numbers; they are opaque. */
export interface Location { section: number; offset: number; }
/** A zero-based page and, when given, a point on it in points from its top left. */
export interface Destination { page: number; x?: number; y?: number; }
/** An area of a page in points from its top left: a jump within the document or a URL to open. */
export interface Link { left: number; top: number; right: number; bottom: number; destination?: Destination; url?: string; }
export interface OutlineEntry { title: string; destination?: Destination; children: OutlineEntry[]; }
"#;

/// The host's reader of the files a Markdown document refers to.
struct HostResources(Function);

impl Resources for HostResources {
    fn read(&self, path: &str) -> Option<Vec<u8>> {
        let file = self.0.call1(&JsValue::NULL, &path.into()).ok()?;
        file.dyn_ref::<Uint8Array>().map(Uint8Array::to_vec)
    }
}

fn get(object: &JsValue, key: &str) -> Option<JsValue> {
    Reflect::get(object, &key.into())
        .ok()
        .filter(|v| !v.is_undefined() && !v.is_null())
}

pub(crate) fn layout_options(layout: &JsValue) -> LayoutOptions {
    let number = |key| {
        get(layout, key)
            .and_then(|v| v.as_f64())
            .unwrap_or(f64::NAN)
    };
    LayoutOptions {
        page: Size::new(number("pageWidth"), number("pageHeight")),
        margins: Margins {
            top: number("marginTop"),
            right: number("marginRight"),
            bottom: number("marginBottom"),
            left: number("marginLeft"),
        },
        font_size: number("fontSize"),
        continuous: get(layout, "continuous").and_then(|v| v.as_bool()) == Some(true),
        start: None,
    }
    .normalized()
}

/// Opens a file with the host's options: a password, or an `OpenOptions`.
pub(crate) fn document(bytes: Vec<u8>, open: Option<JsValue>) -> Result<Document, JsError> {
    let open = open.unwrap_or_default();
    let mut options = OpenOptions::default();
    let password = open.as_string().unwrap_or_default();
    options.password = &password;
    let mut fonts = Vec::new();
    let mut resources = None;
    let named;
    if open.is_object() {
        named = get(&open, "password").and_then(|v| v.as_string());
        if let Some(password) = &named {
            options.password = password;
        }
        options.format = match get(&open, "format").and_then(|v| v.as_string()).as_deref() {
            None => None,
            Some("pdf") => Some(Format::Pdf),
            Some("djvu") => Some(Format::Djvu),
            Some("epub") => Some(Format::Epub),
            Some("markdown") => Some(Format::Markdown),
            Some(other) => return Err(JsError::new(&format!("Unknown format {other:?}"))),
        };
        if let Some(layout) = get(&open, "layout") {
            options.layout = layout_options(&layout);
        }
        if let Some(list) = get(&open, "fonts") {
            for font in Array::from(&list).iter() {
                let bytes = font
                    .dyn_ref::<Uint8Array>()
                    .ok_or_else(|| JsError::new("Fonts must be Uint8Arrays"))?
                    .to_vec();
                fonts.push(FontData::new(Blob::new(Arc::new(bytes)), 0));
            }
        }
        resources = get(&open, "resources")
            .and_then(|f| f.dyn_into::<Function>().ok())
            .map(HostResources);
    }
    options.fonts = &fonts;
    options.resources = resources.as_ref().map(|r| r as &dyn Resources);
    Document::open(bytes, &options).map_err(JsError::from)
}

fn set(object: &Object, key: &str, value: impl Into<JsValue>) {
    let _ = Reflect::set(object, &key.into(), &value.into());
}

fn destination(to: Destination) -> JsValue {
    let object = Object::new();
    set(&object, "page", to.page as f64);
    if let Some(point) = to.point {
        set(&object, "x", point.x);
        set(&object, "y", point.y);
    }
    object.into()
}

pub(crate) fn parse_destination(value: &JsValue) -> Result<Destination, JsError> {
    let page = get(value, "page")
        .and_then(|v| v.as_f64())
        .filter(|p| p.is_finite() && *p >= 0.)
        .ok_or_else(|| JsError::new("Expected a destination with a page"))?;
    let point = get(value, "x")
        .and_then(|x| x.as_f64())
        .zip(get(value, "y").and_then(|y| y.as_f64()))
        .map(|(x, y)| Point::new(x, y))
        .filter(|p| p.is_finite());
    Ok(Destination {
        page: page as usize,
        point,
    })
}

fn outline_entries(entries: &[OutlineEntry]) -> Array {
    entries
        .iter()
        .map(|entry| {
            let object = Object::new();
            set(&object, "title", entry.title.as_str());
            if let Some(to) = entry.destination {
                set(&object, "destination", destination(to));
            }
            set(&object, "children", outline_entries(&entry.children));
            JsValue::from(object)
        })
        .collect()
}

pub(crate) fn outline(document: &Document) -> JsValue {
    outline_entries(&document.outline()).into()
}

pub(crate) fn links(document: &Document, page: usize) -> JsValue {
    document
        .links(page)
        .into_iter()
        .map(|link| {
            let object = Object::new();
            set(&object, "left", link.rect.x0);
            set(&object, "top", link.rect.y0);
            set(&object, "right", link.rect.x1);
            set(&object, "bottom", link.rect.y1);
            match link.action {
                Action::GoTo(to) => set(&object, "destination", destination(to)),
                Action::Open(url) => set(&object, "url", url),
            }
            JsValue::from(object)
        })
        .collect::<Array>()
        .into()
}

pub(crate) fn location(location: Location) -> JsValue {
    let object = Object::new();
    set(&object, "section", location.section);
    set(&object, "offset", location.offset);
    object.into()
}

pub(crate) fn parse_location(value: &JsValue) -> Result<Location, JsError> {
    let number = |key| {
        get(value, key)
            .and_then(|v| v.as_f64())
            .filter(|n| n.is_finite() && *n >= 0. && *n <= f64::from(u32::MAX))
            .ok_or_else(|| JsError::new("Expected a location"))
    };
    Ok(Location {
        section: number("section")? as u32,
        offset: number("offset")? as u32,
    })
}

pub(crate) fn layout(document: &Document) -> JsValue {
    let Some(options) = document.layout() else {
        return JsValue::UNDEFINED;
    };
    let object = Object::new();
    set(&object, "pageWidth", options.page.width);
    set(&object, "pageHeight", options.page.height);
    set(&object, "marginTop", options.margins.top);
    set(&object, "marginRight", options.margins.right);
    set(&object, "marginBottom", options.margins.bottom);
    set(&object, "marginLeft", options.margins.left);
    set(&object, "fontSize", options.font_size);
    set(&object, "continuous", options.continuous);
    object.into()
}

pub(crate) fn format_name(document: &Document) -> &'static str {
    match document.format() {
        Format::Pdf => "pdf",
        Format::Djvu => "djvu",
        Format::Epub => "epub",
        Format::Markdown => "markdown",
    }
}

pub(crate) fn page_size(document: &Document, page: usize) -> Result<Vec<f64>, JsError> {
    if page >= document.page_count() {
        return Err(JsError::new("Page index out of range"));
    }
    let size = document.page_size(page);
    Ok(vec![size.width, size.height])
}

// Worker TypeScript libraries intentionally omit window-only constructors.
#[wasm_bindgen(typescript_custom_section)]
const CANVAS_TYPES: &str = r#"
type WindowInstance<K extends string> = typeof globalThis extends Record<K, { prototype: infer T }> ? T : never;
"#;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(typescript_type = "WindowInstance<'HTMLCanvasElement'> | OffscreenCanvas")]
    pub type Canvas;
}

/// A document viewer for an HTML canvas or an OffscreenCanvas in a worker.
#[wasm_bindgen]
pub struct Viewer {
    viewer: crate::Viewer,
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    blitter: wgpu::util::TextureBlitter,
}

fn check_size(device: &wgpu::Device, width: u32, height: u32) -> Result<(), JsError> {
    let max = device.limits().max_texture_dimension_2d;
    if width == 0 || height == 0 || width.max(height) > max {
        return Err(JsError::new(&format!(
            "Canvas dimensions must be in 1..={max}"
        )));
    }
    Ok(())
}

#[wasm_bindgen]
impl Viewer {
    /// Attach to a canvas, using its current backing dimensions in physical pixels.
    pub async fn create(
        canvas: Canvas,
        bytes: Vec<u8>,
        #[wasm_bindgen(unchecked_optional_param_type = "Open")] open: Option<JsValue>,
    ) -> Result<Viewer, JsError> {
        let document = document(bytes, open)?;
        // Acquiring a WebGPU context permanently selects the canvas's context
        // type. Keep it available to Canvas 2D if no GPU device can be opened.
        let instance = wgpu::Instance::default();
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                ..Default::default()
            })
            .await?;
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                required_limits: adapter.limits(),
                ..Default::default()
            })
            .await?;
        let (width, height, target) = if let Some(el) = canvas.dyn_ref::<HtmlCanvasElement>() {
            (
                el.width(),
                el.height(),
                wgpu::SurfaceTarget::Canvas(el.clone()),
            )
        } else if let Some(el) = canvas.dyn_ref::<OffscreenCanvas>() {
            (
                el.width(),
                el.height(),
                wgpu::SurfaceTarget::OffscreenCanvas(el.clone()),
            )
        } else {
            return Err(JsError::new(
                "Expected an HTMLCanvasElement or OffscreenCanvas",
            ));
        };
        check_size(&device, width, height)?;
        let surface = instance.create_surface(target)?;
        let config = surface
            .get_default_config(&adapter, width, height)
            .ok_or_else(|| JsError::new("No compatible WebGPU canvas format"))?;
        surface.configure(&device, &config);
        let blitter = wgpu::util::TextureBlitter::new(&device, config.format);
        let mut viewer = crate::Viewer::new(&device, document)?;
        viewer.resize(width, height);
        Ok(Self {
            viewer,
            device,
            queue,
            surface,
            config,
            blitter,
        })
    }

    /// Replace the document, keeping the canvas, device and current zoom.
    pub fn open(
        &mut self,
        bytes: Vec<u8>,
        #[wasm_bindgen(unchecked_optional_param_type = "Open")] open: Option<JsValue>,
    ) -> Result<(), JsError> {
        self.viewer.open(document(bytes, open)?);
        Ok(())
    }

    /// The format of the open document.
    #[wasm_bindgen(
        getter,
        unchecked_return_type = "\"pdf\" | \"djvu\" | \"epub\" | \"markdown\""
    )]
    pub fn format(&self) -> String {
        format_name(self.viewer.document()).into()
    }

    /// An EPUB or Markdown document's layout; undefined when the pages are the file's own.
    #[wasm_bindgen(getter, unchecked_return_type = "Layout | undefined")]
    pub fn layout(&self) -> JsValue {
        layout(self.viewer.document())
    }

    /// Lay an EPUB or Markdown document out again, keeping what is at the top of the canvas
    /// there. Returns false, changing nothing, when the pages are the file's own.
    pub fn relayout(
        &mut self,
        #[wasm_bindgen(unchecked_param_type = "Layout")] layout: JsValue,
    ) -> bool {
        self.viewer.relayout(&layout_options(&layout))
    }

    /// A page's width and height in points.
    #[wasm_bindgen(js_name = pageSize)]
    pub fn page_size(&self, page: usize) -> Result<Vec<f64>, JsError> {
        page_size(self.viewer.document(), page)
    }

    /// The table of contents.
    #[wasm_bindgen(unchecked_return_type = "OutlineEntry[]")]
    pub fn outline(&self) -> JsValue {
        outline(self.viewer.document())
    }

    /// A page's links, later ones on top where they overlap.
    #[wasm_bindgen(unchecked_return_type = "Link[]")]
    pub fn links(&self, page: usize) -> JsValue {
        links(self.viewer.document(), page)
    }

    /// What is at the top of the canvas, to come back to with goToLocation, also after relayout.
    #[wasm_bindgen(unchecked_return_type = "Location")]
    pub fn location(&self) -> JsValue {
        location(self.viewer.location())
    }

    /// Scroll a location to the top of the canvas.
    #[wasm_bindgen(js_name = goToLocation)]
    pub fn go_to_location(
        &mut self,
        #[wasm_bindgen(unchecked_param_type = "Location")] to: JsValue,
    ) -> Result<(), JsError> {
        self.viewer.go_to_location(parse_location(&to)?);
        Ok(())
    }

    /// Scroll a destination, such as a link's or an outline entry's, to the top of the canvas.
    #[wasm_bindgen(js_name = goToDestination)]
    pub fn go_to_destination(
        &mut self,
        #[wasm_bindgen(unchecked_param_type = "Destination")] to: JsValue,
    ) -> Result<(), JsError> {
        self.viewer.go_to_destination(parse_destination(&to)?);
        Ok(())
    }

    /// Set the canvas backing size and viewport together, in physical pixels.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), JsError> {
        check_size(&self.device, width, height)?;
        if (width, height) != (self.config.width, self.config.height) {
            self.config.width = width;
            self.config.height = height;
            self.surface.configure(&self.device, &self.config);
            self.viewer.resize(width, height);
        }
        Ok(())
    }

    #[wasm_bindgen(getter, js_name = pageCount)]
    pub fn page_count(&self) -> usize {
        self.viewer.page_count()
    }

    /// Zero-based index of the page at the center of the viewport.
    #[wasm_bindgen(getter)]
    pub fn page(&self) -> usize {
        self.viewer.page()
    }

    /// Scroll to a zero-based page index.
    #[wasm_bindgen(js_name = goTo)]
    pub fn go_to(&mut self, page: usize) -> Result<(), JsError> {
        if page >= self.viewer.page_count() {
            return Err(JsError::new("Page index out of range"));
        }
        self.viewer.go_to(page);
        Ok(())
    }

    /// Scroll in physical pixels. Positive deltas move right and down.
    #[wasm_bindgen(js_name = scrollBy)]
    pub fn scroll_by(&mut self, dx: f64, dy: f64) -> Result<(), JsError> {
        if !dx.is_finite() || !dy.is_finite() {
            return Err(JsError::new("Invalid scroll distance"));
        }
        self.viewer.scroll_by(Vec2::new(dx, dy));
        Ok(())
    }

    /// Physical pixels per PDF point.
    #[wasm_bindgen(getter)]
    pub fn zoom(&self) -> f64 {
        self.viewer.zoom()
    }

    /// Zoom about a point in canvas pixels.
    #[wasm_bindgen(js_name = zoomTo)]
    pub fn zoom_to(&mut self, zoom: f64, x: f64, y: f64) -> Result<(), JsError> {
        if !zoom.is_finite() || zoom <= 0.0 || !x.is_finite() || !y.is_finite() {
            return Err(JsError::new("Invalid zoom or anchor point"));
        }
        self.viewer.zoom_to(zoom, Point::new(x, y));
        Ok(())
    }

    #[wasm_bindgen(js_name = fitWidth)]
    pub fn fit_width(&mut self) {
        self.viewer.fit_width();
    }

    /// Submit a frame at the requested zoom. Returns false if the host should retry next frame.
    pub fn render(&mut self) -> Result<bool, JsError> {
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame)
            | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => frame,
            wgpu::CurrentSurfaceTexture::Outdated => {
                self.surface.configure(&self.device, &self.config);
                return Ok(false);
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Ok(false);
            }
            status => return Err(JsError::new(&format!("WebGPU canvas error: {status:?}"))),
        };
        let page = self.viewer.render(&self.device, &self.queue)?;
        let mut encoder = self.device.create_command_encoder(&Default::default());
        self.blitter.copy(
            &self.device,
            &mut encoder,
            &page.create_view(&Default::default()),
            &frame.texture.create_view(&Default::default()),
        );
        self.queue.submit([encoder.finish()]);
        self.queue.present(frame);
        Ok(true)
    }
}
