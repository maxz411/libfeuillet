//! Annotation (`ANTa` / `ANTz`) S-expression parser for hyperlinks (`maparea`) and view hints.
//!
//! Implemented from the LizardTech DjVu v3 Reference (§8.3.4).

use crate::bzz::decode_bzz;
use crate::error::{Error, Result};
use crate::text::Rect;

/// Shape of a hyperlink / maparea annotation in top-left display pixel coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkArea {
    Rect(Rect),
    Oval(Rect),
    Text(Rect),
    Poly(Vec<(i32, i32)>),
    Line { x0: i32, y0: i32, x1: i32, y1: i32 },
}

/// A parsed `maparea` annotation / hyperlink from `ANTa`/`ANTz`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// Destination href (URL, `#page`, `#+1`, `#-1`, `#file_id`, or empty for text/line annotations).
    pub url: String,
    /// Optional HTML target frame name from `(url href target)`.
    pub target: Option<String>,
    /// Resolved 0-based page index if `url` targets a page in this document.
    pub page_index: Option<usize>,
    /// Tooltip/comment text.
    pub comment: String,
    /// Bounding geometry in top-left display pixel coordinates.
    pub area: LinkArea,
    /// Optional highlight color `(r, g, b)` from `(hilite #RRGGBB)`.
    pub hilite_color: Option<[u8; 3]>,
}

/// Parsed annotation metadata for a page (combining shared and page-local `ANTa`/`ANTz` chunks).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageAnnotations {
    /// Initial viewer background color `(r, g, b)` from `(background #RRGGBB)`.
    pub background: Option<[u8; 3]>,
    /// Initial zoom string from `(zoom ...)`.
    pub zoom: Option<String>,
    /// Initial display mode string from `(mode ...)`.
    pub mode: Option<String>,
    /// All parsed `maparea` annotations (hyperlinks, highlights, text boxes, lines).
    pub links: Vec<Link>,
}

#[derive(Debug, Clone)]
enum SExpr {
    Symbol(String),
    Str(String),
    List(Vec<SExpr>),
}

const MAX_SEXPR_DEPTH: usize = 64;

/// The most atoms and lists a page's annotations are parsed into; a page has a few
/// per link.
const MAX_SEXPR_NODES: usize = 200_000;

/// The forms [`parse_annotations`] reads; others are skipped without being parsed.
const USED_FORMS: [&str; 4] = ["background", "zoom", "mode", "maparea"];

/// Parses the top-level lists of `input` whose head is one of [`USED_FORMS`], until
/// [`MAX_SEXPR_NODES`] nodes have been made.
fn parse_sexprs(input: &str) -> Vec<SExpr> {
    let bytes = input.as_bytes();
    let mut pos = 0usize;
    let mut out = Vec::new();
    let mut nodes = MAX_SEXPR_NODES;
    while pos < bytes.len() && nodes > 0 {
        skip_ws(bytes, &mut pos);
        if pos >= bytes.len() {
            break;
        }
        if bytes[pos] != b'(' {
            skip_atom(bytes, &mut pos);
            continue;
        }
        let mut head_end = pos + 1;
        skip_ws(bytes, &mut head_end);
        let head_start = head_end;
        skip_atom(bytes, &mut head_end);
        let head = &bytes[head_start..head_end];
        if USED_FORMS.iter().any(|form| form.as_bytes() == head) {
            if let Some(expr) = parse_one(bytes, &mut pos, 0, &mut nodes) {
                out.push(expr);
            }
        } else {
            skip_list(bytes, &mut pos);
        }
    }
    out
}

/// Moves past the atom or string at `pos`, or one byte if it starts neither.
fn skip_atom(bytes: &[u8], pos: &mut usize) {
    let start = *pos;
    if bytes.get(*pos) == Some(&b'"') {
        skip_string(bytes, pos);
        return;
    }
    while *pos < bytes.len()
        && !bytes[*pos].is_ascii_whitespace()
        && !b"()\"".contains(&bytes[*pos])
    {
        *pos += 1;
    }
    if *pos == start {
        *pos += 1;
    }
}

/// Moves past the string opening at `pos`.
fn skip_string(bytes: &[u8], pos: &mut usize) {
    *pos += 1;
    while *pos < bytes.len() {
        match bytes[*pos] {
            b'\\' => *pos += 2,
            b'"' => {
                *pos += 1;
                return;
            }
            _ => *pos += 1,
        }
    }
}

