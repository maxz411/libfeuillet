//! Stylesheets, values and computed styles. simplecss parses selectors and
//! declarations; the at-rules it skips, the values and the cascade are here.

use std::sync::Arc;

use feuillet_flow::tree::{
    Break, BreakInside, CellAlign, Direction, Family, FontStyle, Generic, Length, LineHeight, Rgba,
    Style, TextAlign, TextTransform, VerticalAlign, WhiteSpace,
};
use simplecss::Declaration;

/// A top-level piece of a stylesheet.
pub enum Item<'a> {
    /// Ordinary rules, for simplecss.
    Rules(&'a str),
    /// The declarations of an `@font-face`.
    FontFace(&'a str),
    /// The URL of an `@import`, as written.
    Import(String),
}

/// Splits a stylesheet into ordinary rules, `@font-face` blocks and
/// `@import`s, entering `@media` blocks whose query applies.
pub fn split<'a>(text: &'a str, out: &mut Vec<Item<'a>>) {
    split_nested(text, out, 0);
}

/// How deep `@media` blocks are entered; deeper ones are skipped.
const MEDIA_DEPTH: usize = 32;

fn split_nested<'a>(text: &'a str, out: &mut Vec<Item<'a>>, depth: usize) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_ascii_whitespace() || c == b';' || c == b'}' {
            i += 1;
        } else if bytes[i..].starts_with(b"/*") {
            i = comment_end(bytes, i);
        } else if bytes[i..].starts_with(b"<!--") {
            i += 4;
        } else if bytes[i..].starts_with(b"-->") {
            i += 3;
        } else if bytes[i..].starts_with(b"<![CDATA[") {
            i += 9;
        } else if bytes[i..].starts_with(b"]]>") {
            i += 3;
        } else if c == b'@' {
            let name_end = i
                + 1
                + bytes[i + 1..]
                    .iter()
                    .take_while(|b| b.is_ascii_alphanumeric() || **b == b'-' || **b == b'_')
                    .count();
            let name = text[i + 1..name_end].to_ascii_lowercase();
            let stop = statement_end(bytes, name_end);
            let prelude = text[name_end..stop].trim();
            if stop < bytes.len() && bytes[stop] == b'{' {
                let end = block_end(bytes, stop);
                let body = block_body(text, stop, end);
                match name.as_str() {
                    "font-face" => out.push(Item::FontFace(body)),
                    "media" if depth < MEDIA_DEPTH && media_applies(prelude) => {
                        split_nested(body, out, depth + 1);
                    }
                    _ => {}
                }
                i = end;
            } else {
                if name == "import"
                    && let Some(url) = import_url(prelude)
                {
                    out.push(Item::Import(url));
                }
                i = stop + 1;
            }
        } else {
            let open = statement_end(bytes, i);
            let end = if open < bytes.len() && bytes[open] == b'{' {
                block_end(bytes, open)
            } else {
                open + 1
            };
            out.push(Item::Rules(&text[i..end.min(bytes.len())]));
            i = end;
        }
    }
}

fn comment_end(bytes: &[u8], i: usize) -> usize {
    bytes[i + 2..]
        .windows(2)
        .position(|w| w == b"*/")
        .map_or(bytes.len(), |p| i + 2 + p + 2)
}

fn string_end(bytes: &[u8], i: usize) -> usize {
    let quote = bytes[i];
    let mut j = i + 1;
    while j < bytes.len() {
        match bytes[j] {
            b'\\' => j += 2,
            b if b == quote => return j + 1,
            b'\n' => return j,
            _ => j += 1,
        }
    }
    bytes.len()
}

/// The index of the first `;` or `{` at or after `i` outside strings,
/// comments and parentheses, or the end.
fn statement_end(bytes: &[u8], mut i: usize) -> usize {
    let mut depth = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                i = string_end(bytes, i);
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = comment_end(bytes, i);
                continue;
            }
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b';' | b'{' if depth == 0 => return i,
            b'}' if depth == 0 => return i,
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

/// The index just past the `}` matching the `{` at `open`.
fn block_end(bytes: &[u8], open: usize) -> usize {
    let mut depth = 0usize;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                i = string_end(bytes, i);
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = comment_end(bytes, i);
                continue;
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

/// What lies between the `{` at `open` and the block's end, as
/// [`block_end`] found it: without the closing `}`, or to the end of the
/// text if the block is never closed.
fn block_body(text: &str, open: usize, end: usize) -> &str {
    let close = if text.as_bytes()[..end].ends_with(b"}") && end > open + 1 {
        end - 1
    } else {
        end
    };
    &text[open + 1..close]
}

/// Whether a media query list applies: empty, or one of its queries is
/// `all` or `screen`.
pub fn media_applies(query: &str) -> bool {
    let query = query.trim();
    query.is_empty()
        || query.split(',').any(|q| {
            let q = q.trim().to_ascii_lowercase();
            let q = q.strip_prefix("only ").unwrap_or(&q).trim();
            q == "all" || q == "screen"
        })
}

fn import_url(prelude: &str) -> Option<String> {
    let prelude = prelude.trim();
    let (url, rest) = if let Some(rest) = prelude.strip_prefix("url(") {
        let end = rest.find(')')?;
        (unquote(rest[..end].trim()), &rest[end + 1..])
    } else if prelude.starts_with(['"', '\'']) {
        let end = string_end(prelude.as_bytes(), 0);
        (unquote(&prelude[..end]), &prelude[end..])
    } else {
        return None;
    };
    media_applies(rest).then(|| url.to_string())
}

/// A string without its quotes.
pub fn unquote(s: &str) -> &str {
    let s = s.trim();
    for q in ['"', '\''] {
        if let Some(inner) = s.strip_prefix(q) {
            return inner.strip_suffix(q).unwrap_or(inner);
        }
    }
    s
}

/// The URLs in a value, as written (`url(a.woff2) format("woff2")`).
pub fn urls(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = value;
    while let Some(at) = rest.to_ascii_lowercase().find("url(") {
        let after = &rest[at + 4..];
        let Some(end) = after.find(')') else { break };
        out.push(unquote(&after[..end]).to_string());
        rest = &after[end + 1..];
    }
    out
}

/// Declarations of a block or a `style` attribute. (simplecss's stop at
/// the first `/` in a value and drop the rest of the block.)
pub fn declarations(text: &str) -> Vec<Declaration<'_>> {
    split_top(text, b';')
        .into_iter()
        .filter_map(|part| {
            let mut part = part.trim();
            while let Some(rest) = part.strip_prefix("/*") {
                part = rest.find("*/").map_or("", |end| rest[end + 2..].trim());
            }
            let (name, value) = part.split_once(':')?;
            let (name, mut value) = (name.trim(), value.trim());
            let mut important = false;
            if let Some(bang) = value.rfind('!')
                && value[bang + 1..].trim().eq_ignore_ascii_case("important")
            {
                important = true;
                value = value[..bang].trim();
            }
            (!name.is_empty() && !value.is_empty()).then_some(Declaration {
                name,
                value,
                important,
            })
        })
        .collect()
}

