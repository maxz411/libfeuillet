use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};

use hayro_edit::{Annotation, Edit, Found, Layer};
use hayro_interpret::hayro_syntax::{LoadPdfError, Pdf, object::ObjectIdentifier, page::Page};
use hayro_interpret::util::TransformExt;
use hayro_interpret::{
    Context, Device, InterpreterCache, InterpreterSettings, RenderContent, interpret_page,
};
use vello::Scene;
use vello::kurbo::{Affine, Rect, Size};

use crate::Encryption;
use crate::arena::AppendArena;
use crate::cache::{SnapshotCache, SourceCachePool};
use crate::device::{Cache, SceneDevice};
use crate::hits::HitTester;
use crate::laid::Laid;

/// A document of any format, laid out into fixed-size pages that can be
/// turned into vello scenes. A PDF can show a layer of annotation edits over
/// it. The opened bytes are never modified.
pub struct Document {
    pub(crate) content: Content,
}

pub(crate) enum Content {
    Pdf(Box<PdfDocument>),
    Laid(Arc<Laid>),
}

/// Why an annotation edit didn't apply: hayro-edit's reasons, and a document
/// that isn't a PDF.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EditError {
    /// The document isn't a PDF, the only format that takes annotations.
    #[error("only PDF files take annotations")]
    Unsupported,
    /// The trailer names an encryption the file wasn't opened with.
    #[error("the PDF's encryption can't be written")]
    Encrypted,
    /// The file has no usable trailer; it only opened by repair.
    #[error("the PDF is damaged and has no usable trailer")]
    Damaged,
    #[error("page {0} is out of range")]
    PageOutOfRange(usize),
    /// The object isn't an annotation on that page.
    #[error("object {} {} is not an annotation on page {page}", object.obj_number, object.gen_number)]
    NotOnPage {
        page: usize,
        object: ObjectIdentifier,
    },
    /// The update offset lies inside the base file.
    #[error("the update would overwrite the file")]
    OffsetInsideBase,
    /// There was no random source for the initialization vectors AES needs.
    #[error("no random source for encryption")]
    NoRandom,
    /// More than one page lists the annotation, so changing it would change
    /// it on each of them.
    #[error("object {} {} on page {page} is listed by more than one page", object.obj_number, object.gen_number)]
    Shared {
        page: usize,
        object: ObjectIdentifier,
    },
}

