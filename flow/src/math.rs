//! LaTeX formulas laid out by RaTeX. RaTeX places KaTeX's glyphs; each is
//! set from the document's or the system's math and serif faces by its
//! character, and rules and stretched delimiters are drawn as RaTeX gives
//! them.

use std::sync::Arc;

use feuillet_page::kurbo::{Affine, BezPath, Rect};
use feuillet_page::peniko::{Color, Fill, FontData};
use feuillet_page::{GlyphRun, Op, PathOp, PathPaint, RunGlyph};
use parley::PositionedLayoutItem;
use ratex_types::display_item::DisplayItem;
use ratex_types::math_style::MathStyle;
use ratex_types::path_command::PathCommand;

use super::{Context, Paragraph};
use crate::tree::{Family, FontStyle, Generic, Style, WhiteSpace};

/// A laid-out formula: its box in points, the baseline `height` below its
/// top, and what it draws from its top left.
pub(crate) struct Formula {
    pub width: f64,
    pub height: f64,
    pub depth: f64,
    pub ops: Vec<Op>,
}

/// A glyph found for a KaTeX face and character.
#[derive(Clone)]
pub(crate) struct Found {
    font: FontData,
    id: u32,
    coords: Vec<i16>,
    skew: f32,
}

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
    let root = ratex_layout::layout(&nodes, &options);
    let list = ratex_layout::to_display_list(&root);
    let em = f64::from(style.font_size) * cx.scale;
    let paint = |color: ratex_types::color::Color| Color::new([color.r, color.g, color.b, color.a]);
    let mut ops = Vec::new();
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
                ops.push(Op::Glyphs(Box::new(GlyphRun {
                    font: found.font,
                    size: (em * scale) as f32,
                    coords: found.coords,
                    skew: found.skew,
                    transform: Affine::translate((x * em, y * em)),
                    color: paint(*color),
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
                ..
            } => ops.push(Op::Rect {
                rect: Rect::new(
                    x * em,
                    (y - thickness / 2.) * em,
                    (x + width) * em,
                    (y + thickness / 2.) * em,
                ),
                color: paint(*color),
            }),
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
                        PathPaint::Stroke(feuillet_page::kurbo::Stroke::new(0.04))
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

/// The glyph for `c` in the face standing in for a KaTeX font.
fn glyph(cx: &mut Context, font: &str, c: char) -> Option<Found> {
    let key = (Arc::<str>::from(font), c);
    if let Some(found) = cx.glyphs.get(&key) {
        return found.clone();
    }
    let italic = font.ends_with("Italic") || font.starts_with("Math-");
    let bold = font.contains("Bold");
    let generic = match font.split('-').next().unwrap_or("") {
        "SansSerif" => Generic::SansSerif,
        "Typewriter" => Generic::Monospace,
        "Caligraphic" | "Script" => Generic::Cursive,
        "Fraktur" => Generic::Fantasy,
        _ => Generic::Serif,
    };
    let style = Style {
        font_family: Arc::new([Family::Generic(Generic::Math), Family::Generic(generic)]),
        font_style: if italic {
            FontStyle::Italic
        } else {
            FontStyle::Normal
        },
        font_weight: if bold { 700 } else { 400 },
        white_space: WhiteSpace::Pre,
        ..Style::default()
    };
    let mut paragraph = Paragraph::new(Arc::new(style), f64::MAX);
    paragraph.push_text(c.encode_utf8(&mut [0; 4]), 0..0, 0);
    let found = paragraph.build(cx).and_then(|layout| {
        let line = layout.lines().next()?;
        line.items().find_map(|item| match item {
            PositionedLayoutItem::GlyphRun(run) => {
                let glyph = run.glyphs().next()?;
                let font_run = run.run();
                Some(Found {
                    font: font_run.font().clone(),
                    id: glyph.id,
                    coords: font_run
                        .normalized_coords()
                        .iter()
                        .map(|coord| coord.to_bits())
                        .collect(),
                    skew: font_run
                        .synthesis()
                        .skew()
                        .map_or(0., |degrees| degrees.to_radians().tan()),
                })
            }
            PositionedLayoutItem::InlineBox(_) => None,
        })
    });
    cx.glyphs.insert(key, found.clone());
    found
}