/// The selectors and declarations of an ordinary rule.
pub fn rule_parts(rule: &str) -> Option<(Vec<&str>, &str)> {
    let bytes = rule.as_bytes();
    let open = statement_end(bytes, 0);
    if open >= bytes.len() || bytes[open] != b'{' {
        return None;
    }
    let end = block_end(bytes, open);
    let body = block_body(rule, open, end);
    let selectors = split_top(&rule[..open], b',')
        .into_iter()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    Some((selectors, body))
}

/// `text` split at `separator` outside strings, comments, parentheses and
/// brackets.
fn split_top(text: &str, separator: u8) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                i = string_end(bytes, i);
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = comment_end(bytes, i);
                continue;
            }
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth = depth.saturating_sub(1),
            b if b == separator && depth == 0 => {
                out.push(&text[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    out.push(&text[start..]);
    out
}

/// A value split at top-level white space and commas; a comma is its own
/// token.
pub fn tokens(value: &str) -> Vec<&str> {
    let bytes = value.as_bytes();
    let mut out = Vec::new();
    let mut start = None;
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'"' | b'\'' if depth == 0 => {
                start.get_or_insert(i);
                i = string_end(bytes, i);
                continue;
            }
            b'(' => {
                start.get_or_insert(i);
                depth += 1;
            }
            b')' => depth = depth.saturating_sub(1),
            b',' | b'/' if depth == 0 => {
                if let Some(s) = start.take() {
                    out.push(&value[s..i]);
                }
                out.push(&value[i..i + 1]);
            }
            _ if b.is_ascii_whitespace() && depth == 0 => {
                if let Some(s) = start.take() {
                    out.push(&value[s..i]);
                }
            }
            _ => {
                start.get_or_insert(i);
            }
        }
        i += 1;
    }
    if let Some(s) = start {
        out.push(&value[s..]);
    }
    out
}

/// A number with its unit, lowercase.
fn dimension(value: &str) -> Option<(f32, String)> {
    let value = value.trim();
    let split = value
        .char_indices()
        .find(|&(i, c)| {
            !(c.is_ascii_digit()
                || c == '.'
                || ((c == '-' || c == '+') && i == 0)
                || ((c == 'e' || c == 'E')
                    && value[i + 1..].starts_with(|n: char| n.is_ascii_digit())))
        })
        .map_or(value.len(), |(i, _)| i);
    let number: f32 = value[..split].parse().ok()?;
    number
        .is_finite()
        .then(|| (number, value[split..].to_ascii_lowercase()))
}

/// A length in CSS pixels, or a percentage, or `auto`. `em` is against
/// `font_size`, `rem` against the 16px root.
pub fn length(value: &str, font_size: f32) -> Option<Length> {
    if value.eq_ignore_ascii_case("auto") {
        return Some(Length::Auto);
    }
    let (number, unit) = dimension(value)?;
    let px = match unit.as_str() {
        "" if number == 0. => 0.,
        "px" => number,
        "%" => return Some(Length::Percent(number)),
        _ => number * unit_px(&unit, font_size)?,
    };
    Some(Length::Px(px))
}

fn unit_px(unit: &str, font_size: f32) -> Option<f32> {
    Some(match unit {
        "px" => 1.,
        "pt" => 4. / 3.,
        "pc" => 16.,
        "in" => 96.,
        "cm" => 96. / 2.54,
        "mm" => 96. / 25.4,
        "q" => 96. / 101.6,
        "em" => font_size,
        "rem" => 16.,
        "ex" | "ch" => font_size / 2.,
        _ => return None,
    })
}

/// A length that can't be a percentage or `auto`.
fn px(value: &str, font_size: f32) -> Option<f32> {
    match length(value, font_size)? {
        Length::Px(px) => Some(px),
        _ => None,
    }
}