impl From<hayro_edit::Error> for EditError {
    fn from(error: hayro_edit::Error) -> Self {
        match error {
            hayro_edit::Error::Encrypted => Self::Encrypted,
            hayro_edit::Error::Damaged => Self::Damaged,
            hayro_edit::Error::PageOutOfRange(page) => Self::PageOutOfRange(page),
            hayro_edit::Error::NotOnPage { page, object } => Self::NotOnPage { page, object },
            hayro_edit::Error::OffsetInsideBase => Self::OffsetInsideBase,
            hayro_edit::Error::NoRandom => Self::NoRandom,
            hayro_edit::Error::Shared { page, object } => Self::Shared { page, object },
        }
    }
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
            content: Content::Pdf(Box::new(PdfDocument::new_with_password(data, password)?)),
        })
    }

    pub(crate) fn from_laid(laid: Laid) -> Self {
        Self {
            content: Content::Laid(Arc::new(laid)),
        }
    }

    /// The PDF, for what only a PDF has.
    pub(crate) fn pdf(&self) -> Option<&PdfDocument> {
        match &self.content {
            Content::Pdf(pdf) => Some(pdf),
            Content::Laid(_) => None,
        }
    }

    /// The bytes as opened, for any format.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn source(&self) -> &[u8] {
        match &self.content {
            Content::Pdf(pdf) => pdf.source(),
            Content::Laid(laid) => &laid.bytes,
        }
    }

    pub fn page_count(&self) -> usize {
        match &self.content {
            Content::Pdf(pdf) => pdf.page_count(),
            Content::Laid(laid) => laid.source.page_count(),
        }
    }

    /// The size of a page in points, as it is shown (after a PDF page's
    /// rotation).
    pub fn page_size(&self, page: usize) -> Size {
        match &self.content {
            Content::Pdf(pdf) => pdf.page_size(page),
            Content::Laid(laid) => laid.source.page_size(page),
        }
    }

    /// Draws a page into a scene measured in points, with the page's top left corner at the
    /// origin and y pointing down. The paper itself is not drawn.
    ///
    /// The scene is vector and can be shown at any size, but it is drawn for `scale` pixels
    /// per point: text is fitted to that pixel grid, hairlines are a pixel wide there, and
    /// what has to be rasterized (images, mesh shadings) is sharp up to the next power of two.
    /// For the fitted text to stay sharp, show the scene at `scale` and a whole pixel offset.
    pub fn page_scene(&mut self, page: usize, scale: f64) -> Scene {
        match &mut self.content {
            Content::Pdf(pdf) => pdf.page_scene(page, scale),
            Content::Laid(laid) => {
                let mut scene = Scene::new();
                let mut drawn = Scene::new();
                let to_device = Affine::scale(scale);
                let visible = to_device.transform_rect_bbox(laid.source.page_size(page).to_rect());
                laid.paint(page, &mut drawn, to_device, visible);
                scene.append(&drawn, Some(Affine::scale(1. / scale)));
                scene
            }
        }
    }

    /// The highlight, underline, strike-out, ink and note annotations the
    /// opened file has on a page, in displayed page points from its top left.
    /// The layer's edits are not included. An invalid page, and a document
    /// that isn't a PDF, has none.
    pub fn annotations(&self, page: usize) -> Vec<Found> {
        self.pdf()
            .map_or_else(Vec::new, |pdf| pdf.annotations(page))
    }

    /// What the document displays now, for hit-testing from any thread while
    /// it renders. Make a new one after each [`Document::set_layer`]. A
    /// document that isn't a PDF hits nothing.
    pub fn hit_tester(&self) -> HitTester {
        match self.pdf() {
            Some(pdf) => pdf.hit_tester(),
            None => HitTester {
                spaces: Arc::default(),
                found: Vec::new(),
                layer: Arc::default(),
            },
        }
    }

    /// Replaces the displayed layer with `edits`, whose geometry is in
    /// displayed page points from the page's top left. An empty list shows the
    /// opened PDF again. The displayed layer is never saved: [`Document::save`]
    /// takes its own edits, so it can include things shown only here, such as
    /// a stroke still being drawn. If the file can't be edited or an edit
    /// doesn't apply, returns the reason and leaves the document as it was. A
    /// document that isn't a PDF takes only an empty list.
    pub fn set_layer(&mut self, edits: &[Edit]) -> Result<(), EditError> {
        match &mut self.content {
            Content::Pdf(pdf) => pdf.set_layer(edits),
            Content::Laid(_) if edits.is_empty() => Ok(()),
            Content::Laid(_) => Err(EditError::Unsupported),
        }
    }

    /// The file to save: the opened bytes followed by one incremental update
    /// holding `edits` (in displayed page points, as for
    /// [`Document::set_layer`]), with `modified` (Unix seconds) as each written
    /// annotation's `/M`. With no edits, the opened bytes. The displayed layer
    /// is neither read nor changed. Fails for a document that isn't a PDF.
    pub fn save(&self, edits: &[Edit], modified: i64) -> Result<Vec<u8>, EditError> {
        self.pdf()
            .ok_or(EditError::Unsupported)?
            .save(edits, modified)
    }

    /// Why the file can't take edits (damaged, or not a PDF), or `None` if it
    /// can. An encrypted file takes them like any other, and saves encrypted.
    pub fn edit_error(&self) -> Option<EditError> {
        self.pdf()
            .map_or(Some(EditError::Unsupported), PdfDocument::edit_error)
    }

    /// How the file is encrypted, when it is: its permission flags (`/P`) and
    /// whether it was opened with the owner password.
    pub fn encryption(&self) -> Option<Encryption> {
        self.pdf()?.encryption()
    }

    /// Whether the file allows adding and changing annotations: it is a PDF
    /// that isn't encrypted, was opened with the owner password, or whose
    /// permissions grant it (bit 6 of `/P`). Edits apply either way; honouring
    /// this is up to the host.
    pub fn may_annotate(&self) -> bool {
        self.pdf().is_some_and(PdfDocument::may_annotate)
    }
}