/// Moves past the list opening at `pos`, and the lists and strings inside it.
fn skip_list(bytes: &[u8], pos: &mut usize) {
    let mut depth = 0usize;
    while *pos < bytes.len() {
        match bytes[*pos] {
            b'"' => {
                skip_string(bytes, pos);
                continue;
            }
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    *pos += 1;
                    return;
                }
            }
            _ => {}
        }
        *pos += 1;
    }
}

fn skip_ws(bytes: &[u8], pos: &mut usize) {
    while *pos < bytes.len() && bytes[*pos].is_ascii_whitespace() {
        *pos += 1;
    }
}

fn parse_one(bytes: &[u8], pos: &mut usize, depth: usize, nodes: &mut usize) -> Option<SExpr> {
    if depth > MAX_SEXPR_DEPTH {
        return None;
    }
    if *nodes == 0 {
        // Out of nodes: stop parsing altogether.
        *pos = bytes.len();
        return None;
    }
    *nodes -= 1;
    skip_ws(bytes, pos);
    if *pos >= bytes.len() {
        return None;
    }
    match bytes[*pos] {
        b'(' => {
            *pos += 1;
            let mut items = Vec::new();
            loop {
                skip_ws(bytes, pos);
                if *pos >= bytes.len() {
                    break;
                }
                if bytes[*pos] == b')' {
                    *pos += 1;
                    break;
                }
                if let Some(item) = parse_one(bytes, pos, depth + 1, nodes) {
                    items.push(item);
                } else {
                    *pos += 1;
                }
            }
            Some(SExpr::List(items))
        }
        b')' => {
            *pos += 1;
            None
        }
        b'"' => {
            *pos += 1;
            let mut buf = Vec::new();
            while *pos < bytes.len() {
                let b = bytes[*pos];
                if b == b'\\' && *pos + 1 < bytes.len() {
                    let next = bytes[*pos + 1];
                    match next {
                        b'"' | b'\\' => {
                            buf.push(next);
                            *pos += 2;
                        }
                        b'n' => {
                            buf.push(b'\n');
                            *pos += 2;
                        }
                        b'r' => {
                            buf.push(b'\r');
                            *pos += 2;
                        }
                        b't' => {
                            buf.push(b'\t');
                            *pos += 2;
                        }
                        _ => {
                            buf.push(b);
                            *pos += 1;
                        }
                    }
                } else if b == b'"' {
                    *pos += 1;
                    break;
                } else {
                    buf.push(b);
                    *pos += 1;
                }
            }
            Some(SExpr::Str(String::from_utf8_lossy(&buf).into_owned()))
        }
        _ => {
            let start = *pos;
            while *pos < bytes.len()
                && !bytes[*pos].is_ascii_whitespace()
                && bytes[*pos] != b'('
                && bytes[*pos] != b')'
                && bytes[*pos] != b'"'
            {
                *pos += 1;
            }
            Some(SExpr::Symbol(
                String::from_utf8_lossy(&bytes[start..*pos]).into_owned(),
            ))
        }
    }
}

fn as_str(expr: &SExpr) -> Option<&str> {
    match expr {
        SExpr::Symbol(s) | SExpr::Str(s) => Some(s.as_str()),
        SExpr::List(_) => None,
    }
}

fn as_i32(expr: &SExpr) -> Option<i32> {
    as_str(expr)?.parse::<i32>().ok()
}

fn parse_hex_color(s: &str) -> Option<[u8; 3]> {
    let hex = s.strip_prefix('#')?;
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b])
}