pub fn color(value: &str, current: Rgba) -> Option<Rgba> {
    let value = value.trim();
    let lower = value.to_ascii_lowercase();
    if let Some(hex) = lower.strip_prefix('#') {
        let digit = |i: usize, n: usize| u8::from_str_radix(hex.get(i..i + n)?, 16).ok();
        return match hex.len() {
            3 | 4 => {
                let mut rgba = [255; 4];
                for (k, v) in rgba.iter_mut().enumerate().take(hex.len()) {
                    *v = digit(k, 1)? * 17;
                }
                Some(rgba)
            }
            6 | 8 => {
                let mut rgba = [255; 4];
                for (k, v) in rgba.iter_mut().enumerate().take(hex.len() / 2) {
                    *v = digit(2 * k, 2)?;
                }
                Some(rgba)
            }
            _ => None,
        };
    }
    if let Some(args) = lower
        .strip_prefix("rgba(")
        .or_else(|| lower.strip_prefix("rgb("))
    {
        let args: Vec<&str> = args
            .trim_end_matches(')')
            .split([',', '/', ' '])
            .filter(|a| !a.trim().is_empty())
            .collect();
        if args.len() < 3 {
            return None;
        }
        let channel = |a: &str| -> Option<u8> {
            let (n, unit) = dimension(a)?;
            let n = if unit == "%" { n * 2.55 } else { n };
            Some(n.round().clamp(0., 255.) as u8)
        };
        let alpha = match args.get(3) {
            Some(a) => {
                let (n, unit) = dimension(a)?;
                let n = if unit == "%" { n / 100. } else { n };
                (n.clamp(0., 1.) * 255.).round() as u8
            }
            None => 255,
        };
        return Some([
            channel(args[0])?,
            channel(args[1])?,
            channel(args[2])?,
            alpha,
        ]);
    }
    if let Some(args) = lower
        .strip_prefix("hsla(")
        .or_else(|| lower.strip_prefix("hsl("))
    {
        let args: Vec<&str> = args
            .trim_end_matches(')')
            .split([',', '/', ' '])
            .filter(|a| !a.trim().is_empty())
            .collect();
        if args.len() < 3 {
            return None;
        }
        let h = dimension(args[0])?.0.rem_euclid(360.) / 360.;
        let s = (dimension(args[1])?.0 / 100.).clamp(0., 1.);
        let l = (dimension(args[2])?.0 / 100.).clamp(0., 1.);
        let alpha = match args.get(3) {
            Some(a) => {
                let (n, unit) = dimension(a)?;
                let n = if unit == "%" { n / 100. } else { n };
                (n.clamp(0., 1.) * 255.).round() as u8
            }
            None => 255,
        };
        let q = if l < 0.5 { l * (1. + s) } else { l + s - l * s };
        let p = 2. * l - q;
        let hue = |t: f32| {
            let t = t.rem_euclid(1.);
            let v = if t < 1. / 6. {
                p + (q - p) * 6. * t
            } else if t < 0.5 {
                q
            } else if t < 2. / 3. {
                p + (q - p) * (2. / 3. - t) * 6.
            } else {
                p
            };
            (v * 255.).round() as u8
        };
        return Some([hue(h + 1. / 3.), hue(h), hue(h - 1. / 3.), alpha]);
    }
    if lower == "currentcolor" {
        return Some(current);
    }
    if lower == "transparent" {
        return Some([0, 0, 0, 0]);
    }
    NAMED
        .iter()
        .find(|(name, _)| *name == lower)
        .map(|&(_, rgb)| [(rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8, 255])
}

const NAMED: &[(&str, u32)] = &[
    ("black", 0x000000),
    ("silver", 0xc0c0c0),
    ("gray", 0x808080),
    ("grey", 0x808080),
    ("white", 0xffffff),
    ("maroon", 0x800000),
    ("red", 0xff0000),
    ("purple", 0x800080),
    ("fuchsia", 0xff00ff),
    ("magenta", 0xff00ff),
    ("green", 0x008000),
    ("lime", 0x00ff00),
    ("olive", 0x808000),
    ("yellow", 0xffff00),
    ("navy", 0x000080),
    ("blue", 0x0000ff),
    ("teal", 0x008080),
    ("aqua", 0x00ffff),
    ("cyan", 0x00ffff),
    ("orange", 0xffa500),
    ("brown", 0xa52a2a),
    ("pink", 0xffc0cb),
    ("gold", 0xffd700),
    ("indigo", 0x4b0082),
    ("violet", 0xee82ee),
    ("darkred", 0x8b0000),
    ("darkblue", 0x00008b),
    ("darkgreen", 0x006400),
    ("darkgray", 0xa9a9a9),
    ("darkgrey", 0xa9a9a9),
    ("dimgray", 0x696969),
    ("dimgrey", 0x696969),
    ("lightgray", 0xd3d3d3),
    ("lightgrey", 0xd3d3d3),
    ("gainsboro", 0xdcdcdc),
    ("whitesmoke", 0xf5f5f5),
    ("lightblue", 0xadd8e6),
    ("lightyellow", 0xffffe0),
    ("ivory", 0xfffff0),
    ("beige", 0xf5f5dc),
    ("wheat", 0xf5deb3),
    ("tan", 0xd2b48c),
    ("khaki", 0xf0e68c),
    ("crimson", 0xdc143c),
    ("firebrick", 0xb22222),
    ("steelblue", 0x4682b4),
    ("royalblue", 0x4169e1),
    ("slategray", 0x708090),
    ("slategrey", 0x708090),
    ("darkslategray", 0x2f4f4f),
    ("darkslategrey", 0x2f4f4f),
    ("midnightblue", 0x191970),
    ("saddlebrown", 0x8b4513),
    ("sienna", 0xa0522d),
    ("chocolate", 0xd2691e),
    ("coral", 0xff7f50),
    ("tomato", 0xff6347),
    ("salmon", 0xfa8072),
    ("orchid", 0xda70d6),
    ("plum", 0xdda0dd),
    ("lavender", 0xe6e6fa),
    ("linen", 0xfaf0e6),
    ("seagreen", 0x2e8b57),
    ("forestgreen", 0x228b22),
    ("darkorange", 0xff8c00),
    ("goldenrod", 0xdaa520),
    ("darkgoldenrod", 0xb8860b),
    ("skyblue", 0x87ceeb),
    ("turquoise", 0x40e0d0),
    ("aliceblue", 0xf0f8ff),
    ("honeydew", 0xf0fff0),
    ("mintcream", 0xf5fffa),
    ("snow", 0xfffafa),
    ("seashell", 0xfff5ee),
    ("oldlace", 0xfdf5e6),
    ("cornsilk", 0xfff8dc),
    ("lemonchiffon", 0xfffacd),
    ("lightgreen", 0x90ee90),
    ("lightpink", 0xffb6c1),
    ("darkviolet", 0x9400d3),
    ("darkcyan", 0x008b8b),
    ("darkmagenta", 0x8b008b),
    ("darkolivegreen", 0x556b2f),
    ("cadetblue", 0x5f9ea0),
    ("cornflowerblue", 0x6495ed),
    ("dodgerblue", 0x1e90ff),
    ("deepskyblue", 0x00bfff),
    ("mediumblue", 0x0000cd),
    ("rebeccapurple", 0x663399),
];

/// How an element takes part in layout, before it is lowered to
/// [`feuillet_flow::tree::Display`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Display {
    None,
    Contents,
    Block,
    Inline,
    ListItem,
    Table,
    RowGroup,
    HeaderGroup,
    FooterGroup,
    Row,
    Cell,
    Caption,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListStyle {
    None,
    Disc,
    Circle,
    Square,
    Decimal,
    DecimalLeadingZero,
    LowerRoman,
    UpperRoman,
    LowerAlpha,
    UpperAlpha,
    LowerGreek,
}

/// A computed style: the tree's [`Style`] and what the tree builder still
/// needs.
#[derive(Clone, Debug)]
pub struct Computed {
    pub style: Style,
    pub display: Display,
    pub list_style: ListStyle,
    pub border_collapse: bool,
    pub caption_bottom: bool,
    /// Floated or positioned: laid out as a block.
    blockify: bool,
    underline: bool,
    line_through: bool,
    border_visible: [bool; 4],
    border_color: [Option<Rgba>; 4],
}

impl Computed {
    /// The style of the root's parent: CSS's initial values.
    pub fn initial(language: Option<Arc<str>>) -> Self {
        Self {
            style: Style {
                language,
                // `vertical-align`'s initial value: only rows and row groups
                // make it `middle`, for the `td` and `th` in them.
                cell_align: CellAlign::Baseline,
                ..Style::default()
            },
            display: Display::Inline,
            list_style: ListStyle::Disc,
            border_collapse: false,
            caption_bottom: false,
            blockify: false,
            underline: false,
            line_through: false,
            border_visible: [false; 4],
            border_color: [None; 4],
        }
    }

    /// An element's style with these declarations in cascade order.
    pub fn compute<'a>(
        parent: &Self,
        declarations: impl Iterator<Item = &'a Declaration<'a>> + Clone,
    ) -> Self {
        let p = &parent.style;
        let mut c = Self {
            style: Style {
                font_family: p.font_family.clone(),
                font_size: p.font_size,
                font_weight: p.font_weight,
                font_style: p.font_style,
                color: p.color,
                line_height: p.line_height,
                text_align: p.text_align,
                text_indent: p.text_indent,
                underline: p.underline,
                line_through: p.line_through,
                text_transform: p.text_transform,
                letter_spacing: p.letter_spacing,
                word_spacing: p.word_spacing,
                white_space: p.white_space,
                // Cells inherit it from their row and row group, as the
                // user agent's `td, th { vertical-align: inherit }` does
                // (and, less exactly, everything else in them).
                cell_align: p.cell_align,
                direction: p.direction,
                language: p.language.clone(),
                orphans: p.orphans,
                widows: p.widows,
                ..Style::default()
            },
            display: Display::Inline,
            list_style: parent.list_style,
            border_collapse: parent.border_collapse,
            caption_bottom: parent.caption_bottom,
            blockify: false,
            underline: false,
            line_through: false,
            border_visible: [false; 4],
            border_color: [None; 4],
        };
        for d in declarations.clone() {
            c.apply(d.name, d.value, parent, true);
        }
        for d in declarations {
            c.apply(d.name, d.value, parent, false);
        }
        c.finish(parent);
        c
    }

    fn finish(&mut self, parent: &Self) {
        for side in 0..4 {
            if !self.border_visible[side] {
                self.style.border[side].width = 0.;
            }
            self.style.border[side].color = self.border_color[side].unwrap_or(self.style.color);
        }
        self.style.underline = parent.style.underline || self.underline;
        self.style.line_through = parent.style.line_through || self.line_through;
        if self.blockify {
            self.display = match self.display {
                Display::Inline => Display::Block,
                other => other,
            };
        }
    }

    /// Applies one declaration: in the first pass only what sets the font
    /// size, which other lengths depend on; in the second everything else.
    fn apply(&mut self, name: &str, value: &str, parent: &Self, size_pass: bool) {
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        let font_size = name == "font-size" || name == "font";
        if font_size != size_pass && name != "font" {
            return;
        }
        let keyword = value.to_ascii_lowercase();
        if matches!(keyword.as_str(), "inherit" | "initial" | "unset" | "revert") {
            let inherited = INHERITED.contains(&name.as_str());
            let from = if keyword == "inherit" || (keyword != "initial" && inherited) {
                parent.clone()
            } else {
                Self::initial(None)
            };
            if size_pass == font_size {
                self.copy(&name, &from);
            }
            return;
        }
        if size_pass {
            if name == "font-size" {
                if let Some(size) = font_size_value(value, parent.style.font_size) {
                    self.style.font_size = size;
                }
            } else if let Some(font) = font_shorthand(value)
                && let Some(size) = font_size_value(font.size, parent.style.font_size)
            {
                self.style.font_size = size;
            }
            return;
        }
        let em = self.style.font_size;
        let s = &mut self.style;
        match name.as_str() {
            "font" => {
                if let Some(font) = font_shorthand(value) {
                    s.font_style = font.style.unwrap_or(FontStyle::Normal);
                    s.font_weight = font
                        .weight
                        .and_then(|w| font_weight(w, parent.style.font_weight))
                        .unwrap_or(400);
                    s.line_height = font
                        .line_height
                        .and_then(|l| line_height(l, em))
                        .unwrap_or(LineHeight::Normal);
                    if let Some(families) = font_family(font.family) {
                        s.font_family = families;
                    }
                }
            }
            "font-family" => {
                if let Some(families) = font_family(value) {
                    s.font_family = families;
                }
            }
            "font-weight" => {
                if let Some(w) = font_weight(value, parent.style.font_weight) {
                    s.font_weight = w;
                }
            }
            "font-style" => {
                if let Some(style) = font_style(value) {
                    s.font_style = style;
                }
            }
            "color" => {
                if let Some(c) = color(value, parent.style.color) {
                    s.color = c;
                }
            }
            "line-height" => {
                if let Some(l) = line_height(value, em) {
                    s.line_height = l;
                }
            }
            "text-align" => {
                s.text_align = match keyword
                    .trim_start_matches("-webkit-")
                    .trim_start_matches("-moz-")
                {
                    "left" => TextAlign::Left,
                    "right" => TextAlign::Right,
                    "center" => TextAlign::Center,
                    "justify" => TextAlign::Justify,
                    "start" => TextAlign::Start,
                    "end" => TextAlign::End,
                    _ => return,
                }
            }
            "text-indent" => {
                if let Some(l @ (Length::Px(_) | Length::Percent(_))) = length(value, em) {
                    s.text_indent = l;
                }
            }
            "text-decoration" | "text-decoration-line" => {
                let words: Vec<&str> = keyword.split_whitespace().collect();
                if words.contains(&"none") {
                    self.underline = false;
                    self.line_through = false;
                } else if words
                    .iter()
                    .any(|w| matches!(*w, "underline" | "line-through" | "overline" | "blink"))
                    || name == "text-decoration-line"
                {
                    self.underline = words.contains(&"underline");
                    self.line_through = words.contains(&"line-through");
                }
            }
            "text-transform" => {
                s.text_transform = match keyword.as_str() {
                    "none" => TextTransform::None,
                    "uppercase" => TextTransform::Uppercase,
                    "lowercase" => TextTransform::Lowercase,
                    "capitalize" => TextTransform::Capitalize,
                    _ => return,
                }
            }
            "letter-spacing" | "word-spacing" => {
                let v = if keyword == "normal" {
                    Some(0.)
                } else {
                    px(value, em)
                };
                if let Some(v) = v {
                    if name == "letter-spacing" {
                        s.letter_spacing = v;
                    } else {
                        s.word_spacing = v;
                    }
                }
            }
            "white-space" => {
                s.white_space = match keyword.as_str() {
                    "normal" => WhiteSpace::Normal,
                    "nowrap" => WhiteSpace::NoWrap,
                    "pre" => WhiteSpace::Pre,
                    "pre-wrap" | "break-spaces" => WhiteSpace::PreWrap,
                    "pre-line" => WhiteSpace::PreLine,
                    _ => return,
                }
            }
            "vertical-align" => {
                // A cell takes it as where its content sits in the row.
                s.cell_align = match keyword.as_str() {
                    "top" | "text-top" => CellAlign::Top,
                    "middle" => CellAlign::Middle,
                    "bottom" | "text-bottom" => CellAlign::Bottom,
                    _ => CellAlign::Baseline,
                };
                s.vertical_align = match keyword.as_str() {
                    "sub" => VerticalAlign::Sub,
                    "super" => VerticalAlign::Super,
                    "middle" => VerticalAlign::Middle,
                    _ => match length(value, em) {
                        Some(Length::Px(v)) if v > 0. => VerticalAlign::Super,
                        Some(Length::Px(v)) if v < 0. => VerticalAlign::Sub,
                        Some(Length::Percent(v)) if v > 0. => VerticalAlign::Super,
                        Some(Length::Percent(v)) if v < 0. => VerticalAlign::Sub,
                        _ => VerticalAlign::Baseline,
                    },
                }
            }
            "direction" => {
                s.direction = match keyword.as_str() {
                    "ltr" => Direction::Ltr,
                    "rtl" => Direction::Rtl,
                    _ => return,
                }
            }
            "display" => {
                if let Some(d) = display(&keyword) {
                    self.display = d;
                }
            }
            "float" => {
                self.blockify = matches!(
                    keyword.as_str(),
                    "left" | "right" | "inline-start" | "inline-end"
                )
            }
            "position" => {
                if matches!(keyword.as_str(), "absolute" | "fixed") {
                    self.blockify = true;
                }
            }
            "margin" | "padding" => {
                let values: Option<Vec<Length>> =
                    tokens(value).iter().map(|t| length(t, em)).collect();
                if let Some(sides) = values.and_then(|v| four(&v)) {
                    let sides = if name == "padding" {
                        sides.map(non_negative)
                    } else {
                        sides
                    };
                    if name == "margin" {
                        s.margin = sides;
                    } else {
                        s.padding = sides;
                    }
                }
            }
            "margin-top" | "margin-right" | "margin-bottom" | "margin-left" => {
                if let Some(l) = length(value, em) {
                    s.margin[side(&name)] = l;
                }
            }
            "padding-top" | "padding-right" | "padding-bottom" | "padding-left" => {
                if let Some(l) = length(value, em) {
                    s.padding[side(&name)] = non_negative(l);
                }
            }
            "border" | "border-top" | "border-right" | "border-bottom" | "border-left" => {
                let sides: &[usize] = match name.as_str() {
                    "border" => &[0, 1, 2, 3],
                    other => &[side(other)],
                };
                // A shorthand resets what it leaves out.
                let (mut width, mut visible, mut col) = (3., false, None);
                for t in tokens(value) {
                    if let Some(w) = border_width(t, em) {
                        width = w;
                    } else if let Some(v) = border_style(t) {
                        visible = v;
                    } else if let Some(c) = color(t, s.color) {
                        col = Some(c);
                    }
                }
                for &i in sides {
                    s.border[i].width = width;
                    self.border_visible[i] = visible;
                    self.border_color[i] = col;
                }
            }
            "border-width" | "border-style" | "border-color" => {
                let toks = tokens(value);
                match name.as_str() {
                    "border-width" => {
                        if let Some(w) = toks
                            .iter()
                            .map(|t| border_width(t, em))
                            .collect::<Option<Vec<_>>>()
                            .and_then(|v| four(&v))
                        {
                            for (i, w) in w.into_iter().enumerate() {
                                s.border[i].width = w;
                            }
                        }
                    }
                    "border-style" => {
                        if let Some(v) = toks
                            .iter()
                            .map(|t| border_style(t))
                            .collect::<Option<Vec<_>>>()
                            .and_then(|v| four(&v))
                        {
                            self.border_visible = v;
                        }
                    }
                    _ => {
                        if let Some(c) = toks
                            .iter()
                            .map(|t| color(t, s.color))
                            .collect::<Option<Vec<_>>>()
                            .and_then(|v| four(&v))
                        {
                            self.border_color = c.map(Some);
                        }
                    }
                }
            }
            _ if name.starts_with("border-")
                && (name.ends_with("-width")
                    || name.ends_with("-style")
                    || name.ends_with("-color")) =>
            {
                let Some(i) = ["top", "right", "bottom", "left"]
                    .iter()
                    .position(|side| name[7..].starts_with(side))
                else {
                    return;
                };
                if name.ends_with("-width") {
                    if let Some(w) = border_width(value, em) {
                        s.border[i].width = w;
                    }
                } else if name.ends_with("-style") {
                    if let Some(v) = border_style(value) {
                        self.border_visible[i] = v;
                    }
                } else if let Some(c) = color(value, s.color) {
                    self.border_color[i] = Some(c);
                }
            }
            "background-color" => {
                if let Some(c) = color(value, s.color) {
                    s.background = (c[3] > 0).then_some(c);
                }
            }
            "background" => {
                s.background = tokens(value)
                    .iter()
                    .find_map(|t| color(t, s.color))
                    .filter(|c| c[3] > 0);
            }
            "width" => {
                if let Some(l) = length(value, em) {
                    s.width = non_negative(l);
                }
            }
            "max-width" => {
                if keyword == "none" {
                    s.max_width = Length::Auto;
                } else if let Some(l) = length(value, em) {
                    s.max_width = non_negative(l);
                }
            }
            "height" => {
                s.height = match length(value, em) {
                    Some(Length::Px(v)) if v >= 0. => Length::Px(v),
                    Some(_) => Length::Auto,
                    None => return,
                }
            }
            "page-break-before" | "break-before" => s.break_before = break_value(&keyword),
            "page-break-after" | "break-after" => s.break_after = break_value(&keyword),
            "page-break-inside" | "break-inside" => {
                s.break_inside = if keyword.starts_with("avoid") {
                    BreakInside::Avoid
                } else {
                    BreakInside::Auto
                }
            }
            "orphans" | "widows" => {
                if let Ok(n) = value.parse::<u8>() {
                    let n = n.max(1);
                    if name == "orphans" {
                        s.orphans = n;
                    } else {
                        s.widows = n;
                    }
                }
            }
            "list-style-type" => {
                if let Some(l) = list_style(&keyword) {
                    self.list_style = l;
                }
            }
            "list-style" => {
                if let Some(l) = keyword.split_whitespace().find_map(list_style) {
                    self.list_style = l;
                }
            }
            "border-collapse" => self.border_collapse = keyword == "collapse",
            "caption-side" => self.caption_bottom = keyword == "bottom",
            _ => {}
        }
    }

    /// Copies one property (or a shorthand's) from another style, for
    /// `inherit` and `initial`.
    fn copy(&mut self, name: &str, from: &Self) {
        let (s, f) = (&mut self.style, &from.style);
        match name {
            "font" => {
                s.font_family = f.font_family.clone();
                s.font_size = f.font_size;
                s.font_weight = f.font_weight;
                s.font_style = f.font_style;
                s.line_height = f.line_height;
            }
            "font-family" => s.font_family = f.font_family.clone(),
            "font-size" => s.font_size = f.font_size,
            "font-weight" => s.font_weight = f.font_weight,
            "font-style" => s.font_style = f.font_style,
            "color" => s.color = f.color,
            "line-height" => s.line_height = f.line_height,
            "text-align" => s.text_align = f.text_align,
            "text-indent" => s.text_indent = f.text_indent,
            "text-transform" => s.text_transform = f.text_transform,
            "letter-spacing" => s.letter_spacing = f.letter_spacing,
            "word-spacing" => s.word_spacing = f.word_spacing,
            "white-space" => s.white_space = f.white_space,
            "vertical-align" => {
                s.vertical_align = f.vertical_align;
                s.cell_align = f.cell_align;
            }
            "direction" => s.direction = f.direction,
            "margin" => s.margin = f.margin,
            "padding" => s.padding = f.padding,
            "margin-top" | "margin-right" | "margin-bottom" | "margin-left" => {
                s.margin[side(name)] = f.margin[side(name)];
            }
            "padding-top" | "padding-right" | "padding-bottom" | "padding-left" => {
                s.padding[side(name)] = f.padding[side(name)];
            }
            "background" | "background-color" => s.background = f.background,
            "width" => s.width = f.width,
            "max-width" => s.max_width = f.max_width,
            "height" => s.height = f.height,
            "display" => self.display = from.display,
            "list-style" | "list-style-type" => self.list_style = from.list_style,
            "border-collapse" => self.border_collapse = from.border_collapse,
            _ if name.starts_with("border") => {
                s.border = f.border;
                self.border_visible = from.border_visible;
                self.border_color = from.border_color;
            }
            _ => {}
        }
    }
}

