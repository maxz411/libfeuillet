use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

use hayro_edit::{Annotation, Edit, Editable, Expected, Found, Layer};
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
use crate::hits::{HitTester, Shown};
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EditError {
    /// The document isn't a PDF, the only format that takes annotations.
    #[error("only PDF files take annotations")]
    Unsupported,
    /// The trailer names an encryption the file wasn't opened with.
    #[error("the PDF's encryption can't be written")]
    Encrypted,
    /// The file has no usable trailer, it only opened by repair, or the
    /// update wouldn't read back as the opened file with the layer's edits.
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
                laid.new_frame();
                laid.paint(page, &mut drawn, to_device, visible);
                scene.append(&drawn, Some(Affine::scale(1. / scale)));
                scene
            }
        }
    }

    /// The highlight, underline, strike-out, ink and note annotations the
    /// opened file has on a page, in displayed page points from its top left.
    /// The layer's edits are not included, nor an annotation more than one
    /// page lists, which can't be edited. An invalid page, and a document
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
                edited: Arc::default(),
            },
        }
    }

    /// Replaces the displayed layer with `edits`, whose geometry is in
    /// displayed page points from the page's top left. An empty list shows the
    /// opened PDF again. The displayed layer is never saved: [`Document::save`]
    /// takes its own edits, so it can include things shown only here, such as
    /// a stroke still being drawn. If the file can't be edited, an edit
    /// doesn't apply, or the PDF with the layer doesn't read back as the
    /// opened one with exactly these edits, returns the reason and leaves the
    /// document, and hit-testing, as they were. A document that isn't a PDF
    /// takes only an empty list.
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
    /// annotation's `/M`, verified to read back as the opened file with
    /// exactly these edits. With no edits, the opened bytes. The displayed
    /// layer is neither read nor changed. Fails for a document that isn't a
    /// PDF.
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
    /// it doesn't keep the arena from reusing its tail. Only what's displayed
    /// reads it: the hayro reading it holds changes only when hayro had to
    /// repair the file to draw it.
    pub(crate) source: Arc<Pdf>,
    /// The same bytes opened again, for writing and verifying layers: an edit
    /// that has hayro repair its reading of the file never changes what's
    /// displayed. Opened on the first edit.
    editor: OnceLock<Result<Editor, EditError>>,
    /// The PDF with the displayed layer: what every page is drawn and read from.
    pub(crate) pdf: Arc<Pdf>,
    /// The displayed edits, in PDF user space.
    pub(crate) layer: Arc<Layer>,
    /// What the displayed layer shows on each page it edits, read back from
    /// `pdf`.
    edited: Arc<Edited>,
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

/// What a layer shows on each page it edits.
type Edited = BTreeMap<usize, Arc<[Shown]>>;

/// The opened file as layers are written against it.
struct Editor {
    pdf: Pdf,
    /// From [`hayro_edit::check`], for every write.
    editable: Editable,
}

