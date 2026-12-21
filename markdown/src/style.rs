//! The built-in stylesheet: every style a Markdown element gets, computed
//! from its parent's. Hierarchy comes from size, weight, color and space;
//! the only lines are the ones that group (quotes, table rows, the
//! footnotes) or that the author asked for (`---`).

use std::sync::Arc;

use feuillet_flow::tree::{
    Border, Break, BreakInside, Family, FontStyle, Generic, Length, LineHeight, Rgba, Style,
    TextAlign, VerticalAlign, WhiteSpace,
};
use pulldown_cmark::BlockQuoteKind;

const TEXT: Rgba = [29, 29, 31, 255];
const MUTED: Rgba = [110, 110, 115, 255];
const LINK: Rgba = [10, 92, 194, 255];
const LINE: Rgba = [222, 222, 226, 255];
const CODE_BACKGROUND: Rgba = [244, 244, 246, 255];
const MARK: Rgba = [255, 241, 168, 255];

const fn px(value: f32) -> Length {
    Length::Px(value)
}

const ZERO: Length = Length::Px(0.);

fn line(width: f32, color: Rgba) -> Border {
    Border { width, color }
}

/// Interns styles, so elements with equal styles share one `Arc`.
pub struct Sheet {
    styles: Vec<Arc<Style>>,
    sans: Arc<[Family]>,
    mono: Arc<[Family]>,
}

impl Sheet {
    pub fn new() -> Self {
        Self {
            styles: Vec::new(),
            sans: Arc::new([Family::Generic(Generic::SansSerif)]),
            mono: Arc::new([Family::Generic(Generic::Monospace)]),
        }
    }

    pub fn intern(&mut self, style: Style) -> Arc<Style> {
        if let Some(found) = self.styles.iter().find(|known| ***known == style) {
            return found.clone();
        }
        let style = Arc::new(style);
        self.styles.push(style.clone());
        style
    }

    /// The element that holds the whole file.
    pub fn body(&mut self) -> Arc<Style> {
        self.intern(Style {
            font_family: self.sans.clone(),
            font_size: 16.,
            color: TEXT,
            line_height: LineHeight::Factor(1.6),
            ..Style::default()
        })
    }

    pub fn paragraph(&mut self, parent: &Style) -> Arc<Style> {
        self.intern(Style {
            margin: [ZERO, ZERO, px(16.), ZERO],
            ..inherit(parent)
        })
    }

    pub fn heading(&mut self, parent: &Style, level: u8) -> Arc<Style> {
        let (size, weight, above) = match level {
            1 => (32., 700, 40.),
            2 => (24., 650, 36.),
            3 => (20., 600, 30.),
            4 => (17., 600, 26.),
            5 => (15., 600, 24.),
            _ => (14., 600, 24.),
        };
        self.intern(Style {
            font_size: size,
            font_weight: weight,
            color: if level >= 6 { MUTED } else { parent.color },
            line_height: LineHeight::Factor(1.25),
            margin: [px(above), ZERO, px(12.), ZERO],
            break_after: Break::Avoid,
            break_inside: BreakInside::Avoid,
            ..inherit(parent)
        })
    }

    pub fn quote(&mut self, parent: &Style, kind: Option<BlockQuoteKind>) -> Arc<Style> {
        let (bar, color) = match kind {
            None => (LINE, MUTED),
            Some(kind) => (alert_color(kind), parent.color),
        };
        self.intern(Style {
            color,
            margin: [ZERO, ZERO, px(16.), ZERO],
            padding: [ZERO, ZERO, ZERO, px(16.)],
            border: [
                Border::default(),
                Border::default(),
                Border::default(),
                line(3., bar),
            ],
            ..inherit(parent)
        })
    }

    /// The title line an alert (`> [!NOTE]`) starts with.
    pub fn alert_title(&mut self, parent: &Style, kind: BlockQuoteKind) -> Arc<Style> {
        self.intern(Style {
            font_weight: 600,
            color: alert_color(kind),
            margin: [ZERO, ZERO, px(8.), ZERO],
            break_after: Break::Avoid,
            ..inherit(parent)
        })
    }