/// Properties that inherit, for `unset`.
const INHERITED: &[&str] = &[
    "font",
    "font-family",
    "font-size",
    "font-weight",
    "font-style",
    "color",
    "line-height",
    "text-align",
    "text-indent",
    "text-transform",
    "letter-spacing",
    "word-spacing",
    "white-space",
    "direction",
    "list-style",
    "list-style-type",
    "border-collapse",
    "caption-side",
    "orphans",
    "widows",
];

fn side(name: &str) -> usize {
    if name.ends_with("top") {
        0
    } else if name.ends_with("right") {
        1
    } else if name.ends_with("bottom") {
        2
    } else {
        3
    }
}

/// CSS's one-to-four-value box shorthand.
fn four<T: Copy>(v: &[T]) -> Option<[T; 4]> {
    Some(match *v {
        [a] => [a, a, a, a],
        [a, b] => [a, b, a, b],
        [a, b, c] => [a, b, c, b],
        [a, b, c, d] => [a, b, c, d],
        _ => return None,
    })
}

fn non_negative(l: Length) -> Length {
    match l {
        Length::Px(v) if v < 0. => Length::Px(0.),
        Length::Percent(v) if v < 0. => Length::Percent(0.),
        l => l,
    }
}

fn border_width(value: &str, em: f32) -> Option<f32> {
    match value.to_ascii_lowercase().as_str() {
        "thin" => Some(1.),
        "medium" => Some(3.),
        "thick" => Some(5.),
        _ => px(value, em).filter(|w| *w >= 0.),
    }
}

