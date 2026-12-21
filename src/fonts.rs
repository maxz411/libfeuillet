//! Glyph outlines from the fonts of a display list's glyph runs, in the space
//! hayro hands PDF glyphs out in, so both go through the same rasterizer.
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Mutex};

use feuillet_page::peniko::FontData;
use rustc_hash::FxHashMap;
use skrifa::raw::types::F2Dot14;
use skrifa::{Font, HintOptions, OutlineSource, PathSink, RasterTarget, ScalerFont};
use vello::kurbo::{Affine, BezPath};

use crate::device::UNITS_PER_EM;

/// One face of a font file at one variable instance.
pub(crate) struct Face {
    unhinted: ScalerFont,
    font: Font,
    /// Scalers fitted to the pixel grid, by size in pixels per em; `None`
    /// where the font can't be hinted.
    hinted: Mutex<FxHashMap<u32, Option<Arc<ScalerFont>>>>,
    /// Identifies the face's outlines, for glyph cache keys.
    key: u128,
}

/// A glyph of a [`Face`].
#[derive(Clone)]
pub(crate) struct FontGlyph {
    face: Arc<Face>,
    id: u32,
    key: u128,
}

impl FontGlyph {
    /// Identifies the glyph's outline, like hayro's `glyph_key`.
    pub(crate) fn key(&self) -> u128 {
        self.key
    }

    /// The outline for 1000 units per em, y up, as hayro's `outline`.
    pub(crate) fn outline(&self) -> BezPath {
        let mut path = Path::default();
        if let Some(outline) = self.face.unhinted.outline(self.id.into()) {
            let _ = outline.draw(skrifa::DrawMemory::Scratch, &mut path);
        }
        path.0
    }

    /// The outline hinted at `ppem`, in the same space as [`Self::outline`],
    /// or `None` if the font can't be hinted.
    pub(crate) fn hinted_outline(&self, ppem: f32) -> Option<BezPath> {
        let scaler = {
            let mut hinted = self.face.hinted.lock().ok()?;
            hinted
                .entry(ppem.to_bits())
                .or_insert_with(|| {
                    if self.face.font.is_hint_reliant() {
                        return None;
                    }
                    let options = match self.face.unhinted.outline_source() {
                        Some(OutlineSource::Glyf) => HintOptions::auto(),
                        _ => HintOptions::interpreter(),
                    };
                    let scaler = ScalerFont::hinted(
                        self.face.font.clone(),
                        ppem,
                        options.with_target(RasterTarget::Light),
                    );
                    scaler.is_hinted().then(|| Arc::new(scaler))
                })
                .clone()?
        };
        let mut path = Path::default();
        scaler
            .outline(self.id.into())?
            .draw(skrifa::DrawMemory::Scratch, &mut path)
            .ok()?;
        Some(Affine::scale(UNITS_PER_EM / f64::from(ppem)) * path.0)
    }
}

/// Faces by font blob, index and variation coordinates; `None` for a font
/// that does not parse.
type FaceMap = FxHashMap<(u64, u32, Vec<i16>), Option<Arc<Face>>>;

/// The faces a document's glyph runs use, opened once each.
#[derive(Default)]
pub(crate) struct Faces(Mutex<FaceMap>);

const MAX_FACES: usize = 256;

impl Faces {
    /// The face of a run, or `None` if its font isn't one skrifa reads.
    pub(crate) fn face(&self, font: &FontData, coords: &[i16]) -> Option<Arc<Face>> {
        let id = (font.data.id(), font.index, coords.to_vec());
        let mut faces = self.0.lock().ok()?;
        if let Some(face) = faces.get(&id) {
            return face.clone();
        }
        if faces.len() >= MAX_FACES {
            faces.clear();
        }
        let face = open(font, coords).map(Arc::new);
        faces.insert(id, face.clone());
        face
    }
}

impl Face {
    /// A glyph of this face.
    pub(crate) fn glyph(self: &Arc<Self>, id: u32) -> FontGlyph {
        let mut hasher = DefaultHasher::new();
        (self.key, id).hash(&mut hasher);
        let low = hasher.finish();
        (id, self.key).hash(&mut hasher);
        FontGlyph {
            face: self.clone(),
            id,
            key: u128::from(hasher.finish()) << 64 | u128::from(low),
        }
    }
}

struct Bytes(FontData);

impl AsRef<[u8]> for Bytes {
    fn as_ref(&self) -> &[u8] {
        self.0.data.data()
    }
}

fn open(font: &FontData, coords: &[i16]) -> Option<Face> {
    let data: Arc<dyn AsRef<[u8]> + Send + Sync> = Arc::new(Bytes(font.clone()));
    let mut face = Font::new(data, font.index)?;
    if !coords.is_empty() {
        face = face
            .instance_builder()
            .normalized_coords(coords.iter().map(|&c| F2Dot14::from_bits(c)))
            .build();
    }
    let mut hasher = DefaultHasher::new();
    // Tell these apart from hayro's keys, which hash other things.
    ("feuillet face", font.data.data(), font.index, coords).hash(&mut hasher);
    let low = hasher.finish();
    coords.hash(&mut hasher);
    Some(Face {
        unhinted: ScalerFont::unhinted(face.clone(), Some(UNITS_PER_EM as f32)),
        font: face,
        hinted: Mutex::default(),
        key: u128::from(hasher.finish()) << 64 | u128::from(low),
    })
}

#[derive(Default)]
struct Path(BezPath);

impl PathSink for Path {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0.move_to((x, y));
    }
    fn line_to(&mut self, x: f32, y: f32) {
        if !self.0.elements().is_empty() {
            self.0.line_to((x, y));
        }
    }
    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        if !self.0.elements().is_empty() {
            self.0.quad_to((cx, cy), (x, y));
        }
    }
    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        if !self.0.elements().is_empty() {
            self.0.curve_to((cx0, cy0), (cx1, cy1), (x, y));
        }
    }
    fn close(&mut self) {
        if !self.0.elements().is_empty() {
            self.0.close_path();
        }
    }
}
