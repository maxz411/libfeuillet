//! LaTeX formulas laid out by RaTeX and set in KaTeX's own fonts, which
//! this feature builds in (`fonts/katex`, SIL Open Font License 1.1), so a
//! formula looks the same everywhere and as KaTeX draws it.

use std::sync::{Arc, OnceLock};

use feuillet_page::kurbo::{Affine, BezPath, Rect, Stroke};
use feuillet_page::peniko::{Blob, Color, Fill, FontData};
use feuillet_page::{GlyphRun, Op, PathOp, PathPaint, RunGlyph};
use parley::PositionedLayoutItem;
use ratex_types::display_item::DisplayItem;
use ratex_types::math_style::MathStyle;
use ratex_types::path_command::PathCommand;
use read_fonts::{FontRef, TableProvider};

use super::{Context, Paragraph};
use crate::tree::{Family, Generic, Style, WhiteSpace};

macro_rules! katex {
    ($($name:literal),* $(,)?) => {
        [$(($name, include_bytes!(concat!("../fonts/katex/KaTeX_", $name, ".ttf")).as_slice())),*]
    };
}

/// KaTeX's faces by the names RaTeX gives them.
const FACES: [(&str, &[u8]); 20] = katex!(
    "AMS-Regular",
    "Caligraphic-Bold",
    "Caligraphic-Regular",
    "Fraktur-Bold",
    "Fraktur-Regular",
    "Main-Bold",
    "Main-BoldItalic",
    "Main-Italic",
    "Main-Regular",
    "Math-BoldItalic",
    "Math-Italic",
    "SansSerif-Bold",
    "SansSerif-Italic",
    "SansSerif-Regular",
    "Script-Regular",
    "Size1-Regular",
    "Size2-Regular",
    "Size3-Regular",
    "Size4-Regular",
    "Typewriter-Regular",
);

/// One blob per face for the life of the process, so renderers cache
/// their outlines once.
fn faces() -> &'static [FontData] {
    static FONTS: OnceLock<Vec<FontData>> = OnceLock::new();
    FONTS.get_or_init(|| {
        FACES
            .iter()
            .map(|(_, bytes)| FontData::new(Blob::new(Arc::new(*bytes)), 0))
            .collect()
    })
}

/// A laid-out formula: its box in points, the baseline `height` below its
/// top, and what it draws from its top left.
pub(crate) struct Formula {
    pub width: f64,
    pub height: f64,
    pub depth: f64,
    pub ops: Vec<Op>,
}

/// Closes the gap RaTeX leaves before an indexed root's surd.
///
/// RaTeX reserves the index's width ahead of the surd but draws the index
/// over the surd's hook, as KaTeX does, so the reserved width shows as space.
/// KaTeX overlaps them (`margin-right: -10mu` on the index), so the surd
/// starts at `index width − 5mu`. Returns how much narrower `node` became;
/// rows shrink by their children's savings, other boxes keep their width and
/// re-centre what changed.
fn tighten_roots(node: &mut ratex_layout::LayoutBox) -> f64 {
    use ratex_layout::layout_box::BoxContent;
    let saved = match &mut node.content {
        BoxContent::HBox(children) => children.iter_mut().map(tighten_roots).sum(),
        // Scripts follow their base, so a base's saving is the whole box's.
        BoxContent::SupSub { base, sup, sub, .. } => {
            for script in [sup, sub].into_iter().flatten() {
                tighten_roots(script);
            }
            tighten_roots(base)
        }
        BoxContent::Radical {
            body,
            index,
            index_offset,
            ..
        } => {
            // The surd and rule run up to the body, so its saving is ours too.
            let mut saved = tighten_roots(body);
            if let Some(index) = index {
                tighten_roots(index);
                // RaTeX's offset is the index width plus a 0.05em kern.
                let tight = (*index_offset - 0.05 - 5. / 18.).max(0.);
                saved += *index_offset - tight;
                *index_offset = tight;
            }
            saved
        }
        content => {
            for child in children_mut(content) {
                tighten_roots(child);
            }
            0.
        }
    };
    node.width -= saved;
    saved
}