/// Decodes and merges a sequence of `(payload, is_compressed)` annotation chunks.
///
/// Coordinates in `maparea` are in bottom-left origin of the **rotated** page (§8.3.4.2.3),
/// so only a vertical flip `y_tl = display_height - y_bl` is needed to convert to top-left display coordinates.
pub(crate) fn parse_annotations<F>(
    chunks: &[(&[u8], bool)],
    display_height: u32,
    max_bzz_output: usize,
    resolve_url: F,
) -> Result<PageAnnotations>
where
    F: Fn(&str) -> Option<usize>,
{
    // All of a page's annotations together are held to one BZZ stream's limit.
    let mut combined = String::new();
    for &(data, compressed) in chunks {
        let budget = max_bzz_output.saturating_sub(combined.len());
        if compressed {
            let dec = decode_bzz(data, budget)?;
            combined.push_str(&String::from_utf8_lossy(&dec));
        } else {
            if data.len() > budget {
                return Err(Error::LimitExceeded("annotation bytes"));
            }
            combined.push_str(&String::from_utf8_lossy(data));
        }
        combined.push('\n');
        if combined.len() > max_bzz_output {
            return Err(Error::LimitExceeded("annotation bytes"));
        }
    }

    let mut out = PageAnnotations::default();
    let dh = i64::from(display_height);

    for expr in parse_sexprs(&combined) {
        let SExpr::List(items) = expr else { continue };
        let Some(head) = items.first().and_then(as_str) else {
            continue;
        };
        match head {
            "background" => {
                if let Some(c) = items.get(1).and_then(as_str).and_then(parse_hex_color) {
                    out.background = Some(c);
                }
            }
            "zoom" => {
                if let Some(z) = items.get(1).and_then(as_str) {
                    out.zoom = Some(z.to_string());
                }
            }
            "mode" => {
                if let Some(m) = items.get(1).and_then(as_str) {
                    out.mode = Some(m.to_string());
                }
            }
            "maparea" => {
                if items.len() < 4 {
                    continue;
                }
                let (url, target) = match &items[1] {
                    SExpr::Str(u) | SExpr::Symbol(u) => (u.clone(), None),
                    SExpr::List(u_list)
                        if u_list.first().and_then(as_str) == Some("url") && u_list.len() >= 2 =>
                    {
                        let href = u_list.get(1).and_then(as_str).unwrap_or("").to_string();
                        let tgt = u_list.get(2).and_then(as_str).map(ToString::to_string);
                        (href, tgt)
                    }
                    _ => continue,
                };
                let comment = as_str(&items[2]).unwrap_or("").to_string();
                let Some(area) = parse_area(&items[3], dh) else {
                    continue;
                };
                let mut hilite_color = None;
                for opt in &items[4..] {
                    if let SExpr::List(ol) = opt
                        && ol.first().and_then(as_str) == Some("hilite")
                    {
                        hilite_color = ol.get(1).and_then(as_str).and_then(parse_hex_color);
                    }
                }
                let page_index = resolve_url(&url);
                out.links.push(Link {
                    url,
                    target,
                    page_index,
                    comment,
                    area,
                    hilite_color,
                });
            }
            _ => {
                // Spec §8.3.4.2: unrecognized constructs are silently ignored.
            }
        }
    }

    Ok(out)
}