/// A PDF file whose pages can be turned into vello scenes, with a layer of
/// annotation edits displayed over it. The opened bytes are never modified.
pub(crate) struct PdfDocument {
    /// The opened bytes, followed by room for the displayed layer's update.
    arena: AppendArena,
    /// The PDF as opened, over the arena's base. It never holds an update, so
    /// it doesn't keep the arena from reusing its tail.
    pub(crate) source: Arc<Pdf>,
    /// The PDF with the displayed layer: what every page is drawn and read from.
    pub(crate) pdf: Arc<Pdf>,
    /// The displayed edits, in PDF user space.
    pub(crate) layer: Arc<Layer>,
    /// Each page's annotations in the opened file, in user space, read once.
    found: Vec<OnceLock<Arc<[Found]>>>,
    /// The annotations more than one page lists, which no edit may change.
    shared: OnceLock<BTreeSet<ObjectIdentifier>>,
    /// Each page's transform from user space to displayed points from its top
    /// left, and how much it scales lengths.
    spaces: Arc<[(Affine, f64)]>,
    cache: Cache,
    /// Persistent interpreter/render/hinting caches bound to `source`.
    pub(crate) source_caches: SourceCachePool,
    /// Cached `RenderContent::PAGE` base snapshots, invariant across `set_layer`.
    pub(crate) snapshots: SnapshotCache,
    /// Each page's index by its object, for links and the outline.
    page_objects: OnceLock<rustc_hash::FxHashMap<ObjectIdentifier, usize>>,
}

impl PdfDocument {
    pub(crate) fn new_with_password(data: Vec<u8>, password: &str) -> Result<Self, LoadPdfError> {
        let arena = AppendArena::new(data);
        let pdf = Arc::new(Pdf::new_with_password(arena.base_view(), password)?);
        let pages = pdf.pages();
        Ok(Self {
            arena,
            source: pdf.clone(),
            found: (0..pages.len()).map(|_| OnceLock::new()).collect(),
            shared: OnceLock::new(),
            spaces: (0..pages.len()).map(|i| page_space(&pages[i])).collect(),
            source_caches: SourceCachePool::new(pdf.clone()),
            snapshots: SnapshotCache::default(),
            page_objects: OnceLock::new(),
            pdf,
            layer: Arc::default(),
            cache: Cache::default(),
        })
    }

    /// The bytes as opened, without the layer. This is the arena's first
    /// buffer, which `source` keeps alive and unchanged for the document's
    /// lifetime even if the arena later moves to a new buffer.
    #[cfg(any(test, not(target_arch = "wasm32")))]
    pub(crate) fn source(&self) -> &[u8] {
        self.source.data().as_ref()
    }

    pub(crate) fn page_count(&self) -> usize {
        self.pdf.pages().len()
    }