/// Whether a border style draws: every style but `none` and `hidden` is
/// drawn solid.
fn border_style(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "none" | "hidden" => Some(false),
        "solid" | "dotted" | "dashed" | "double" | "groove" | "ridge" | "inset" | "outset" => {
            Some(true)
        }
        _ => None,
    }
}

fn break_value(keyword: &str) -> Break {
    match keyword {
        "always" | "page" | "left" | "right" | "recto" | "verso" => Break::Page,
        "avoid" | "avoid-page" => Break::Avoid,
        _ => Break::Auto,
    }
}

fn display(keyword: &str) -> Option<Display> {
    Some(match keyword {
        "none" => Display::None,
        "contents" => Display::Contents,
        "block" | "flow-root" | "flex" | "grid" | "run-in" | "-webkit-box" | "-webkit-flex"
        | "-ms-flexbox" | "-moz-box" | "block flow" => Display::Block,
        "inline" | "inline-block" | "inline-flex" | "inline-grid" | "ruby" | "ruby-base"
        | "ruby-text" | "-webkit-inline-box" | "inline flow" => Display::Inline,
        "list-item" => Display::ListItem,
        "table" | "inline-table" => Display::Table,
        "table-row-group" => Display::RowGroup,
        "table-header-group" => Display::HeaderGroup,
        "table-footer-group" => Display::FooterGroup,
        "table-row" => Display::Row,
        "table-cell" => Display::Cell,
        "table-caption" => Display::Caption,
        "table-column" | "table-column-group" => Display::None,
        _ => return None,
    })
}