/// The area's shape in top-left display pixels, or `None` if it is malformed or a
/// coordinate falls outside `i32` once flipped. Coordinates are flipped in `i64`.
fn parse_area(expr: &SExpr, display_height: i64) -> Option<LinkArea> {
    let SExpr::List(items) = expr else {
        return None;
    };
    let kind = items.first().and_then(as_str)?;
    let num = |i: usize| items.get(i).and_then(as_i32).map(i64::from);
    let int = |v: i64| i32::try_from(v).ok();
    let flip_y = |y: i64| int(display_height - y);
    let rect = || -> Option<Rect> {
        let (x, y, w, h) = (num(1)?, num(2)?, num(3)?.max(0), num(4)?.max(0));
        // Both edges must be `i32`, so code adding the size to the corner can't overflow.
        int(x + w)?;
        Some(Rect::new(int(x)?, flip_y(y + h)?, w as u32, h as u32))
    };
    match kind {
        "rect" if items.len() >= 5 => Some(LinkArea::Rect(rect()?)),
        "oval" if items.len() >= 5 => Some(LinkArea::Oval(rect()?)),
        "text" if items.len() >= 5 => Some(LinkArea::Text(rect()?)),
        "line" if items.len() >= 5 => Some(LinkArea::Line {
            x0: int(num(1)?)?,
            y0: flip_y(num(2)?)?,
            x1: int(num(3)?)?,
            y1: flip_y(num(4)?)?,
        }),
        "poly" if items.len() >= 5 => {
            let mut pts = Vec::new();
            let mut i = 1;
            while i + 1 < items.len() {
                pts.push((int(num(i)?)?, flip_y(num(i + 1)?)?));
                i += 2;
            }
            Some(LinkArea::Poly(pts))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_maparea_links_and_view_hints() {
        let src = br##"
            (background #FFFFFF)
            (zoom page)
            (mode color)
            (maparea "https://example.org" "Visit" (rect 10 20 100 50) (hilite #FFFF00))
            (maparea (url "#3" "_self") "Chapter 1" (oval 50 100 80 40) (xor))
        "##;
        let annos = parse_annotations(&[(src.as_slice(), false)], 1000, 65536, |u| {
            if u == "#3" { Some(2) } else { None }
        })
        .unwrap();
        assert_eq!(annos.background, Some([255, 255, 255]));
        assert_eq!(annos.zoom.as_deref(), Some("page"));
        assert_eq!(annos.mode.as_deref(), Some("color"));
        assert_eq!(annos.links.len(), 2);
        assert_eq!(annos.links[0].url, "https://example.org");
        assert_eq!(
            annos.links[0].area,
            LinkArea::Rect(Rect::new(10, 930, 100, 50))
        );
        assert_eq!(annos.links[0].hilite_color, Some([255, 255, 0]));
        assert_eq!(annos.links[1].page_index, Some(2));
        assert_eq!(annos.links[1].target.as_deref(), Some("_self"));
    }

    #[test]
    fn hostile_colours_and_coordinates_are_dropped_not_panics() {
        // Six bytes after `#`, but not six hex digits.
        let src = "(background #aéaaa) \
            (maparea \"#1\" \"\" (rect 0 0 5 5) (hilite #ééé)) \
            (maparea \"#1\" \"\" (rect 2147483000 0 2000000 10)) \
            (maparea \"#1\" \"\" (rect 0 -2147483648 10 10)) \
            (maparea \"#1\" \"\" (oval 2147483647 2147483647 2147483647 2147483647)) \
            (maparea \"#1\" \"\" (text -2147483648 -2147483648 2147483647 2147483647)) \
            (maparea \"#1\" \"\" (line 0 -2147483648 2147483647 2147483647)) \
            (maparea \"#1\" \"\" (poly 0 0 2147483647 -2147483648 5 5))";
        let annos =
            parse_annotations(&[(src.as_bytes(), false)], 1000, 65536, |_| Some(0)).unwrap();
        assert_eq!(annos.background, None);
        // Only the plain rectangle and the text box, whose edges all fit, are left.
        assert_eq!(annos.links.len(), 2, "{:?}", annos.links);
        assert_eq!(annos.links[0].hilite_color, None);
        assert_eq!(annos.links[0].area, LinkArea::Rect(Rect::new(0, 995, 5, 5)));
        assert!(matches!(annos.links[1].area, LinkArea::Text(_)));
    }

    #[test]
    fn a_pages_annotations_share_one_byte_budget() {
        let chunk = vec![b' '; 40_000];
        let one = [(chunk.as_slice(), false)];
        assert!(parse_annotations(&one, 1000, 65536, |_| None).is_ok());
        let two = [(chunk.as_slice(), false), (chunk.as_slice(), false)];
        assert!(matches!(
            parse_annotations(&two, 1000, 65536, |_| None),
            Err(Error::LimitExceeded(_))
        ));
    }

    #[test]
    fn unused_forms_are_skipped_and_nodes_capped() {
        // An unused form holding a string with brackets, then a link.
        let src = br##"(metadata (Title "a) (b") (x y z)) junk (maparea "#1" "" (rect 0 0 5 5))"##;
        let annos =
            parse_annotations(&[(src.as_slice(), false)], 1000, 65536, |_| Some(0)).unwrap();
        assert_eq!(annos.links.len(), 1);
        // Past the node cap parsing stops: the link after a huge list is not read.
        let mut big = b"(mode ".to_vec();
        big.extend(b"a ".repeat(MAX_SEXPR_NODES));
        big.extend(br##") (maparea "#1" "" (rect 0 0 5 5))"##);
        let annos =
            parse_annotations(&[(big.as_slice(), false)], 1000, 1 << 24, |_| Some(0)).unwrap();
        assert!(annos.links.is_empty());
    }
}