    /// The size of a page in points, as it is shown (after its rotation).
    pub(crate) fn page_size(&self, page: usize) -> Size {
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
    pub(crate) fn page_scene(&mut self, page: usize, scale: f64) -> Scene {
        let bounds = self.page_size(page).to_rect();
        let mut scene = Scene::new();
        self.cache.prepare(scale);
        let mut source_cache = self.source_caches.checkout();
        if self.layer.edits.is_empty() {
            source_cache.with_interpreter(page, |p, icache, hinting| {
                let mut device =
                    SceneDevice::new(&mut scene, &mut self.cache, scale, bounds, hinting);
                let mut context = Context::new(
                    p.initial_transform(true).to_kurbo(),
                    bounds,
                    icache,
                    p.xref(),
                    InterpreterSettings::default(),
                );
                interpret_page(p, &mut context, &mut device);
            });
        } else {
            source_cache.with_interpreter(page, |p, icache, hinting| {
                let mut device =
                    SceneDevice::new(&mut scene, &mut self.cache, scale, bounds, hinting);
                let mut context = Context::new(
                    p.initial_transform(true).to_kurbo(),
                    bounds,
                    icache,
                    p.xref(),
                    InterpreterSettings {
                        render_content: RenderContent::PAGE,
                        ..Default::default()
                    },
                );
                interpret_page(p, &mut context, &mut device);
            });
            let annot_icache = InterpreterCache::new();
            let annot_hinting = hayro_interpret::font::HintingCache::new();
            let p = &self.pdf.pages()[page];
            let mut device =
                SceneDevice::new(&mut scene, &mut self.cache, scale, bounds, &annot_hinting);
            let mut context = Context::new(
                p.initial_transform(true).to_kurbo(),
                bounds,
                &annot_icache,
                p.xref(),
                InterpreterSettings {
                    render_content: RenderContent::ANNOTATIONS,
                    ..Default::default()
                },
            );
            interpret_page(p, &mut context, &mut device);
        }
        scene
    }

    /// The highlight, underline, strike-out, ink and note annotations the
    /// opened file has on a page, in displayed page points from its top left.
    /// The layer's edits are not included, nor an annotation more than one
    /// page lists, which can't be edited. An invalid page has none.
    pub(crate) fn annotations(&self, page: usize) -> Vec<Found> {
        let Some(&(to_page, scale)) = self.spaces.get(page) else {
            return Vec::new();
        };
        self.found(page)
            .iter()
            .map(|found| Found {
                annotation: transform(&found.annotation, to_page, scale),
                ..found.clone()
            })
            .collect()
    }

    /// The opened file's annotations on a valid page, in user space. One that
    /// more than one page lists is left out: the writer refuses to change it,
    /// so it's never offered for editing and only draws as part of the page.
    fn found(&self, page: usize) -> &Arc<[Found]> {
        self.found[page].get_or_init(|| {
            let shared = self.shared.get_or_init(|| hayro_edit::shared(&self.source));
            hayro_edit::annotations(&self.source.pages()[page])
                .into_iter()
                .filter(|f| !shared.contains(&f.object))
                .collect()
        })
    }

    /// What the document displays now, for hit-testing from any thread while
    /// it renders. Make a new one after each [`Document::set_layer`].
    pub(crate) fn hit_tester(&self) -> HitTester {
        HitTester {
            spaces: self.spaces.clone(),
            found: (0..self.found.len())
                .map(|page| self.found(page).clone())
                .collect(),
            layer: self.layer.clone(),
        }
    }

    /// Replaces the displayed layer with `edits`, whose geometry is in
    /// displayed page points from the page's top left. An empty list shows the
    /// opened PDF again. The displayed layer is never saved: [`Document::save`]
    /// takes its own edits, so it can include things shown only here, such as
    /// a stroke still being drawn. If the file can't be edited or an edit
    /// doesn't apply, returns the reason and leaves the document as it was.
    pub(crate) fn set_layer(&mut self, edits: &[Edit]) -> Result<(), EditError> {
        let layer = Arc::new(self.user_layer(edits)?);
        if layer.edits.is_empty() {
            self.pdf = self.source.clone();
            self.layer = layer;
            return Ok(());
        }
        // Write the update while the PDF shown is still there, so a layer that
        // doesn't apply leaves the document, and hit-testing, as they were.
        // It's written for where the arena puts it once that PDF is released;
        // the PDF shown pins the arena's tail until then.
        let releasing = !self.layer.edits.is_empty() && Arc::strong_count(&self.pdf) == 1;
        let offset = self.arena.next_offset(usize::from(releasing));
        let mut ready = Some(layer.update(&self.source, offset, None)?);

        // Drop the PDF shown, and everything read from it, first: its view of
        // the arena would keep the arena from reusing the tail it holds.
        self.pdf = self.source.clone();
        self.layer = Arc::default();
        let mut error = None;
        let view = self.arena.append_with(|at| match ready.take() {
            Some(bytes) if at == offset => bytes,
            // Another holder let go of the shown PDF meanwhile, or the update
            // didn't fit: write it again for where it goes.
            _ => layer.update(&self.source, at, None).unwrap_or_else(|e| {
                error = Some(e);
                Vec::new()
            }),
        });
        if let Some(error) = error {
            return Err(error.into());
        }
        let pdf = match self.source.encryption() {
            Some(encryption) => Pdf::new_with_encryption(view, &encryption),
            None => Pdf::new(view),
        };
        self.pdf = Arc::new(pdf.map_err(|_| EditError::Damaged)?);
        self.layer = layer;
        Ok(())
    }

    /// The file to save: the opened bytes followed by one incremental update
    /// holding `edits` (in displayed page points, as for
    /// [`Document::set_layer`]), with `modified` (Unix seconds) as each written
    /// annotation's `/M`. With no edits, the opened bytes. The displayed layer
    /// is neither read nor changed.
    pub(crate) fn save(&self, edits: &[Edit], modified: i64) -> Result<Vec<u8>, EditError> {
        Ok(self
            .user_layer(edits)?
            .apply(&self.source, Some(modified))?)
    }

    /// Why the file can't take edits (damaged), or `None` if it can. An
    /// encrypted file takes them like any other, and saves encrypted.
    pub(crate) fn edit_error(&self) -> Option<EditError> {
        hayro_edit::check(&self.source).err().map(Into::into)
    }

    /// How the file is encrypted, when it is: its permission flags (`/P`) and
    /// whether it was opened with the owner password.
    pub(crate) fn encryption(&self) -> Option<Encryption> {
        self.source.encryption()
    }

    /// Whether the file allows adding and changing annotations: it isn't
    /// encrypted, was opened with the owner password, or its permissions grant
    /// it (bit 6 of `/P`). Edits apply either way; honouring this is up to
    /// the host.
    pub(crate) fn may_annotate(&self) -> bool {
        self.encryption()
            .is_none_or(|e| e.owner() || e.permissions() & 1 << 5 != 0)
    }

    /// Reads the opened file's links and outline.
    pub(crate) fn navigator(&self) -> crate::navigation::Navigator<'_> {
        let pages = self
            .page_objects
            .get_or_init(|| crate::navigation::page_objects(&self.source));
        crate::navigation::Navigator::new(&self.source, pages)
    }