fn list_style(keyword: &str) -> Option<ListStyle> {
    Some(match keyword {
        "none" => ListStyle::None,
        "disc" => ListStyle::Disc,
        "circle" => ListStyle::Circle,
        "square" => ListStyle::Square,
        "decimal" => ListStyle::Decimal,
        "decimal-leading-zero" => ListStyle::DecimalLeadingZero,
        "lower-roman" => ListStyle::LowerRoman,
        "upper-roman" => ListStyle::UpperRoman,
        "lower-alpha" | "lower-latin" => ListStyle::LowerAlpha,
        "upper-alpha" | "upper-latin" => ListStyle::UpperAlpha,
        "lower-greek" => ListStyle::LowerGreek,
        _ => return None,
    })
}

fn font_size_value(value: &str, parent: f32) -> Option<f32> {
    let size = match value.to_ascii_lowercase().as_str() {
        "xx-small" => 9.,
        "x-small" => 10.,
        "small" => 13.,
        "medium" => 16.,
        "large" => 18.,
        "x-large" => 24.,
        "xx-large" => 32.,
        "xxx-large" => 48.,
        "smaller" => parent / 1.2,
        "larger" => parent * 1.2,
        _ => match length(value, parent)? {
            Length::Px(px) => px,
            Length::Percent(p) => parent * p / 100.,
            Length::Auto => return None,
        },
    };
    (size >= 0.).then_some(size)
}

