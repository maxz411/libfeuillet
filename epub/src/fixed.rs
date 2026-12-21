//! Fixed-layout pages that are one image each.

use std::sync::Arc;

use feuillet_flow::tree::{Body, Display, Element, Image, Length, Node, Section, Style};

use crate::dom::{self, Data, Dom, Id};
use crate::{Book, build};

pub struct FixedPage {
    image: Arc<str>,
    alt: String,
    source: u32,
    size: (f32, f32),
}

impl FixedPage {
    pub fn section(&self) -> Section {
        let (width, height) = self.size;
        let style = Style {
            width: Length::Px(width),
            height: Length::Px(height),
            ..Style::default()
        };
        Section {
            nodes: vec![Node::Element(Element {
                display: Display::Block,
                style: Arc::new(style),
                body: Body::Image(Image {
                    source: self.image.clone(),
                    alt: self.alt.clone(),
                }),
                id: None,
                link: None,
                source: self.source,
            })],
            page: Some((width, height)),
        }
    }
}

/// `width=…, height=…` (a viewport meta or `rendition:viewport`).
pub fn viewport(content: &str) -> Option<(f32, f32)> {
    let mut width = None;
    let mut height = None;
    for part in content.split([',', ';']) {
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_end_matches("px").parse::<f32>().ok();
        match key.trim().to_ascii_lowercase().as_str() {
            "width" => width = value,
            "height" => height = value,
            _ => {}
        }
    }
    let size = (width?, height?);
    (size.0 > 0. && size.1 > 0. && size.0.is_finite() && size.1.is_finite()).then_some(size)
}

/// The page of a fixed-layout document, if all it shows is one image.
pub fn page(
    book: &Book,
    path: &str,
    bytes: &[u8],
    book_viewport: Option<(f32, f32)>,
    read: impl Fn(&str) -> Option<Vec<u8>>,
) -> Option<FixedPage> {
    let (text, base) = dom::decode(bytes);
    let dom = dom::parse(&text, base);
    let (image, src, alt, svg) = only_image(&dom)?;
    let source = book.image_source(path, src)?;
    let meta = dom.descendants(Dom::ROOT).find_map(|id| {
        let e = dom.element(id)?;
        (e.local() == "meta"
            && e.attr("name")
                .is_some_and(|n| n.eq_ignore_ascii_case("viewport")))
        .then(|| e.attr("content").and_then(viewport))
        .flatten()
    });
    let size = meta
        .or_else(|| svg.and_then(|svg| svg_size(&dom, svg)))
        .or(book_viewport)
        .or_else(|| {
            let bytes = if let Some(data) = source.strip_prefix("data:") {
                crate::path::data_uri(data)?
            } else {
                read(&source)?
            };
            let (w, h) = image_size(&bytes)?;
            Some((w as f32, h as f32))
        })?;
    Some(FixedPage {
        image: source,
        alt: alt.to_string(),
        source: dom.element(image).map_or(0, |e| e.source),
        size,
    })
}

/// The one image a document shows: its element, `src`, alt text and the
/// `<svg>` around it. `None` if it shows text or anything else.
fn only_image(dom: &Dom) -> Option<(Id, &str, &str, Option<Id>)> {
    let root = dom.find(Dom::ROOT, "body").unwrap_or(Dom::ROOT);
    let mut found = None;
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        match &dom.nodes[id].data {
            Data::Text(t) if !t.text.trim().is_empty() => return None,
            Data::Element(e) => match e.local() {
                "img" => {
                    if found.is_some() {
                        return None;
                    }
                    found = Some((id, e.attr("src")?, e.attr("alt").unwrap_or(""), None));
                    continue;
                }
                "svg" => {
                    let image = build::svg_image(dom, id)?;
                    if found.is_some() {
                        return None;
                    }
                    let href = dom.element(image)?.attr("href")?;
                    found = Some((image, href, "", Some(id)));
                    continue;
                }
                "script" | "style" | "head" | "title" => continue,
                _ => {}
            },
            _ => {}
        }
        stack.extend(dom.nodes[id].children.iter().rev());
    }
    found
}

fn svg_size(dom: &Dom, svg: Id) -> Option<(f32, f32)> {
    let e = dom.element(svg)?;
    if let Some(view_box) = e.attr("viewBox") {
        let numbers: Vec<f32> = view_box
            .split([' ', ','])
            .filter_map(|n| n.trim().parse().ok())
            .collect();
        if let [_, _, w, h] = numbers[..]
            && w > 0.
            && h > 0.
        {
            return Some((w, h));
        }
    }
    let number = |name| {
        e.attr(name)?
            .trim()
            .trim_end_matches("px")
            .parse::<f32>()
            .ok()
            .filter(|v| *v > 0.)
    };
    Some((number("width")?, number("height")?))
}

/// An encoded image's size in pixels, from its header: JPEG, PNG, GIF or
/// WebP.
pub fn image_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let be16 = |i: usize| Some(u16::from_be_bytes(bytes.get(i..i + 2)?.try_into().ok()?) as u32);
    let le16 = |i: usize| Some(u16::from_le_bytes(bytes.get(i..i + 2)?.try_into().ok()?) as u32);
    let be32 = |i: usize| Some(u32::from_be_bytes(bytes.get(i..i + 4)?.try_into().ok()?));
    let le24 = |i: usize| {
        let b = bytes.get(i..i + 3)?;
        Some(u32::from(b[0]) | u32::from(b[1]) << 8 | u32::from(b[2]) << 16)
    };
    let size = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        (be32(16)?, be32(20)?)
    } else if bytes.starts_with(b"GIF8") {
        (le16(6)?, le16(8)?)
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        match bytes.get(12..16)? {
            b"VP8 " => (le16(26)? & 0x3fff, le16(28)? & 0x3fff),
            b"VP8L" => {
                let b = bytes.get(21..25)?;
                let bits = u32::from_le_bytes(b.try_into().ok()?);
                ((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1)
            }
            b"VP8X" => (le24(24)? + 1, le24(27)? + 1),
            _ => return None,
        }
    } else if bytes.starts_with(&[0xff, 0xd8]) {
        let mut i = 2;
        loop {
            while bytes.get(i) == Some(&0xff) && bytes.get(i + 1) == Some(&0xff) {
                i += 1;
            }
            if *bytes.get(i)? != 0xff {
                return None;
            }
            let marker = *bytes.get(i + 1)?;
            let length = be16(i + 2)? as usize;
            if matches!(marker, 0xc0..=0xcf) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
                break (be16(i + 7)?, be16(i + 5)?);
            }
            i += 2 + length;
        }
    } else {
        return None;
    };
    (size.0 > 0 && size.1 > 0).then_some(size)
}
