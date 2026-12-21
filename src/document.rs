use std::sync::{Arc, OnceLock};

use hayro_edit::{Annotation, Edit, Found, Kind, Layer, flags};
use hayro_interpret::hayro_syntax::object::ObjectIdentifier;
use hayro_interpret::hayro_syntax::{LoadPdfError, Pdf, page::Page};
use hayro_interpret::util::TransformExt;
use hayro_interpret::{Context, Device, InterpreterCache, InterpreterSettings, interpret_page};
use vello::Scene;
use vello::kurbo::{Affine, Point, Rect, Size};

use crate::EditError;
use crate::arena::AppendArena;
use crate::device::{Cache, SceneDevice};

/// A PDF file whose pages can be turned into vello scenes, with a layer of
/// annotation edits displayed over it. The opened bytes are never modified.
pub struct Document {
    /// The opened bytes, followed by room for the displayed layer's update.
    arena: AppendArena,
    /// The PDF as opened, over the arena's base. It never holds an update, so
    /// it doesn't keep the arena from reusing its tail.
    source: Arc<Pdf>,
    /// The PDF with the displayed layer: what every page is drawn and read from.
    pub(crate) pdf: Arc<Pdf>,
    /// The displayed edits, in PDF user space.
    layer: Layer,
    /// Each page's annotations in the opened file, in user space, read once.
    found: Vec<OnceLock<Vec<Found>>>,
    cache: Cache,
}

/// A displayed annotation near a point, from [`Document::hits`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hit {
    /// The file's annotation object, for an annotation the opened file has,
    /// replaced or not. `None` for an added one.
    pub object: Option<ObjectIdentifier>,
    /// The index, in the edits last applied by [`Document::set_layer`], of the
    /// add or replacement that shows it. `None` for an untouched file one.
    pub edit: Option<usize>,
    pub kind: Kind,
    /// How far the point is from what it draws, in page points; zero on it.
    pub distance: f64,
}

impl Document {
    /// Reads a PDF from its bytes.
    pub fn new(data: Vec<u8>) -> Result<Self, LoadPdfError> {
        Self::new_with_password(data, "")
    }

    /// Opens a PDF using its password. A missing or incorrect password returns
    /// `LoadPdfError::Decryption(DecryptionError::PasswordProtected)`.
    pub fn new_with_password(data: Vec<u8>, password: &str) -> Result<Self, LoadPdfError> {
        let arena = AppendArena::new(data);
        let pdf = Arc::new(Pdf::new_with_password(arena.base_view(), password)?);
        Ok(Self {
            arena,
            source: pdf.clone(),
            found: (0..pdf.pages().len()).map(|_| OnceLock::new()).collect(),
            pdf,
            layer: Layer::default(),
            cache: Cache::default(),
        })
    }

