//! Collect the text layer in drawing order, using the same transform as the scene.
use crate::{Document, device::UNITS_PER_EM, document::interpret};
use hayro_interpret::font::{Glyph, GlyphRun};
use hayro_interpret::hayro_cmap::{BfString, WritingMode};
use hayro_interpret::util::x_y_advances;
use hayro_interpret::{
    BlendMode, ClipPath, Device, DrawMode, DrawProps, Image, ImageDrawProps, SoftMask,
};
use vello::kurbo::{Affine, BezPath, Point, Rect, Vec2};

/// One non-space glyph. A ligature can represent several Unicode characters.
#[derive(Debug)]
pub struct TextGlyph {
    /// Half-open UTF-8 byte range in the containing line's text.
    pub bytes: std::ops::Range<usize>,
    /// Approximate typographic bounds in displayed points from the top left.
    pub bounds: Rect,
}

/// One line in the PDF text layer, including invisible text such as OCR.
#[derive(Debug)]
pub struct TextLine {
    pub text: String,
    /// Glyphs in text order. Spaces between words are present only in the string.
    pub glyphs: Vec<TextGlyph>,
    /// Approximate typographic bounds in displayed points from the top left.
    pub bounds: Rect,
}

/// What a host needs to decide whether to complement the text layer with OCR.
#[derive(Debug, Default)]
pub struct TextLayer {
    pub lines: Vec<TextLine>,
    /// Fraction of the page covered by image bounding boxes, capped at one.
    /// Overlap is counted twice. Clipping paths and transparency are ignored.
    pub image_fraction: f64,
}

impl Document {
    /// Lines in drawing order. Fonts without a Unicode mapping may yield no text.
    pub fn text_lines(&self, page: usize) -> Vec<TextLine> {
        self.text_layer(page).lines
    }

    /// Text and image coverage in a single interpretation of the page.
    pub fn text_layer(&self, page: usize) -> TextLayer {
        let bounds = self.page_size(page).to_rect();
        let mut device = TextDevice {
            bounds,
            ..Default::default()
        };
        interpret(&self.pdf.pages()[page], bounds, &self.settings, &mut device);
        TextLayer {
            lines: device.lines,
            image_fraction: device.image_fraction,
        }
    }
}

#[derive(Default)]
struct TextDevice {
    bounds: Rect,
    image_fraction: f64,
    lines: Vec<TextLine>,
    origin: Point,
    direction: Vec2,
    line_em: f64,
    end: Point,
    space: bool,
    previous: Vec<(Affine, Option<BfString>)>,
}

fn width(glyph: &Glyph<'_>) -> f64 {
    match glyph {
        Glyph::Outline(g) => g.advance_width(),
        Glyph::Type3(g) => g.advance_width(),
    }
    .filter(|w| *w > 0.)
    .map(f64::from)
    .unwrap_or(UNITS_PER_EM * 0.5)
}

// A substitute outline can be stretched to the PDF width, which advance_width
// already includes. Prefer the scale confirmed by the pen. Without a second
// origin, trust the glyph transform so single-letter Tj runs retain Tz and Tm.
fn horizontal_metrics(run: &GlyphRun<'_, '_>) -> (f64, f64) {
    let glyphs = run.glyphs();
    let (x, y) = x_y_advances(&glyphs[0].transform());
    let scale = x.hypot();
    if glyphs.len() < 2 || run.writing_mode() == WritingMode::Vertical || scale == 0. {
        return (scale, 0.);
    }
    let axis = x.normalize();
    let unit = y.hypot();
    let mut uniform = true;
    let mut extra = f64::INFINITY;
    let mut scaled_extra = f64::INFINITY;
    for pair in glyphs.windows(2) {
        let delta = pair[1].transform().translation() - pair[0].transform().translation();
        let step = delta.dot(axis);
        let advance = width(&pair[0]);
        let local = x_y_advances(&pair[0].transform()).0.hypot();
        if (step - local * advance).abs() < unit * 5. {
            return (local, 0.);
        }
        uniform &= (local - scale).abs() < unit * 0.001;
        extra = extra.min(step - unit * advance);
        scaled_extra = scaled_extra.min(step - scale * advance);
    }
    let (scale, spacing) = if uniform && scaled_extra.abs() < extra.abs() {
        (scale, scaled_extra)
    } else {
        (unit, extra)
    };
    // The run contains positions, not the original Tc or TJ operators. Treat
    // small regular gaps as tracking, but keep word-sized gaps in spaced math.
    let tracking = if spacing < scale * UNITS_PER_EM * 0.25 {
        spacing.max(0.)
    } else {
        0.
    };
    (scale, tracking)
}