/// The boxes nested in a box other than a row or a root.
fn children_mut(
    content: &mut ratex_layout::layout_box::BoxContent,
) -> Vec<&mut ratex_layout::LayoutBox> {
    use ratex_layout::layout_box::{BoxContent, VBoxChildKind};
    match content {
        BoxContent::VBox(children) => children
            .iter_mut()
            .filter_map(|child| match &mut child.kind {
                VBoxChildKind::Box(node) => Some(&mut **node),
                VBoxChildKind::Kern(_) => None,
            })
            .collect(),
        BoxContent::Fraction { numer, denom, .. } => vec![numer, denom],
        BoxContent::OpLimits { base, sup, sub, .. } => [Some(base), sup.as_mut(), sub.as_mut()]
            .into_iter()
            .flatten()
            .map(|b| &mut **b)
            .collect(),
        BoxContent::Accent { base, .. } => vec![base],
        BoxContent::LeftRight { inner, .. } => vec![inner],
        BoxContent::Array { cells, .. } => cells.iter_mut().flatten().collect(),
        _ => Vec::new(),
    }
}

/// The font and glyph a formula's character is set with.
#[derive(Clone)]
pub(crate) struct Found {
    font: FontData,
    id: u32,
}

/// Lays a formula out, or `None` if RaTeX can't parse it, so its source
/// shows instead.
pub(crate) fn lay_out(
    cx: &mut Context,
    tex: &str,
    display: bool,
    style: &Style,
) -> Option<Formula> {
    let nodes = ratex_parser::parse(tex).ok()?;
    let [r, g, b, a] = style.color;
    let options = ratex_layout::LayoutOptions {
        style: if display {
            MathStyle::Display
        } else {
            MathStyle::Text
        },
        color: ratex_types::color::Color {
            r: f32::from(r) / 255.,
            g: f32::from(g) / 255.,
            b: f32::from(b) / 255.,
            a: f32::from(a) / 255.,
        },
        ..ratex_layout::LayoutOptions::default()
    };
    let mut root = ratex_layout::layout(&nodes, &options);
    tighten_roots(&mut root);
    let list = ratex_layout::to_display_list(&root);
    if !(list.width.is_finite() && list.height.is_finite() && list.depth.is_finite()) {
        return None;
    }
    let em = f64::from(style.font_size) * cx.scale;
    let paint = |color: ratex_types::color::Color| Color::new([color.r, color.g, color.b, color.a]);
    let mut ops: Vec<Op> = Vec::new();
    for item in &list.items {
        match item {
            DisplayItem::GlyphPath {
                x,
                y,
                scale,
                font,
                char_code,
                color,
            } => {
                let Some(c) = char::from_u32(*char_code) else {
                    continue;
                };
                let Some(found) = glyph(cx, font, c) else {
                    continue;
                };
                let size = (em * scale) as f32;
                let color = paint(*color);
                let (x, y) = (x * em, y * em);
                // Glyphs of one face, size and color on one baseline share
                // a run.
                if let Some(Op::Glyphs(run)) = ops.last_mut()
                    && run.font.data.id() == found.font.data.id()
                    && run.size == size
                    && run.color == color
                    && run.transform.translation().y == y
                {
                    let x0 = run.transform.translation().x;
                    run.glyphs.push(RunGlyph {
                        id: found.id,
                        x: (x - x0) as f32,
                        y: 0.,
                    });
                    continue;
                }
                ops.push(Op::Glyphs(Box::new(GlyphRun {
                    font: found.font,
                    size,
                    coords: Vec::new(),
                    skew: 0.,
                    transform: Affine::translate((x, y)),
                    color,
                    glyphs: vec![RunGlyph {
                        id: found.id,
                        x: 0.,
                        y: 0.,
                    }],
                })));
            }
            DisplayItem::Line {
                x,
                y,
                width,
                thickness,
                color,
                dashed,
            } => {
                let rule = |x0: f64, x1: f64| Op::Rect {
                    rect: Rect::new(
                        x0 * em,
                        (y - thickness / 2.) * em,
                        x1 * em,
                        (y + thickness / 2.) * em,
                    ),
                    color: paint(*color),
                };
                if *dashed {
                    let dash = 4. * thickness;
                    let mut at = *x;
                    while at < x + width {
                        ops.push(rule(at, (at + dash).min(x + width)));
                        at += 2. * dash;
                    }
                } else {
                    ops.push(rule(*x, x + width));
                }
            }
            DisplayItem::Rect {
                x,
                y,
                width,
                height,
                color,
            } => ops.push(Op::Rect {
                rect: Rect::new(x * em, y * em, (x + width) * em, (y + height) * em),
                color: paint(*color),
            }),
            DisplayItem::Path {
                x,
                y,
                commands,
                fill,
                color,
            } => {
                let mut path = BezPath::new();
                for command in commands {
                    match *command {
                        PathCommand::MoveTo { x, y } => path.move_to((x, y)),
                        PathCommand::LineTo { x, y } => path.line_to((x, y)),
                        PathCommand::QuadTo { x1, y1, x, y } => path.quad_to((x1, y1), (x, y)),
                        PathCommand::CubicTo {
                            x1,
                            y1,
                            x2,
                            y2,
                            x,
                            y,
                        } => path.curve_to((x1, y1), (x2, y2), (x, y)),
                        PathCommand::Close => path.close_path(),
                    }
                }
                ops.push(Op::Path(Box::new(PathOp {
                    path,
                    transform: Affine::scale(em).then_translate((x * em, y * em).into()),
                    color: paint(*color),
                    paint: if *fill {
                        PathPaint::Fill(Fill::NonZero)
                    } else {
                        PathPaint::Stroke(Stroke::new(0.04))
                    },
                })));
            }
        }
    }
    Some(Formula {
        width: list.width * em,
        height: list.height * em,
        depth: list.depth * em,
        ops,
    })
}

