//! Colors to read a laid out document in.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use feuillet_page::kurbo::Rect;
use feuillet_page::peniko::Color;
use feuillet_page::{DisplayList, Op, Part, PartKind, PixelRect, Raster};
use rustc_hash::FxHashMap;

/// The colors that take the place of black on white in an EPUB or Markdown
/// document. The document's own colors move with them: each keeps its hue and
/// its share of the contrast between text and paper, so grey text stays fainter than black
/// text and a tinted box stays a tint of the page. So do those of pictures
/// drawn on white, such as equations and diagrams; photos keep theirs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Theme {
    pub paper: [u8; 3],
    pub text: [u8; 3],
}

impl Theme {
    /// Light text on dark paper.
    fn is_dark(&self) -> bool {
        oklab(self.text.map(channel))[0] > oklab(self.paper.map(channel))[0]
    }

    fn color(&self, color: Color) -> Color {
        let [r, g, b, alpha] = color.components;
        let [light, a, b] = oklab([r, g, b]);
        let paper = oklab(self.paper.map(channel));
        let text = oklab(self.text.map(channel));
        // By contrast, since the same steps of lightness fade text much more
        // on dark paper than on white. A grey's luminance is its lightness
        // cubed.
        let depth = |light: f32| (light.clamp(0., 1.).powi(3) + 0.05).ln();
        let (black, white) = (depth(0.), depth(1.));
        let place = (depth(light) - black) / (white - black);
        let mix = |text: f32, paper: f32| text + (paper - text) * place;
        let light = (mix(depth(text[0]), depth(paper[0])).exp() - 0.05).cbrt();
        let (tint_a, tint_b) = (mix(text[1], paper[1]), mix(text[2], paper[2]));
        // As much of the color as the screen can show that light or dark.
        let tinted = |share: f32| srgb([light, tint_a + a * share, tint_b + b * share]);
        let shows = |rgb: [f32; 3]| rgb.iter().all(|c| (-0.001..=1.001).contains(c));
        let (mut share, mut step) = (1., 0.5);
        if !shows(tinted(1.)) {
            share = 0.;
            for _ in 0..8 {
                if shows(tinted(share + step)) {
                    share += step;
                }
                step /= 2.;
            }
        }
        let [r, g, b] = tinted(share).map(|c| c.clamp(0., 1.));
        Color::new([r, g, b, alpha])
    }

    /// A page's drawing on its paper, which is `page`.
    pub(crate) fn page(&self, list: DisplayList, page: Rect) -> DisplayList {
        let [r, g, b] = self.paper;
        // Past the page's edges, where the renderer cuts it off, so that it
        // covers their pixels whole.
        let paper = Op::Rect {
            rect: page.inflate(16., 16.),
            color: Color::from_rgb8(r, g, b),
        };
        let mut list = self.list(list);
        list.ops.insert(0, paper);
        list
    }

    pub(crate) fn list(&self, mut list: DisplayList) -> DisplayList {
        for op in &mut list.ops {
            match op {
                Op::Glyphs(run) => run.color = self.color(run.color),
                Op::Rect { color, .. } => *color = self.color(*color),
                Op::Path(path) => path.color = self.color(path.color),
                Op::Image(image) => {
                    image.raster = Arc::new(Picture {
                        raster: image.raster.clone(),
                        theme: *self,
                    })
                }
                Op::PushClip(_) | Op::PopClip => {}
            }
        }
        list
    }

    pub(crate) fn part(&self, mut part: Part) -> Part {
        if let PartKind::Box {
            background,
            borders,
        } = &mut part.kind
        {
            *background = background.map(|color| self.color(color));
            for (_, color) in borders {
                *color = self.color(*color);
            }
        }
        part
    }
}

/// A picture in a theme's colors if it's drawn on white. Any other keeps its
/// own, on white where it is transparent if the paper is dark, since what is
/// drawn there in black wouldn't show.
struct Picture {
    raster: Arc<dyn Raster>,
    theme: Theme,
}

/// Whether each picture seen is drawn on white, by its key.
static DRAWN: Mutex<BTreeMap<u128, bool>> = Mutex::new(BTreeMap::new());
/// Enough pixels to tell.
const SAMPLED: u64 = 1 << 21;

impl Picture {
    /// Equations, plots and diagrams, shaded ones too, are at least a third
    /// white; photos aren't, even with a white border. A character can be
    /// mostly ink, but is small and has no color.
    fn is_drawing(&self) -> Option<bool> {
        let key = self.raster.key();
        if let Some(drawn) = DRAWN.lock().ok()?.get(&key) {
            return Some(*drawn);
        }
        let (width, height) = self.raster.size();
        let most = self.raster.max_reduction().max(1);
        let mut reduction = 1;
        while reduction * 2 <= most
            && u64::from(width) * u64::from(height) > SAMPLED * u64::from(reduction).pow(2)
        {
            reduction *= 2;
        }
        let whole = PixelRect {
            x: 0,
            y: 0,
            width,
            height,
        };
        let mut pixels = Vec::new();
        self.raster.render(whole, reduction, &mut pixels)?;
        let pixels = pixels.as_chunks::<4>().0;
        let white = |p: &&[u8; 4]| on_white(**p).iter().all(|c| *c >= 232);
        let grey = |p: &[u8; 4]| {
            let [r, g, b] = on_white(*p);
            r.max(g).max(b) - r.min(g).min(b) <= 24
        };
        let drawn = pixels.iter().filter(white).count() * 20 >= pixels.len() * 7
            || width.max(height) <= 64 && pixels.iter().all(grey);
        DRAWN.lock().ok()?.insert(key, drawn);
        Some(drawn)
    }
}

