use hayro_interpret::hayro_syntax::{LoadPdfError, Pdf, object::ObjectIdentifier, page::Page};
use hayro_interpret::util::TransformExt;
use hayro_interpret::{Context, Device, InterpreterCache, InterpreterSettings, interpret_page};
use vello::Scene;
use vello::kurbo::{Rect, Size};

use crate::device::{Cache, SceneDevice};

/// A PDF file whose pages can be turned into vello scenes.
pub struct Document {
    pub(crate) pdf: std::sync::Arc<Pdf>,
    pub(crate) settings: InterpreterSettings,
    cache: Cache,
}

impl Document {
    /// Reads a PDF from its bytes.
    pub fn new(data: Vec<u8>) -> Result<Self, LoadPdfError> {
        Self::new_with_password(data, "")
    }

    /// Opens a PDF using its password. A missing or incorrect password returns
    /// `LoadPdfError::Decryption(DecryptionError::PasswordProtected)`.
    pub fn new_with_password(data: Vec<u8>, password: &str) -> Result<Self, LoadPdfError> {
        Ok(Self {
            pdf: std::sync::Arc::new(Pdf::new_with_password(data, password)?),
            settings: InterpreterSettings::default(),
            cache: Cache::default(),
        })
    }

    /// Leaves out the annotations with these object numbers and generations, for a
    /// host that draws them itself. Replaces the earlier set. A viewer keeps the set
    /// its document had when it took it.
    pub fn hide_annotations(&mut self, objects: impl IntoIterator<Item = (u32, i32)>) {
        let hidden: std::collections::HashSet<_> = objects
            .into_iter()
            .map(|(number, generation)| ObjectIdentifier::new(number, generation))
            .collect();
        self.settings.annotation_filter = std::sync::Arc::new(move |annotation| {
            annotation.obj_id().is_none_or(|id| !hidden.contains(&id))
        });
    }

    pub fn page_count(&self) -> usize {
        self.pdf.pages().len()
    }

    /// The size of a page in points, as it is shown (after its rotation).
    pub fn page_size(&self, page: usize) -> Size {
        let (width, height) = self.pdf.pages()[page].render_dimensions();
        Size::new(f64::from(width), f64::from(height))
    }

    /// Draws a page into a scene measured in points, with the page's top left corner at the
    /// origin and y pointing down. The paper itself is not drawn.
    ///
    /// The scene is vector and can be shown at any size, but it is drawn for `scale` pixels
    /// per point: text is fitted to that pixel grid, hairlines are a pixel wide there, and
    /// what has to be rasterized (images, mesh shadings) is sharp up to the next power of two.
    /// For the fitted text to stay sharp, show the scene at `scale` and a whole pixel offset.
    pub fn page_scene(&mut self, page: usize, scale: f64) -> Scene {
        let bounds = self.page_size(page).to_rect();
        let mut scene = Scene::new();
        self.cache.prepare(scale);
        let mut device = SceneDevice::new(&mut scene, &mut self.cache, scale, bounds);
        interpret(&self.pdf.pages()[page], bounds, &self.settings, &mut device);
        scene
    }
}

pub(crate) fn interpret<'a>(
    page: &Page<'a>,
    bounds: Rect,
    settings: &InterpreterSettings,
    device: &mut impl Device<'a>,
) {
    let mut context = Context::new(
        page.initial_transform(true).to_kurbo(),
        bounds,
        &InterpreterCache::new(),
        page.xref(),
        settings.clone(),
    );
    interpret_page(page, &mut context, device);
}