impl PdfDocument {
    pub(crate) fn new_with_password(data: Vec<u8>, password: &str) -> Result<Self, LoadPdfError> {
        let arena = AppendArena::new(data);
        let pdf = Arc::new(Pdf::new_with_password(arena.base_view(), password)?);
        let pages = pdf.pages();
        Ok(Self {
            arena,
            source: pdf.clone(),
            editor: OnceLock::new(),
            edited: Arc::default(),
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
            edited: self.edited.clone(),
        }
    }

    /// What `pdf`, verified to show `layer` as `expected` describes, displays
    /// on each page the layer edits: every annotation it reads there, with
    /// the edit that wrote it, if one did.
    fn edited_pages(&self, pdf: &Pdf, layer: &Layer, expected: &Expected) -> Edited {
        let shared = self.shared.get_or_init(|| hayro_edit::shared(&self.source));
        let pages = pdf.pages();
        layer
            .edits
            .iter()
            .map(|edit| match edit {
                Edit::Add { page, .. } | Edit::Replace { page, .. } | Edit::Remove { page, .. } => {
                    *page
                }
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|page| {
                let shown = hayro_edit::annotations(&pages[page])
                    .into_iter()
                    .filter(|f| !shared.contains(&f.object))
                    .map(|f| {
                        let edit = expected.edit(f.object);
                        let added =
                            edit.is_some_and(|i| matches!(layer.edits[i], Edit::Add { .. }));
                        Shown {
                            object: (!added).then_some(f.object),
                            edit,
                            annotation: f.annotation,
                            drawn: f.has_appearance,
                        }
                    })
                    .collect();
                (page, shown)
            })
            .collect()
    }

    /// Replaces the displayed layer with `edits`, whose geometry is in
    /// displayed page points from the page's top left. An empty list shows the
    /// opened PDF again. The displayed layer is never saved: [`Document::save`]
    /// takes its own edits, so it can include things shown only here, such as
    /// a stroke still being drawn. If the file can't be edited, an edit
    /// doesn't apply, or the PDF with the layer doesn't read back as the
    /// opened one with exactly these edits, returns the reason and leaves the
    /// document, and hit-testing, as they were.
    pub(crate) fn set_layer(&mut self, edits: &[Edit]) -> Result<(), EditError> {
        let layer = Arc::new(self.user_layer(edits)?);
        if layer.edits.is_empty() {
            self.pdf = self.source.clone();
            self.layer = layer;
            self.edited = Arc::default();
            return Ok(());
        }
        let editor = self.editor()?;
        // Write the update while the PDF shown is still there, so a layer that
        // doesn't apply leaves the document as it was. It's written for where
        // the arena puts it once that PDF is released; the PDF shown pins the
        // arena's tail until then.
        let releasing = !self.layer.edits.is_empty() && Arc::strong_count(&self.pdf) == 1;
        let offset = self.arena.next_offset(usize::from(releasing));
        let update = layer.write(&editor.pdf, &editor.editable, offset, None)?;

        // Drop the PDF shown, and everything read from it, first: its view of
        // the arena would keep the arena from reusing the tail it holds.
        let previous = std::mem::take(&mut self.layer);
        self.pdf = self.source.clone();
        match self.show(&layer, Some((offset, update))) {
            Ok((pdf, edited)) => {
                self.edited = Arc::new(edited);
                self.pdf = pdf;
                self.layer = layer;
                Ok(())
            }
            Err(error) => {
                // The refused PDF is gone, so the previous layer's update goes
                // where it did: written and verified again, as it was before.
                // What it shows was read from the PDF it replaces and stays.
                if !previous.edits.is_empty()
                    && let Ok((pdf, _)) = self.show(&previous, None)
                {
                    self.pdf = pdf;
                    self.layer = previous;
                } else {
                    self.edited = Arc::default();
                }
                Err(error)
            }
        }
    }

    /// The PDF with `layer` over the arena, verified to read as the opened
    /// PDF with exactly the layer's edits. `ready` is the layer's update if
    /// it was already written, with the offset it was written for.
    fn show(
        &mut self,
        layer: &Layer,
        mut ready: Option<(usize, hayro_edit::Update)>,
    ) -> Result<(Arc<Pdf>, Edited), EditError> {
        let Some(Ok(editor)) = self.editor.get() else {
            return Err(EditError::Damaged);
        };
        let mut written = None;
        let mut error = None;
        let view = self.arena.append_with(|at| {
            let update = match ready.take() {
                Some((offset, update)) if offset == at => Ok(update),
                // Another holder let go of the shown PDF meanwhile, or the
                // update didn't fit: write it again for where it goes.
                _ => layer.write(&editor.pdf, &editor.editable, at, None),
            };
            match update {
                Ok(hayro_edit::Update { bytes, expected }) => {
                    written = Some(expected);
                    bytes
                }
                Err(e) => {
                    error = Some(e);
                    Vec::new()
                }
            }
        });
        if let Some(error) = error {
            return Err(error.into());
        }
        let expected = written.ok_or(EditError::Damaged)?;
        let pdf = editor.reopen(view)?;
        expected.verify(&editor.pdf, &pdf)?;
        let edited = self.read_back(&pdf, layer, &expected)?;
        Ok((Arc::new(pdf), edited))
    }

    /// What `pdf`, verified to show `layer`, displays on each page the layer
    /// edits, unless reading it had hayro repair the file: then what it
    /// shows isn't what was verified.
    fn read_back(
        &self,
        pdf: &Pdf,
        layer: &Layer,
        expected: &Expected,
    ) -> Result<Edited, EditError> {
        let edited = self.edited_pages(pdf, layer, expected);
        match pdf.xref().is_repaired() {
            true => Err(EditError::Damaged),
            false => Ok(edited),
        }
    }

    /// The file to save: the opened bytes followed by one incremental update
    /// holding `edits` (in displayed page points, as for
    /// [`Document::set_layer`]), with `modified` (Unix seconds) as each written
    /// annotation's `/M`, verified to read back as the opened file with
    /// exactly these edits. With no edits, the opened bytes. The displayed
    /// layer is neither read nor changed.
    pub(crate) fn save(&self, edits: &[Edit], modified: i64) -> Result<Vec<u8>, EditError> {
        let layer = self.user_layer(edits)?;
        let base = self.source.data().as_ref();
        if layer.edits.is_empty() {
            return Ok(base.to_vec());
        }
        let editor = self.editor()?;
        let update = layer.write(&editor.pdf, &editor.editable, base.len(), Some(modified))?;
        let saved = Arc::new([base, &update.bytes].concat());
        let reread = editor.reopen(saved.clone())?;
        update.expected.verify(&editor.pdf, &reread)?;
        self.read_back(&reread, &layer, &update.expected)?;
        drop(reread);
        // The reread file is gone, so the buffer is ours again.
        Ok(Arc::try_unwrap(saved).unwrap_or_else(|saved| saved.to_vec()))
    }

    /// Why the file can't take edits (damaged), or `None` if it can. An
    /// encrypted file takes them like any other, and saves encrypted.
    pub(crate) fn edit_error(&self) -> Option<EditError> {
        self.editor().err()
    }

    /// The file as layers are written against it, opened and checked on the
    /// first edit. Once hayro has had to repair the file, either to display
    /// it, with or without the layer, or to edit it, no edit is trusted
    /// again.
    fn editor(&self) -> Result<&Editor, EditError> {
        let editor = self
            .editor
            .get_or_init(|| {
                let view = self.arena.base_view();
                let pdf = match self.source.encryption() {
                    Some(encryption) => Pdf::new_with_encryption(view, &encryption),
                    None => Pdf::new(view),
                }
                .map_err(|_| EditError::Damaged)?;
                let editable = hayro_edit::check(&pdf)?;
                Ok(Editor { pdf, editable })
            })
            .as_ref()
            .map_err(|e| *e)?;
        let pdfs: [&Pdf; 3] = [&self.source, &self.pdf, &editor.pdf];
        if pdfs.iter().any(|pdf| pdf.xref().is_repaired()) {
            return Err(EditError::Damaged);
        }
        Ok(editor)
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
impl Editor {
    /// The opened file followed by an update, opened as the file was.
    fn reopen(
        &self,
        data: impl Into<hayro_interpret::hayro_syntax::PdfData>,
    ) -> Result<Pdf, EditError> {
        match self.pdf.encryption() {
            Some(encryption) => Pdf::new_with_encryption(data, &encryption),
            None => Pdf::new(data),
        }
        .map_err(|_| EditError::Damaged)
    }
}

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

    /// `pages` pages, each with a content stream, two highlights and, when
    /// `image` is non-zero, an uncompressed gray image of that many bytes.
    fn many_pages(pages: usize, image: usize) -> Vec<u8> {
        let mut pdf = b"%PDF-1.7\n".to_vec();
        let mut offsets = vec![0; 2];
        let object = |pdf: &mut Vec<u8>, offsets: &mut Vec<usize>, body: &[u8]| {
            let n = offsets.len() + 1;
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{n} 0 obj\n").as_bytes());
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"\nendobj\n");
            n
        };
        let side = (image as f64).sqrt() as usize;
        let pixels = vec![0x80_u8; side * side];
        let mut kids = Vec::new();
        for _ in 0..pages {
            let n = offsets.len() + 1;
            kids.push(format!("{n} 0 R"));
            let xobject = if image > 0 {
                format!("/XObject << /Im {} 0 R >>", n + 4)
            } else {
                String::new()
            };
            let page = format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents {} 0 R /Resources << {xobject} >> /Annots [{} 0 R {} 0 R] >>",
                n + 1,
                n + 2,
                n + 3
            );
            object(&mut pdf, &mut offsets, page.as_bytes());
            let content = if image > 0 {
                "q 400 0 0 400 100 200 cm /Im Do Q 0 0 0 rg 20 90 160 20 re f"
            } else {
                "0 0 0 rg 20 90 160 20 re f"
            };
            object(
                &mut pdf,
                &mut offsets,
                format!(
                    "<< /Length {} >>\nstream\n{content}\nendstream",
                    content.len()
                )
                .as_bytes(),
            );
            for _ in 0..2 {
                object(&mut pdf, &mut offsets, format!("<< /Type /Annot /Subtype /Highlight /Rect [70 700 200 730] /P {n} 0 R /C [1 1 0] /F 4 /QuadPoints [70 730 200 730 70 700 200 700] >>").as_bytes());
            }
            if image > 0 {
                let mut body = format!("<< /Type /XObject /Subtype /Image /Width {side} /Height {side} /ColorSpace /DeviceGray /BitsPerComponent 8 /Length {} >>\nstream\n", pixels.len()).into_bytes();
                body.extend_from_slice(&pixels);
                body.extend_from_slice(b"\nendstream");
                object(&mut pdf, &mut offsets, &body);
            }
        }
        offsets[0] = pdf.len();
        pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        offsets[1] = pdf.len();
        pdf.extend_from_slice(
            format!(
                "2 0 obj\n<< /Type /Pages /Kids [{}] /Count {pages} >>\nendobj\n",
                kids.join(" ")
            )
            .as_bytes(),
        );
        let xref = pdf.len();
        pdf.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes(),
        );
        for at in &offsets {
            pdf.extend_from_slice(format!("{at:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                offsets.len() + 1
            )
            .as_bytes(),
        );
        pdf
    }

    /// The pen-stroke path, verified and not. Run with `cargo test --release
    /// --lib layer_change_cost -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn layer_change_cost() {
        use std::time::Instant;
        for (name, bytes) in [
            ("1,000 pages", many_pages(1000, 0)),
            ("50 pages of 10 MB images", many_pages(50, 10_000_000)),
        ] {
            let len = bytes.len();
            let mut doc = PdfDocument::new_with_password(bytes, "").unwrap();
            let (capacity, base) = (doc.arena.capacity(), doc.arena.base().as_ptr());
            let page = doc.page_count() / 2;
            let stroke = |i: usize| {
                let ink = vec![
                    (0..=i % 64)
                        .map(|j| Point::new(100. + j as f64, 300. + (j % 7) as f64))
                        .collect(),
                ];
                vec![Edit::Add {
                    page,
                    annotation: hayro_edit::Annotation {
                        ink,
                        width: 2.,
                        ..hayro_edit::Annotation::new(Kind::Ink, [0., 0., 1.])
                    },
                }]
            };
            // Opening the file for editing checks it, once.
            let start = Instant::now();
            assert_eq!(doc.edit_error(), None);
            let check = start.elapsed();
            let runs = 200;
            let start = Instant::now();
            for i in 0..runs {
                doc.set_layer(&stroke(i)).unwrap();
            }
            let verified = start.elapsed() / runs as u32;

            // The same path without the postcondition: write, append, open.
            doc.set_layer(&[]).unwrap();
            let start = Instant::now();
            let mut verify = std::time::Duration::ZERO;
            for i in 0..runs {
                let layer = doc.user_layer(&stroke(i)).unwrap();
                let mut expected = None;
                let view = doc.arena.append_with(|at| {
                    let editor = doc.editor.get().unwrap().as_ref().unwrap();
                    let update = layer
                        .write(&editor.pdf, &editor.editable, at, None)
                        .unwrap();
                    expected = Some(update.expected);
                    update.bytes
                });
                let pdf = Pdf::new(view).unwrap();
                let t = Instant::now();
                let editor = doc.editor.get().unwrap().as_ref().unwrap();
                expected.unwrap().verify(&editor.pdf, &pdf).unwrap();
                verify += t.elapsed();
            }
            let total = start.elapsed() / runs as u32;
            let verify = verify / runs as u32;
            println!(
                "{name} ({:.1} MB): check {check:?}; set_layer {verified:?}; unverified {:?}, verify alone {verify:?}",
                len as f64 / 1e6,
                total - verify,
            );
            assert_eq!(doc.arena.capacity(), capacity, "the arena moved");
            assert_eq!(doc.arena.base().as_ptr(), base, "the base was copied");
        }
    }
}