/// The glyph for `c` in the KaTeX face RaTeX names, else in KaTeX's main
/// face; a character KaTeX has no glyph for at all (text in a script it
/// doesn't cover) comes from the document's or the system's serif.
fn glyph(cx: &mut Context, face: &str, c: char) -> Option<Found> {
    let key = (Arc::<str>::from(face), c);
    if let Some(found) = cx.glyphs.get(&key) {
        return found.clone();
    }
    let in_face = |index: usize| {
        let font = &faces()[index];
        let id = FontRef::new(font.data.data())
            .ok()?
            .cmap()
            .ok()?
            .map_codepoint(c)?
            .to_u32();
        (id != 0).then(|| Found {
            font: font.clone(),
            id,
        })
    };
    let named = FACES.iter().position(|(name, _)| *name == face);
    let main = FACES
        .iter()
        .position(|(name, _)| *name == "Main-Regular")
        .expect("KaTeX's main face");
    let found = named
        .and_then(in_face)
        .or_else(|| in_face(main))
        .or_else(|| fallback(cx, c));
    cx.glyphs.insert(key, found.clone());
    found
}

fn fallback(cx: &mut Context, c: char) -> Option<Found> {
    let style = Style {
        font_family: Arc::new([Family::Generic(Generic::Serif)]),
        white_space: WhiteSpace::Pre,
        ..Style::default()
    };
    let mut paragraph = Paragraph::new(Arc::new(style), 0., None);
    paragraph.push_text(c.encode_utf8(&mut [0; 4]), 0..0, 0);
    let shaped = paragraph.build(cx, false)?;
    let line = shaped.layout.lines().next()?;
    line.items().find_map(|item| match item {
        PositionedLayoutItem::GlyphRun(run) => {
            let glyph = run.glyphs().next()?;
            (glyph.id != 0).then(|| Found {
                font: run.run().font().clone(),
                id: glyph.id,
            })
        }
        PositionedLayoutItem::InlineBox(_) => None,
    })
}
