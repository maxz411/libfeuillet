//! Embedded fonts: `META-INF/encryption.xml`, the two obfuscation schemes,
//! WOFF and WOFF2.

use std::sync::Arc;

use feuillet_flow::FontFace;
use feuillet_page::peniko::{Blob, FontData};
use quick_xml::events::Event;
use sha1::{Digest, Sha1};

use crate::{Book, css, path};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Obfuscation {
    /// IDPF: the first 1040 bytes XORed with the SHA-1 of the unique
    /// identifier, white space removed.
    Idpf,
    /// Adobe: the first 1024 bytes XORed with the 16 bytes of the
    /// `urn:uuid:` identifier.
    Adobe,
}

/// The `(CipherReference URI, EncryptionMethod Algorithm)` of each
/// `EncryptedData` in `encryption.xml`.
pub fn encryption_entries(xml: &[u8]) -> Vec<(String, String)> {
    let mut reader = quick_xml::Reader::from_reader(xml);
    let mut out = Vec::new();
    let mut algorithm = None;
    let mut uri = None;
    let mut buf = Vec::new();
    loop {
        let event = match reader.read_event_into(&mut buf) {
            Ok(Event::Eof) | Err(_) => break,
            Ok(event) => event,
        };
        let (start, empty) = match &event {
            Event::Start(e) => (Some(e.clone()), false),
            Event::Empty(e) => (Some(e.clone()), true),
            _ => (None, false),
        };
        if let Some(e) = start {
            let name = e.local_name();
            let attr = |key: &str| {
                e.attributes()
                    .flatten()
                    .find_map(|a| (a.key.local_name().as_ref() == key).then(|| a.value.to_string()))
            };
            match name.as_ref() {
                "EncryptedData" if !empty => {
                    algorithm = None;
                    uri = None;
                }
                "EncryptionMethod" if algorithm.is_none() => algorithm = attr("Algorithm"),
                "CipherReference" => uri = attr("URI"),
                _ => {}
            }
        }
        if let Event::End(e) = &event
            && e.local_name().as_ref() == "EncryptedData"
        {
            out.push((
                uri.take().unwrap_or_default(),
                algorithm.take().unwrap_or_default(),
            ));
        }
        buf.clear();
    }
    out
}

/// Undoes an obfuscation in place.
pub fn deobfuscate(data: &mut [u8], kind: Obfuscation, identifier: &str) {
    match kind {
        Obfuscation::Idpf => {
            let id: String = identifier
                .chars()
                .filter(|c| !matches!(c, ' ' | '\t' | '\r' | '\n'))
                .collect();
            let key = Sha1::digest(id.as_bytes());
            for (i, byte) in data.iter_mut().take(1040).enumerate() {
                *byte ^= key[i % key.len()];
            }
        }
        Obfuscation::Adobe => {
            let hex: String = identifier
                .trim()
                .trim_start_matches("urn:uuid:")
                .chars()
                .filter(|c| c.is_ascii_hexdigit())
                .collect();
            if hex.len() != 32 {
                return;
            }
            let key: Vec<u8> = (0..16)
                .filter_map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok())
                .collect();
            for (i, byte) in data.iter_mut().take(1024).enumerate() {
                *byte ^= key[i % 16];
            }
        }
    }
}

/// A font file as plain OpenType or TrueType: unwrapped from WOFF or WOFF2,
/// or `None` if it is neither.
pub fn sfnt(data: Vec<u8>) -> Option<Vec<u8>> {
    let data = match data.get(..4)? {
        b"wOFF" => wuff::decompress_woff1(&data).ok()?,
        b"wOF2" => wuff::decompress_woff2(&data).ok()?,
        _ => data,
    };
    matches!(
        data.get(..4)?,
        [0, 1, 0, 0] | b"OTTO" | b"true" | b"ttcf" | b"typ1"
    )
    .then_some(data)
}