impl TextDevice {
    fn break_line(&mut self) {
        self.direction = Vec2::ZERO;
        self.space = false;
    }
}

// Match the whole run, including its Unicode mappings. PDFs may overprint a
// word slightly offset to embolden it, or paint its fill and stroke separately.
fn overprints(a: Affine, b: Affine) -> bool {
    let (x, y) = x_y_advances(&a);
    a.as_coeffs()[..4] == b.as_coeffs()[..4]
        && (a.translation() - b.translation()).hypot()
            <= x.hypot().min(y.hypot()) * UNITS_PER_EM * 0.03
}

impl<'a> Device<'a> for TextDevice {
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        let glyphs = run.glyphs();
        if glyphs.is_empty()
            || (self.previous.len() == glyphs.len()
                && self
                    .previous
                    .iter()
                    .zip(glyphs)
                    .all(|((matrix, text), glyph)| {
                        overprints(*matrix, props.transform * glyph.transform())
                            && *text == glyph.as_unicode()
                    }))
        {
            return;
        }
        self.previous.clear();
        let (unit, tracking) = horizontal_metrics(run);
        for glyph in glyphs {
            let transform = props.transform * glyph.transform();
            let value = glyph.as_unicode();
            self.previous.push((transform, value.clone()));
            let Some(value) = value else {
                // Missing Unicode does not imply a change of baseline.
                self.space = true;
                continue;
            };
            let mut buffer = [0; 4];
            let text: &str = match &value {
                BfString::Char(c) => c.encode_utf8(&mut buffer),
                BfString::String(s) => s,
            };
            if text.trim().is_empty() {
                self.space = true;
                continue;
            }
            let origin = transform * Point::ORIGIN;
            let (x, y) = x_y_advances(&transform);
            let local_x = x_y_advances(&glyph.transform()).0.hypot();
            if local_x == 0. {
                self.break_line();
                continue;
            }
            let advance = width(glyph) * unit / local_x;
            let (along, across) = match run.writing_mode() {
                WritingMode::Horizontal => (x * (advance + tracking / local_x), y * UNITS_PER_EM),
                WritingMode::Vertical => (-y * UNITS_PER_EM, x * UNITS_PER_EM),
            };
            let em = across.hypot();
            if !transform.is_finite() || !along.is_finite() || along.hypot() == 0. || em == 0. {
                self.break_line();
                continue;
            }
            let direction = along.normalize();
            let bounds = transform
                .transform_rect_bbox(Rect::new(0., -200., advance, 800.))
                .intersect(self.bounds);
            if bounds.is_zero_area() {
                self.break_line();
                continue;
            }

            // Text operators can change font or reposition within a single line.
            // Keep neighbouring runs together, but split widely separated columns.
            let gap = (origin - self.end).dot(direction);
            if let Some(line) = self.lines.last_mut()
                && self.direction.dot(direction) > 0.99
                && (origin - self.origin).cross(direction).abs() < em.max(self.line_em) * 0.5
                && (-em..em * 4.).contains(&gap)
            {
                if self.space || gap > em * 0.16 {
                    line.text.push(' ');
                }
                let start = line.text.len();
                line.text.push_str(text);
                line.glyphs.push(TextGlyph {
                    bytes: start..line.text.len(),
                    bounds,
                });
                line.bounds = line.bounds.union(bounds);
                self.line_em = self.line_em.max(em);
            } else {
                self.lines.push(TextLine {
                    text: text.into(),
                    glyphs: vec![TextGlyph {
                        bytes: 0..text.len(),
                        bounds,
                    }],
                    bounds,
                });
                self.line_em = em;
                self.origin = origin;
                self.direction = direction;
            }
            self.space = false;
            self.end = origin + along;
        }
    }

    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'_>, _: &DrawMode) {}
    fn draw_image(&mut self, image: Image<'a, '_>, props: ImageDrawProps<'a>) {
        // Hayro supplies pixel dimensions and placement before decoding the image.
        let frame = Rect::new(0., 0., f64::from(image.width()), f64::from(image.height()));
        let rect = props
            .transform
            .transform_rect_bbox(frame)
            .intersect(self.bounds);
        let fraction = rect.width() * rect.height() / (self.bounds.width() * self.bounds.height());
        if fraction.is_finite() {
            self.image_fraction = (self.image_fraction + fraction).min(1.);
        }
    }
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn pop_clip(&mut self) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'a>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
    }
    fn pop_transparency_group(&mut self) {}
}