    fn user_layer(&self, edits: &[Edit]) -> Result<Layer, EditError> {
        Ok(Layer {
            edits: edits
                .iter()
                .map(|edit| self.to_user_space(edit))
                .collect::<Result<_, _>>()?,
        })
    }

    fn to_user_space(&self, edit: &Edit) -> Result<Edit, EditError> {
        let to_user = |page: usize, annotation: &Annotation| {
            let &(to_page, scale) = self
                .spaces
                .get(page)
                .ok_or(EditError::PageOutOfRange(page))?;
            Ok::<_, EditError>(transform(annotation, to_page.inverse(), 1.0 / scale))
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

#[cfg(test)]
mod tests {
    use super::*;
    use hayro_edit::Kind;
    use vello::kurbo::Point;

    fn blank_page() -> Vec<u8> {
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>",
        ];
        let mut pdf = "%PDF-1.7\n".to_string();
        let mut xref = "xref\n0 4\n0000000000 65535 f \n".to_string();
        for (i, object) in objects.iter().enumerate() {
            xref.push_str(&format!("{:010} 00000 n \n", pdf.len()));
            pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", i + 1));
        }
        pdf.push_str(&format!(
            "{xref}trailer\n<< /Size 4 /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
            pdf.len()
        ));
        pdf.into_bytes()
    }

    #[test]
    fn successive_layers_reuse_the_arena_tail() {
        let mut doc = PdfDocument::new_with_password(blank_page(), "").unwrap();
        let (capacity, base) = (doc.arena.capacity(), doc.arena.base().as_ptr());
        for i in 0..2_000 {
            let stroke = (0..=i % 50)
                .map(|j| Point::new(10. + j as f64, 10. + (i % 7) as f64))
                .collect();
            let annotation = hayro_edit::Annotation {
                ink: vec![stroke],
                ..hayro_edit::Annotation::new(Kind::Ink, [1., 0., 0.])
            };
            doc.set_layer(&[Edit::Add {
                page: 0,
                annotation,
            }])
            .unwrap();
            let shown = hayro_edit::annotations(&doc.pdf.pages()[0]);
            assert_eq!(shown.len(), 1);
            assert_eq!(shown[0].annotation.ink[0].len(), i % 50 + 1);
        }
        assert_eq!(doc.arena.capacity(), capacity);
        assert_eq!(doc.arena.base().as_ptr(), base);
        assert_eq!(doc.source(), blank_page());
    }
}