/// Reads one `@font-face` of the stylesheet at `sheet`.
pub fn face(
    book: &Book,
    sheet: &str,
    body: &str,
    read: impl Fn(&str) -> Option<Vec<u8>>,
) -> Option<(FontFace, String)> {
    let mut family = None;
    let mut weight = None;
    let mut italic = None;
    let mut sources = Vec::new();
    for d in css::declarations(body) {
        match d.name.to_ascii_lowercase().as_str() {
            "font-family" => family = Some(css::unquote(d.value).trim().to_string()),
            "font-weight" => {
                weight = match d.value.trim().to_ascii_lowercase().as_str() {
                    "normal" => Some(400),
                    "bold" => Some(700),
                    v => v.parse::<u16>().ok().filter(|w| (1..=1000).contains(w)),
                }
            }
            "font-style" => {
                italic = match d.value.trim().to_ascii_lowercase().as_str() {
                    "normal" => Some(false),
                    v if v.starts_with("italic") || v.starts_with("oblique") => Some(true),
                    _ => None,
                }
            }
            "src" => sources = css::urls(d.value),
            _ => {}
        }
    }
    let family = family.filter(|f| !f.is_empty())?;
    sources.into_iter().find_map(|url| {
        let (path, _) = path::resolve(sheet, &url)?;
        let data = load(book, &path, read(&path)?)?;
        Some((
            FontFace {
                family: Arc::from(family.as_str()),
                weight,
                italic,
                data: FontData::new(Blob::from(data), 0),
            },
            path,
        ))
    })
}

/// A font file of the book as plain OpenType: deobfuscated and unwrapped.
fn load(book: &Book, path: &str, mut data: Vec<u8>) -> Option<Vec<u8>> {
    if let Some(&kind) = book.obfuscated.get(path) {
        let identifier = match kind {
            Obfuscation::Idpf => &book.identifier,
            Obfuscation::Adobe => &book.uuid,
        };
        deobfuscate(&mut data, kind, identifier);
    }
    sfnt(data)
}

/// Whether a manifest item is a font.
pub fn is_font(path: &str, media_type: &str) -> bool {
    let path = path.to_ascii_lowercase();
    media_type.contains("font")
        || media_type.contains("opentype")
        || media_type.contains("truetype")
        || [".otf", ".ttf", ".woff", ".woff2"]
            .iter()
            .any(|e| path.ends_with(e))
}

/// A font the book embeds without `@font-face`, under the family name
/// inside it.
pub fn named(book: &Book, path: &str, data: Vec<u8>) -> Option<FontFace> {
    let data = load(book, path, data)?;
    let family = family_name(&data)?;
    Some(FontFace {
        family: family.into(),
        weight: None,
        italic: None,
        data: FontData::new(Blob::from(data), 0),
    })
}

/// The family name in a font's `name` table: the typographic family
/// (16), else the family (1); Windows Unicode records first.
pub fn family_name(data: &[u8]) -> Option<String> {
    let u16_at = |i: usize| Some(u16::from_be_bytes(data.get(i..i + 2)?.try_into().ok()?) as usize);
    let u32_at = |i: usize| Some(u32::from_be_bytes(data.get(i..i + 4)?.try_into().ok()?) as usize);
    let offset = if data.starts_with(b"ttcf") {
        u32_at(12)?
    } else {
        0
    };
    let tables = u16_at(offset + 4)?;
    let name = (0..tables).find_map(|t| {
        let record = offset + 12 + 16 * t;
        (data.get(record..record + 4)? == b"name").then(|| u32_at(record + 8))?
    })?;
    let count = u16_at(name + 2)?;
    let strings = name + u16_at(name + 4)?;
    let mut best: Option<(u8, String)> = None;
    for r in 0..count {
        let record = name + 6 + 12 * r;
        let (platform, encoding, id) = (u16_at(record)?, u16_at(record + 2)?, u16_at(record + 6)?);
        let (length, start) = (u16_at(record + 8)?, strings + u16_at(record + 10)?);
        let bytes = data.get(start..start + length)?;
        let text = match (platform, encoding) {
            (3, 0 | 1 | 10) | (0, _) => char::decode_utf16(
                bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&p| u16::from_be_bytes(p)),
            )
            .map(|c| c.unwrap_or('\u{FFFD}'))
            .collect::<String>(),
            (1, 0) => bytes.iter().map(|&b| b as char).collect(),
            _ => continue,
        };
        let rank = match (id, platform) {
            (16, 3 | 0) => 4,
            (16, _) => 3,
            (1, 3 | 0) => 2,
            (1, _) => 1,
            _ => continue,
        };
        let text = text.trim().to_string();
        if !text.is_empty() && best.as_ref().is_none_or(|(r, _)| rank > *r) {
            best = Some((rank, text));
        }
    }
    best.map(|(_, name)| name)
}
