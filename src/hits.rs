//! Hit-testing apart from the document, so it never waits on a render.
use std::sync::Arc;

use hayro_edit::{Edit, Found, Kind, Layer, flags};
use hayro_interpret::hayro_syntax::object::ObjectIdentifier;
use vello::kurbo::{Affine, Point};

/// What a [`Document`](crate::Document) displays at one moment, for
/// hit-testing: the opened file's highlight, underline, strike-out, ink and
/// note annotations as the displayed layer leaves them (removed ones gone,
/// replaced ones as replaced), then the layer's additions, without those
/// flagged hidden and untouched ones without an appearance the renderer
/// draws. Annotations more than one page lists are never offered. It is immutable and shares its data with the document,
/// so it is cheap to make after each [`Document::set_layer`] and can be
/// queried from any thread while the document renders.
///
/// [`Document::set_layer`]: crate::Document::set_layer
#[derive(Clone, Debug)]
pub struct HitTester {
    /// Each page's transform from user space to displayed points from its
    /// top left, and how much it scales lengths.
    pub(crate) spaces: Arc<[(Affine, f64)]>,
    /// Each page's annotations in the opened file, in user space.
    pub(crate) found: Vec<Arc<[Found]>>,
    /// The displayed edits, in user space.
    pub(crate) layer: Arc<Layer>,
}

/// A displayed annotation near a point, from [`HitTester::hits`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hit {
    /// The file's annotation object, for an annotation the opened file has,
    /// replaced or not. `None` for an added one.
    pub object: Option<ObjectIdentifier>,
    /// The index, in the edits of the layer the tester was made from, of the
    /// add or replacement that shows it. `None` for an untouched file one.
    pub edit: Option<usize>,
    pub kind: Kind,
    /// How far the point is from what it draws, in page points; zero on it.
    pub distance: f64,
    /// Whether the point is inside the area it marks: a markup annotation's
    /// quads, such as the words under an underline, or a note's rectangle.
    /// Never for ink.
    pub inside: bool,
}

impl HitTester {
    /// Every displayed annotation within `reach` of `point` on a page, topmost
    /// first, with both in displayed page points from its top left. An
    /// invalid page has none.
    pub fn hits(&self, page: usize, point: Point, reach: f64) -> Vec<Hit> {
        let (Some(&(to_page, scale)), Some(found)) = (self.spaces.get(page), self.found.get(page))
        else {
            return Vec::new();
        };
        let at = to_page.inverse() * point;
        // In drawing order: (object, edit, annotation, whether it's drawn).
        // The renderer skips an untouched annotation without an appearance
        // it can draw; the layer draws every one it writes.
        let mut shown: Vec<_> = found
            .iter()
            .map(|f| (Some(f.object), None, &f.annotation, f.has_appearance))
            .collect();
        for (i, edit) in self.layer.edits.iter().enumerate() {
            match edit {
                Edit::Add {
                    page: p,
                    annotation,
                } if *p == page => shown.push((None, Some(i), annotation, true)),
                Edit::Replace {
                    page: p,
                    object,
                    annotation,
                } if *p == page => {
                    if let Some(s) = shown.iter_mut().find(|s| s.0 == Some(*object)) {
                        *s = (Some(*object), Some(i), annotation, true);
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
            // What the renderer leaves out can't be hit either.
            .filter(|(.., a, drawn)| *drawn && a.flags & (flags::HIDDEN | flags::NO_VIEW) == 0)
            .filter_map(|(object, edit, a, _)| {
                let distance = a.distance(at) * scale;
                (distance <= reach).then(|| Hit {
                    object,
                    edit,
                    kind: a.kind,
                    distance,
                    inside: a.contains(at),
                })
            })
            .collect()
    }
}