impl Raster for Picture {
    fn size(&self) -> (u32, u32) {
        self.raster.size()
    }

    fn key(&self) -> u128 {
        let [paper, text] = [self.theme.paper, self.theme.text]
            .map(|[r, g, b]| u128::from(u32::from_be_bytes([1, r, g, b])));
        self.raster.key() ^ (paper << 32 | text).wrapping_mul(0x5bd1_e995_9e37_79b9_85eb_ca87)
    }

    /// Colors change before pixels are averaged: thin dark lines averaged
    /// with white first would be fainter than ones in the theme's colors.
    fn max_reduction(&self) -> u32 {
        1
    }

    fn render(&self, region: PixelRect, reduction: u32, out: &mut Vec<u8>) -> Option<(u32, u32)> {
        let drawing = self.is_drawing().unwrap_or(false);
        let size = self.raster.render(region, reduction, out)?;
        let pixels = out.as_chunks_mut::<4>().0;
        if drawing {
            let mut themed = FxHashMap::default();
            for [r, g, b, _] in pixels {
                [*r, *g, *b] = *themed.entry([*r, *g, *b]).or_insert_with(|| {
                    let color = self.theme.color(Color::from_rgb8(*r, *g, *b));
                    let [r, g, b, _] = color.to_rgba8().to_u8_array();
                    [r, g, b]
                });
            }
        } else if self.theme.is_dark() {
            for pixel in pixels.iter_mut().filter(|p| p[3] < 255) {
                let [r, g, b] = on_white(*pixel);
                *pixel = [r, g, b, 255];
            }
        }
        Some(size)
    }
}

fn on_white([r, g, b, alpha]: [u8; 4]) -> [u8; 3] {
    let alpha = u16::from(alpha);
    [r, g, b].map(|c| ((u16::from(c) * alpha + 255 * (255 - alpha) + 127) / 255) as u8)
}

fn channel(value: u8) -> f32 {
    f32::from(value) / 255.
}

/// Oklab, in which equal steps of lightness look equal whatever the hue.
fn oklab(rgb: [f32; 3]) -> [f32; 3] {
    let [r, g, b] = rgb.map(|c| {
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    });
    let l = (0.412_221_46 * r + 0.536_332_55 * g + 0.051_445_995 * b).cbrt();
    let m = (0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_96 * b).cbrt();
    let s = (0.088_302_46 * r + 0.281_718_85 * g + 0.629_978_7 * b).cbrt();
    [
        0.210_454_26 * l + 0.793_617_8 * m - 0.004_072_047 * s,
        1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s,
        0.025_904_037 * l + 0.782_771_77 * m - 0.808_675_77 * s,
    ]
}

fn srgb([light, a, b]: [f32; 3]) -> [f32; 3] {
    let l = (light + 0.396_337_78 * a + 0.215_803_76 * b).powi(3);
    let m = (light - 0.105_561_346 * a - 0.063_854_17 * b).powi(3);
    let s = (light - 0.089_484_18 * a - 1.291_485_5 * b).powi(3);
    [
        4.076_741_7 * l - 3.307_711_6 * m + 0.230_969_94 * s,
        -1.268_438 * l + 2.609_757_4 * m - 0.341_319_4 * s,
        -0.004_196_086 * l - 0.703_418_6 * m + 1.707_614_7 * s,
    ]
    .map(|c| {
        if c <= 0.003_130_8 {
            c * 12.92
        } else {
            1.055 * c.powf(1. / 2.4) - 0.055
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_move_with_the_paper_and_the_text() {
        let to = |theme: Theme, [r, g, b]: [u8; 3]| {
            let [r, g, b, _] = theme
                .color(Color::from_rgb8(r, g, b))
                .to_rgba8()
                .to_u8_array();
            [r, g, b]
        };
        let usual = Theme {
            paper: [255; 3],
            text: [0; 3],
        };
        let dark = Theme {
            paper: [28, 30, 34],
            text: [220, 216, 205],
        };
        assert!(dark.is_dark() && !usual.is_dark());
        for color in [[0, 0, 238], [255, 255, 0], [51, 51, 51], [150, 20, 20]] {
            let same = to(usual, color);
            assert!(
                color.iter().zip(same).all(|(a, b)| a.abs_diff(b) <= 1),
                "{color:?} became {same:?}"
            );
        }
        assert_eq!(to(dark, [0; 3]), dark.text);
        assert_eq!(to(dark, [255; 3]), dark.paper);
        // Dark grey text is nearly as easy to read as black text.
        let [r, ..] = to(dark, [51; 3]);
        assert!((170..220).contains(&r), "{r}");
        // A link stays blue and gets light enough to read.
        let [r, _, b] = to(dark, [0, 0, 238]);
        assert!(b > 200 && r < b);
    }
}