    pub fn code_block(&mut self, parent: &Style) -> Arc<Style> {
        self.intern(Style {
            font_family: self.mono.clone(),
            font_size: parent.font_size * 0.875,
            line_height: LineHeight::Factor(1.45),
            white_space: WhiteSpace::PreWrap,
            text_align: TextAlign::Start,
            margin: [ZERO, ZERO, px(16.), ZERO],
            padding: [px(12.), px(16.), px(12.), px(16.)],
            background: Some(CODE_BACKGROUND),
            ..inherit(parent)
        })
    }

    pub fn code(&mut self, parent: &Style) -> Arc<Style> {
        self.intern(Style {
            font_family: self.mono.clone(),
            font_size: parent.font_size * 0.875,
            padding: [ZERO, px(4.), ZERO, px(4.)],
            background: Some(CODE_BACKGROUND),
            ..inherit(parent)
        })
    }

    pub fn kbd(&mut self, parent: &Style) -> Arc<Style> {
        self.intern(Style {
            font_family: self.mono.clone(),
            font_size: parent.font_size * 0.85,
            padding: [ZERO, px(4.), ZERO, px(4.)],
            border: [line(1., LINE); 4],
            background: Some(CODE_BACKGROUND),
            ..inherit(parent)
        })
    }

    /// A list's block: its items hang their markers in its start padding.
    pub fn list(&mut self, parent: &Style, nested: bool) -> Arc<Style> {
        let below = if nested { 0. } else { 16. };
        self.intern(Style {
            margin: [ZERO, ZERO, px(below), ZERO],
            padding: [ZERO, ZERO, ZERO, px(26.)],
            ..inherit(parent)
        })
    }

    pub fn item(&mut self, parent: &Style) -> Arc<Style> {
        self.intern(Style {
            margin: [ZERO, ZERO, px(4.), ZERO],
            ..inherit(parent)
        })
    }

    pub fn table(&mut self, parent: &Style) -> Arc<Style> {
        self.intern(Style {
            margin: [ZERO, ZERO, px(16.), ZERO],
            ..inherit(parent)
        })
    }

    pub fn row(&mut self, parent: &Style) -> Arc<Style> {
        self.intern(inherit(parent))
    }

    pub fn cell(&mut self, parent: &Style, header: bool, align: TextAlign) -> Arc<Style> {
        let rule = if header {
            line(1., MUTED)
        } else {
            line(1., LINE)
        };
        self.intern(Style {
            font_weight: if header { 600 } else { parent.font_weight },
            text_align: align,
            line_height: LineHeight::Factor(1.4),
            padding: [px(6.), px(12.), px(6.), px(12.)],
            border: [
                Border::default(),
                Border::default(),
                rule,
                Border::default(),
            ],
            ..inherit(parent)
        })
    }

    /// A thematic break or `<hr>`: an empty block drawn as its top border.
    pub fn rule(&mut self, parent: &Style) -> Arc<Style> {
        self.intern(Style {
            margin: [px(24.), ZERO, px(24.), ZERO],
            border: [
                line(1., LINE),
                Border::default(),
                Border::default(),
                Border::default(),
            ],
            ..inherit(parent)
        })
    }

    pub fn display_math(&mut self, parent: &Style) -> Arc<Style> {
        self.intern(Style {
            text_align: TextAlign::Center,
            margin: [px(8.), ZERO, px(16.), ZERO],
            ..inherit(parent)
        })
    }

    /// Any element that only inherits, such as an inline formula or image.
    pub fn plain(&mut self, parent: &Style) -> Arc<Style> {
        self.intern(inherit(parent))
    }

    pub fn sized(&mut self, parent: &Style, width: Length, height: Length) -> Arc<Style> {
        self.intern(Style {
            width,
            height,
            ..inherit(parent)
        })
    }

    pub fn strong(&mut self, parent: &Style) -> Arc<Style> {
        self.intern(Style {
            font_weight: parent.font_weight.max(700),
            ..inherit(parent)
        })
    }