    /// The bytes as opened, without the layer. This is the arena's first
    /// buffer, which `source` keeps alive and unchanged for the document's
    /// lifetime even if the arena later moves to a new buffer.
    #[cfg(not(target_arch = "wasm32"))]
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
        let Some(p) = self.source.pages().get(page) else {
            return Vec::new();
        };
        let (to_page, scale) = page_space(p);
        self.found(page)
            .iter()
            .map(|found| Found {
                annotation: transform(&found.annotation, to_page, scale),
                ..found.clone()
            })
            .collect()
    }

    /// The opened file's annotations on a valid page, in user space.
    fn found(&self, page: usize) -> &[Found] {
        self.found[page].get_or_init(|| hayro_edit::annotations(&self.source.pages()[page]))
    }

    /// Every displayed annotation within `reach` of `point` on a page, topmost
    /// first, with both in displayed page points from its top left. Displayed
    /// means the opened file's highlight, underline, strike-out, ink and note
    /// annotations as the displayed layer leaves them (removed ones gone,
    /// replaced ones as replaced) followed by the layer's additions, without
    /// those flagged hidden. An invalid page has none.
    pub fn hits(&self, page: usize, point: Point, reach: f64) -> Vec<Hit> {
        let Some(p) = self.source.pages().get(page) else {
            return Vec::new();
        };
        let (to_page, scale) = page_space(p);
        let at = to_page.inverse() * point;
        // In drawing order: (object, edit, annotation).
        let mut shown: Vec<_> = self
            .found(page)
            .iter()
            .map(|f| (Some(f.object), None, &f.annotation))
            .collect();
        for (i, edit) in self.layer.edits.iter().enumerate() {
            match edit {
                Edit::Add {
                    page: p,
                    annotation,
                } if *p == page => shown.push((None, Some(i), annotation)),
                Edit::Replace {
                    page: p,
                    object,
                    annotation,
                } if *p == page => {
                    if let Some(s) = shown.iter_mut().find(|s| s.0 == Some(*object)) {
                        *s = (Some(*object), Some(i), annotation);
                    }
                }
                Edit::Remove { page: p, object } if *p == page => {
                    shown.retain(|s| s.0 != Some(*object));
                }
                _ => {}
            }
        }
        shown
            .into_iter()
            .rev()
            .filter(|(.., a)| a.flags & flags::HIDDEN == 0)
            .filter_map(|(object, edit, a)| {
                let distance = a.distance(at) * scale;
                (distance <= reach).then_some(Hit {
                    object,
                    edit,
                    kind: a.kind,
                    distance,
                })
            })
            .collect()
    }

    /// Replaces the displayed layer with `edits`, whose geometry is in
    /// displayed page points from the page's top left. An empty list shows the
    /// opened PDF again. The displayed layer is never saved: [`Document::save`]
    /// takes its own edits, so it can include things shown only here, such as
    /// a stroke still being drawn. If the file can't be edited or an edit
    /// doesn't apply, returns the reason and leaves the document as it was.
    pub fn set_layer(&mut self, edits: &[Edit]) -> Result<(), EditError> {
        let layer = self.user_layer(edits)?;
        let previous = std::mem::replace(&mut self.layer, layer);
        if let Err(error) = self.show_layer() {
            self.layer = previous;
            self.show_layer()
                .expect("the previous layer applied to the same file");
            return Err(error);
        }
        Ok(())
    }

    /// Rebuilds `pdf` from the opened bytes and `layer`.
    fn show_layer(&mut self) -> Result<(), EditError> {
        // Drop the PDF shown, and everything read from it, first: its view of
        // the arena would keep the arena from reusing the tail it holds.
        self.pdf = self.source.clone();
        // Cached outlines and images are keyed by objects the layer can rewrite.
        self.cache = Cache::default();
        if self.layer.edits.is_empty() {
            return Ok(());
        }
        let mut error = None;
        let view = self.arena.append_with(|offset| {
            self.layer
                .update(&self.source, offset, None)
                .unwrap_or_else(|e| {
                    error = Some(e);
                    Vec::new()
                })
        });
        if let Some(error) = error {
            return Err(error);
        }
        self.pdf = Arc::new(Pdf::new(view).map_err(|_| EditError::Damaged)?);
        Ok(())
    }

    /// The file to save: the opened bytes followed by one incremental update
    /// holding `edits` (in displayed page points, as for
    /// [`Document::set_layer`]), with `modified` (Unix seconds) as each written
    /// annotation's `/M`. With no edits, the opened bytes. The displayed layer
    /// is neither read nor changed.
    pub fn save(&self, edits: &[Edit], modified: i64) -> Result<Vec<u8>, EditError> {
        self.user_layer(edits)?.apply(&self.source, Some(modified))
    }

    /// Why the file can't be edited (encrypted or damaged), or `None` if it can.
    pub fn edit_error(&self) -> Option<EditError> {
        hayro_edit::check(&self.source).err()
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
        let mut doc = Document::new(blank_page()).unwrap();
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