fn font_weight(value: &str, parent: u16) -> Option<u16> {
    Some(match value.to_ascii_lowercase().as_str() {
        "normal" => 400,
        "bold" => 700,
        "bolder" => match parent {
            0..350 => 400,
            350..550 => 700,
            _ => 900,
        },
        "lighter" => match parent {
            0..550 => 100,
            550..750 => 400,
            _ => 700,
        },
        v => v
            .parse::<f32>()
            .ok()
            .filter(|w| (1. ..=1000.).contains(w))? as u16,
    })
}

fn font_style(value: &str) -> Option<FontStyle> {
    let keyword = value.to_ascii_lowercase();
    Some(match keyword.split_whitespace().next()? {
        "normal" => FontStyle::Normal,
        "italic" => FontStyle::Italic,
        "oblique" => FontStyle::Oblique,
        _ => return None,
    })
}

fn line_height(value: &str, em: f32) -> Option<LineHeight> {
    if value.eq_ignore_ascii_case("normal") {
        return Some(LineHeight::Normal);
    }
    let (number, unit) = dimension(value)?;
    if number < 0. {
        return None;
    }
    Some(match unit.as_str() {
        "" => LineHeight::Factor(number),
        "%" => LineHeight::Px(em * number / 100.),
        _ => LineHeight::Px(number * unit_px(&unit, em)?),
    })
}