    pub fn emphasis(&mut self, parent: &Style) -> Arc<Style> {
        self.intern(Style {
            font_style: FontStyle::Italic,
            ..inherit(parent)
        })
    }

    pub fn strikethrough(&mut self, parent: &Style) -> Arc<Style> {
        self.intern(Style {
            line_through: true,
            ..inherit(parent)
        })
    }

    pub fn underline(&mut self, parent: &Style) -> Arc<Style> {
        self.intern(Style {
            underline: true,
            ..inherit(parent)
        })
    }

    pub fn mark(&mut self, parent: &Style) -> Arc<Style> {
        self.intern(Style {
            background: Some(MARK),
            ..inherit(parent)
        })
    }

    pub fn small(&mut self, parent: &Style) -> Arc<Style> {
        self.intern(Style {
            font_size: parent.font_size * 0.875,
            ..inherit(parent)
        })
    }

    pub fn shifted(&mut self, parent: &Style, align: VerticalAlign) -> Arc<Style> {
        self.intern(Style {
            font_size: parent.font_size * 0.75,
            vertical_align: align,
            ..inherit(parent)
        })
    }

    pub fn link(&mut self, parent: &Style) -> Arc<Style> {
        self.intern(Style {
            color: LINK,
            ..inherit(parent)
        })
    }

    /// A footnote reference: a raised, smaller link.
    pub fn footnote_reference(&mut self, parent: &Style) -> Arc<Style> {
        self.intern(Style {
            color: LINK,
            font_size: parent.font_size * 0.75,
            vertical_align: VerticalAlign::Super,
            ..inherit(parent)
        })
    }

    /// The block at the end that holds the footnotes, under a rule.
    pub fn footnotes(&mut self, parent: &Style) -> Arc<Style> {
        self.intern(Style {
            font_size: parent.font_size * 0.875,
            color: MUTED,
            margin: [px(32.), ZERO, ZERO, ZERO],
            padding: [px(16.), ZERO, ZERO, ZERO],
            border: [
                line(1., LINE),
                Border::default(),
                Border::default(),
                Border::default(),
            ],
            ..inherit(parent)
        })
    }

    pub fn details(&mut self, parent: &Style) -> Arc<Style> {
        self.intern(Style {
            margin: [ZERO, ZERO, px(16.), ZERO],
            ..inherit(parent)
        })
    }

    pub fn summary(&mut self, parent: &Style) -> Arc<Style> {
        self.intern(Style {
            font_weight: parent.font_weight.max(600),
            margin: [ZERO, ZERO, px(8.), ZERO],
            ..inherit(parent)
        })
    }

    pub fn aligned(&mut self, style: &Style, align: TextAlign) -> Arc<Style> {
        self.intern(Style {
            text_align: align,
            ..style.clone()
        })
    }
}

/// A child's style before its own rules: the inherited properties copied
/// down, the box properties back to their initial values.
fn inherit(parent: &Style) -> Style {
    let initial = Style::default();
    Style {
        vertical_align: initial.vertical_align,
        margin: initial.margin,
        padding: initial.padding,
        border: initial.border,
        background: initial.background,
        width: initial.width,
        max_width: initial.max_width,
        height: initial.height,
        break_before: initial.break_before,
        break_after: initial.break_after,
        break_inside: initial.break_inside,
        ..parent.clone()
    }
}

fn alert_color(kind: BlockQuoteKind) -> Rgba {
    match kind {
        BlockQuoteKind::Note => [9, 105, 218, 255],
        BlockQuoteKind::Tip => [26, 127, 55, 255],
        BlockQuoteKind::Important => [130, 80, 223, 255],
        BlockQuoteKind::Warning => [154, 103, 0, 255],
        BlockQuoteKind::Caution => [207, 34, 46, 255],
    }
}

pub fn alert_title(kind: BlockQuoteKind) -> &'static str {
    match kind {
        BlockQuoteKind::Note => "Note",
        BlockQuoteKind::Tip => "Tip",
        BlockQuoteKind::Important => "Important",
        BlockQuoteKind::Warning => "Warning",
        BlockQuoteKind::Caution => "Caution",
    }
}
