use std::sync::Arc;

use hayro_edit::{Annotation, Edit, Found, Layer};
use hayro_interpret::hayro_syntax::object::ObjectIdentifier;
use hayro_interpret::hayro_syntax::{LoadPdfError, Pdf, page::Page};
use hayro_interpret::util::TransformExt;
use hayro_interpret::{Context, Device, InterpreterCache, InterpreterSettings, interpret_page};
use vello::Scene;
use vello::kurbo::{Affine, Rect, Size};

use crate::EditError;
use crate::device::{Cache, SceneDevice};

/// A PDF file whose pages can be turned into vello scenes, with a layer of
/// annotation edits drawn over it. The opened bytes are never modified.
pub struct Document {
    /// The PDF as opened.
    source: Arc<Pdf>,
    /// The PDF with the layer applied: what every page is drawn and read from.
    pub(crate) pdf: Arc<Pdf>,
    /// The edits, in PDF user space.
    layer: Layer,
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
        let pdf = Arc::new(Pdf::new_with_password(data, password)?);
        Ok(Self {
            source: pdf.clone(),
            pdf,
            layer: Layer::default(),
            cache: Cache::default(),
        })
    }

    /// The bytes as opened, without the layer.
    pub(crate) fn source(&self) -> &[u8] {
        self.source.data().as_ref()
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
        interpret(&self.pdf.pages()[page], bounds, &mut device);
        scene
    }

    /// The highlight, underline, strike-out, ink and note annotations the
    /// opened file has on a page, in displayed page points from its top left.
    /// The layer's edits are not included. An invalid page has none.
    pub fn annotations(&self, page: usize) -> Vec<Found> {
        let Some(page) = self.source.pages().get(page) else {
            return Vec::new();
        };
        let (to_page, scale) = page_space(page);
        hayro_edit::annotations(page)
            .into_iter()
            .map(|found| Found {
                annotation: transform(&found.annotation, to_page, scale),
                ..found
            })
            .collect()
    }

    /// Replaces the layer with `edits`, whose geometry is in displayed page
    /// points from the page's top left. An empty list shows the opened PDF
    /// again. If the file can't be edited or an edit doesn't apply, returns the
    /// reason and leaves the document unchanged.
    pub fn set_layer(&mut self, edits: &[Edit]) -> Result<(), EditError> {
        let layer = Layer {
            edits: edits
                .iter()
                .map(|edit| self.to_user_space(edit))
                .collect::<Result<_, _>>()?,
        };
        self.pdf = if layer.edits.is_empty() {
            self.source.clone()
        } else {
            Arc::new(with_layer(&self.source, &layer)?)
        };
        self.layer = layer;
        // Cached outlines and images are keyed by objects the layer can rewrite.
        self.cache = Cache::default();
        Ok(())
    }

    /// The file to save: the opened bytes followed by one incremental update
    /// holding the layer, with `modified` (Unix seconds) as each written
    /// annotation's `/M`. With an empty layer, the opened bytes.
    pub fn save(&self, modified: i64) -> Result<Vec<u8>, EditError> {
        self.layer.apply(&self.source, Some(modified))
    }

    /// Why the file can't be edited (encrypted or damaged), or `None` if it can.
    pub fn edit_error(&self) -> Option<EditError> {
        // hayro-edit has no check of its own; it reads the file's trailer
        // before it looks at pages, so probe with an edit that can't apply.
        let probe = Layer {
            edits: vec![Edit::Remove {
                page: 0,
                object: ObjectIdentifier::new(0, 0),
            }],
        };
        match probe.update(&self.source, self.source().len(), None) {
            Err(error @ (EditError::Encrypted | EditError::Damaged)) => Some(error),
            _ => None,
        }
    }

    fn to_user_space(&self, edit: &Edit) -> Result<Edit, EditError> {
        let to_user = |page: usize, annotation: &Annotation| {
            let p = self
                .source
                .pages()
                .get(page)
                .ok_or(EditError::PageOutOfRange(page))?;
            let (to_page, scale) = page_space(p);
            Ok(transform(annotation, to_page.inverse(), 1.0 / scale))
        };
        Ok(match edit {
            Edit::Add { page, annotation } => Edit::Add {
                page: *page,
                annotation: to_user(*page, annotation)?,
            },
            Edit::Replace {
                page,
                object,
                annotation,
            } => Edit::Replace {
                page: *page,
                object: *object,
                annotation: to_user(*page, annotation)?,
            },
            Edit::Remove { .. } => edit.clone(),
        })
    }
}

/// `source` followed by the layer's update, opened as one PDF.
///
/// This copies the opened bytes. Generating the update for the offset it will
/// sit at, then opening the result, keeps the copy in this one place.
fn with_layer(source: &Pdf, layer: &Layer) -> Result<Pdf, EditError> {
    let base = source.data().as_ref();
    let update = layer.update(source, base.len(), None)?;
    let mut bytes = Vec::with_capacity(base.len() + update.len());
    bytes.extend_from_slice(base);
    bytes.extend_from_slice(&update);
    Pdf::new(bytes).map_err(|_| EditError::Damaged)
}

/// From the page's user space to displayed points from its top left, and how
/// much that scales lengths.
fn page_space(page: &Page<'_>) -> (Affine, f64) {
    let to_page = page.initial_transform(true).to_kurbo();
    (to_page, to_page.determinant().abs().sqrt())
}

fn transform(annotation: &Annotation, by: Affine, scale: f64) -> Annotation {
    Annotation {
        quads: annotation
            .quads
            .iter()
            .map(|quad| quad.map(|p| by * p))
            .collect(),
        ink: annotation
            .ink
            .iter()
            .map(|stroke| stroke.iter().map(|&p| by * p).collect())
            .collect(),
        width: (f64::from(annotation.width) * scale) as f32,
        rect: by.transform_rect_bbox(annotation.rect),
        ..annotation.clone()
    }
}

pub(crate) fn interpret<'a>(page: &Page<'a>, bounds: Rect, device: &mut impl Device<'a>) {
    let mut context = Context::new(
        page.initial_transform(true).to_kurbo(),
        bounds,
        &InterpreterCache::new(),
        page.xref(),
        InterpreterSettings::default(),
    );
    interpret_page(page, &mut context, device);
}