fn font_family(value: &str) -> Option<Arc<[Family]>> {
    let families: Vec<Family> = value
        .split(',')
        .filter_map(|f| {
            let raw = f.trim();
            let name = unquote(raw).trim();
            if name.is_empty() {
                return None;
            }
            let quoted = raw.starts_with(['"', '\'']);
            let generic = match name.to_ascii_lowercase().as_str() {
                _ if quoted => None,
                "serif" => Some(Generic::Serif),
                "sans-serif" => Some(Generic::SansSerif),
                "monospace" => Some(Generic::Monospace),
                "cursive" => Some(Generic::Cursive),
                "fantasy" => Some(Generic::Fantasy),
                "system-ui" | "-apple-system" => Some(Generic::SystemUi),
                "math" => Some(Generic::Math),
                _ => None,
            };
            Some(match generic {
                Some(g) => Family::Generic(g),
                None => Family::Named(name.into()),
            })
        })
        .collect();
    (!families.is_empty()).then(|| families.into())
}

struct Font<'a> {
    style: Option<FontStyle>,
    weight: Option<&'a str>,
    size: &'a str,
    line_height: Option<&'a str>,
    family: &'a str,
}

/// `font: [style] [variant] [weight] size[/line-height] family`.
fn font_shorthand(value: &str) -> Option<Font<'_>> {
    let toks = tokens(value);
    let mut font = Font {
        style: None,
        weight: None,
        size: "",
        line_height: None,
        family: "",
    };
    let mut i = 0;
    while i < toks.len() {
        let t = toks[i];
        let lower = t.to_ascii_lowercase();
        if let Some(style) = font_style(&lower).filter(|_| lower != "normal") {
            font.style = Some(style);
        } else if matches!(lower.as_str(), "bold" | "bolder" | "lighter")
            || (lower.len() == 3 && lower.ends_with("00") && lower.parse::<u16>().is_ok())
        {
            font.weight = Some(t);
        } else if matches!(lower.as_str(), "normal" | "small-caps") {
        } else {
            break;
        }
        i += 1;
    }
    font.size = toks.get(i)?;
    font_size_value(font.size, 16.)?;
    i += 1;
    if toks.get(i) == Some(&"/") {
        font.line_height = toks.get(i + 1).copied();
        i += 2;
    }
    let first = toks.get(i)?;
    let start = first.as_ptr() as usize - value.as_ptr() as usize;
    font.family = &value[start..];
    Some(font)
}

/// A list marker's text for item number `n`.
pub fn marker_text(style: ListStyle, n: i64) -> Option<String> {
    let alpha = |base: &[char]| {
        if n < 1 {
            return n.to_string();
        }
        let mut n = n;
        let mut s = Vec::new();
        while n > 0 {
            n -= 1;
            s.push(base[(n % base.len() as i64) as usize]);
            n /= base.len() as i64;
        }
        s.iter().rev().collect()
    };
    let text = match style {
        ListStyle::None | ListStyle::Disc | ListStyle::Circle | ListStyle::Square => return None,
        ListStyle::Decimal => n.to_string(),
        ListStyle::DecimalLeadingZero if (0..10).contains(&n) => format!("0{n}"),
        ListStyle::DecimalLeadingZero => n.to_string(),
        ListStyle::LowerRoman => roman(n),
        ListStyle::UpperRoman => roman(n).to_uppercase(),
        ListStyle::LowerAlpha => alpha(&('a'..='z').collect::<Vec<_>>()),
        ListStyle::UpperAlpha => alpha(&('A'..='Z').collect::<Vec<_>>()),
        ListStyle::LowerGreek => alpha(&"αβγδεζηθικλμνξοπρστυφχψω".chars().collect::<Vec<_>>()),
    };
    Some(format!("{text}."))
}

fn roman(n: i64) -> String {
    if !(1..4000).contains(&n) {
        return n.to_string();
    }
    let mut n = n;
    let mut s = String::new();
    for (value, digits) in [
        (1000, "m"),
        (900, "cm"),
        (500, "d"),
        (400, "cd"),
        (100, "c"),
        (90, "xc"),
        (50, "l"),
        (40, "xl"),
        (10, "x"),
        (9, "ix"),
        (5, "v"),
        (4, "iv"),
        (1, "i"),
    ] {
        while n >= value {
            s.push_str(digits);
            n -= value;
        }
    }
    s
}
