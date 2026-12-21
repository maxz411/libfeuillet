use crate::kurbo::{Point, Vec2};
use crate::web::{
    document, format_name, layout, layout_options, links, location, outline, page_size,
    parse_destination, parse_location,
};
use wasm_bindgen::{Clamped, prelude::*};
use web_sys::js_sys::Uint8ClampedArray;
use web_sys::{CanvasRenderingContext2d, ImageData, OffscreenCanvasRenderingContext2d};

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(
        typescript_type = "WindowInstance<'CanvasRenderingContext2D'> | OffscreenCanvasRenderingContext2D"
    )]
    pub type Canvas2D;
}

/// A CPU-only viewer for workers, Canvas 2D and hosts without WebGPU.
#[wasm_bindgen]
pub struct CpuViewer(crate::CpuViewer);

#[wasm_bindgen]
impl CpuViewer {
    #[wasm_bindgen(constructor)]
    pub fn new(
        bytes: Vec<u8>,
        #[wasm_bindgen(unchecked_optional_param_type = "Open")] open: Option<JsValue>,
    ) -> Result<Self, JsError> {
        Ok(Self(crate::CpuViewer::new(document(bytes, open)?)))
    }
    pub fn open(
        &mut self,
        bytes: Vec<u8>,
        #[wasm_bindgen(unchecked_optional_param_type = "Open")] open: Option<JsValue>,
    ) -> Result<(), JsError> {
        self.0.open(document(bytes, open)?);
        Ok(())
    }
    /// The format of the open document.
    #[wasm_bindgen(
        getter,
        unchecked_return_type = "\"pdf\" | \"djvu\" | \"epub\" | \"markdown\""
    )]
    pub fn format(&self) -> String {
        format_name(self.0.document()).into()
    }
    /// An EPUB or Markdown document's layout; undefined when the pages are the file's own.
    #[wasm_bindgen(getter, unchecked_return_type = "Layout | undefined")]
    pub fn layout(&self) -> JsValue {
        layout(self.0.document())
    }
    /// Lay an EPUB or Markdown document out again, keeping what is at the top of the view
    /// there. Returns false, changing nothing, when the pages are the file's own.
    pub fn relayout(
        &mut self,
        #[wasm_bindgen(unchecked_param_type = "Layout")] layout: JsValue,
    ) -> bool {
        self.0.relayout(&layout_options(&layout))
    }
    /// A page's width and height in points.
    #[wasm_bindgen(js_name = pageSize)]
    pub fn page_size(&self, page: usize) -> Result<Vec<f64>, JsError> {
        page_size(self.0.document(), page)
    }
    /// The table of contents.
    #[wasm_bindgen(unchecked_return_type = "OutlineEntry[]")]
    pub fn outline(&self) -> JsValue {
        outline(self.0.document())
    }
    /// A page's links, later ones on top where they overlap.
    #[wasm_bindgen(unchecked_return_type = "Link[]")]
    pub fn links(&self, page: usize) -> JsValue {
        links(self.0.document(), page)
    }
    /// What is at the top of the view, to come back to with goToLocation, also after relayout.
    #[wasm_bindgen(unchecked_return_type = "Location")]
    pub fn location(&self) -> JsValue {
        location(self.0.location())
    }
    /// Scroll a location to the top of the view.
    #[wasm_bindgen(js_name = goToLocation)]
    pub fn go_to_location(
        &mut self,
        #[wasm_bindgen(unchecked_param_type = "Location")] to: JsValue,
    ) -> Result<(), JsError> {
        self.0.go_to_location(parse_location(&to)?);
        Ok(())
    }
    /// Scroll a destination, such as a link's or an outline entry's, to the top of the view.
    #[wasm_bindgen(js_name = goToDestination)]
    pub fn go_to_destination(
        &mut self,
        #[wasm_bindgen(unchecked_param_type = "Destination")] to: JsValue,
    ) -> Result<(), JsError> {
        self.0.go_to_destination(parse_destination(&to)?);
        Ok(())
    }
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), JsError> {
        if width == 0
            || height == 0
            || width.max(height) > 16384
            || width * height > 64 * 1024 * 1024
        {
            return Err(JsError::new("Invalid software viewport dimensions"));
        }
        self.0.resize(width, height);
        Ok(())
    }
    #[wasm_bindgen(getter, js_name = pageCount)]
    pub fn page_count(&self) -> usize {
        self.0.page_count()
    }
    #[wasm_bindgen(getter)]
    pub fn page(&self) -> usize {
        self.0.page()
    }
    #[wasm_bindgen(getter)]
    pub fn zoom(&self) -> f64 {
        self.0.zoom()
    }
    #[wasm_bindgen(js_name = fitWidth)]
    pub fn fit_width(&mut self) {
        self.0.fit_width();
    }
    #[wasm_bindgen(js_name = goTo)]
    pub fn go_to(&mut self, page: usize) -> Result<(), JsError> {
        if page >= self.0.page_count() {
            return Err(JsError::new("Page index out of range"));
        }
        self.0.go_to(page);
        Ok(())
    }
    #[wasm_bindgen(js_name = zoomTo)]
    pub fn zoom_to(&mut self, zoom: f64, x: f64, y: f64) -> Result<(), JsError> {
        if !zoom.is_finite() || zoom <= 0. || !x.is_finite() || !y.is_finite() {
            return Err(JsError::new("Invalid zoom or anchor point"));
        }
        self.0.zoom_to(zoom, Point::new(x, y));
        Ok(())
    }
    #[wasm_bindgen(js_name = scrollBy)]
    pub fn scroll_by(&mut self, dx: f64, dy: f64) -> Result<(), JsError> {
        if !dx.is_finite() || !dy.is_finite() {
            return Err(JsError::new("Invalid scroll distance"));
        }
        self.0.scroll_by(Vec2::new(dx, dy));
        Ok(())
    }
    /// A copy of the RGBA buffer, usable with ImageData.
    pub fn render(&mut self) -> Result<Uint8ClampedArray, JsError> {
        Ok(self.0.render()?.into())
    }

    /// Write the frame to a reusable RGBA buffer such as ImageData.data.
    #[wasm_bindgen(js_name = renderInto)]
    pub fn render_into(&mut self, target: &Uint8ClampedArray) -> Result<(), JsError> {
        let pixels = self.0.render()?;
        if target.length() as usize != pixels.len() {
            return Err(JsError::new("Expected width × height × 4 RGBA bytes"));
        }
        target.copy_from(pixels);
        Ok(())
    }

    /// Draw directly at (0, 0) in a 2D canvas. The host sets its backing size.
    #[wasm_bindgen(js_name = renderTo)]
    pub fn render_to(&mut self, context: &Canvas2D) -> Result<(), JsValue> {
        let (width, height) = self.0.size;
        let pixels = self.0.render().map_err(JsError::from)?;
        // ImageData borrows Wasm memory only until the synchronous putImageData
        // returns. Never give this view to the host or retain it across frames.
        let image = ImageData::new_with_u8_clamped_array_and_sh(Clamped(pixels), width, height)?;
        if let Some(ctx) = context.dyn_ref::<CanvasRenderingContext2d>() {
            ctx.put_image_data(&image, 0., 0.)
        } else if let Some(ctx) = context.dyn_ref::<OffscreenCanvasRenderingContext2d>() {
            ctx.put_image_data(&image, 0., 0.)
        } else {
            Err(JsError::new("Expected a Canvas 2D context").into())
        }
    }
}
