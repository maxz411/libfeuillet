//! Document outline (`NAVM`) parser.
//!
//! Implemented from the LizardTech DjVu v3 Reference (§8.3.3).

use crate::bzz::decode_bzz;
use crate::error::{Error, Result};

const MAX_OUTLINE_DEPTH: usize = 64;

/// A single bookmark entry in the document outline (`NAVM`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutlineItem {
    /// Display title of the bookmark.
    pub title: String,
    /// Raw DjVu target URL (e.g. `#1`, `#p0005.djvu`, or `https://...`).
    pub url: String,
    /// Resolved 0-based page index if `url` targets a page in this document.
    pub page_index: Option<usize>,
    /// Nested child bookmarks.
    pub children: Vec<OutlineItem>,
}

/// Parses a `NAVM` chunk into a tree of `OutlineItem`s.
pub(crate) fn parse_navm<F>(
    data: &[u8],
    max_bzz_output: usize,
    max_entries: usize,
    resolve_url: F,
) -> Result<Vec<OutlineItem>>
where
    F: Fn(&str) -> Option<usize>,
{
    let raw = decode_bzz(data, max_bzz_output)?;
    if raw.len() < 2 {
        return Err(Error::InvalidOutline(
            "NAVM stream shorter than 2 bytes".into(),
        ));
    }
    let total_count = u16::from_be_bytes([raw[0], raw[1]]) as usize;
    if total_count > max_entries {
        return Err(Error::LimitExceeded("NAVM outline entry count"));
    }

    let mut pos = 2usize;
    let mut parsed = 0usize;
    let mut items = Vec::new();
    while parsed < total_count && pos < raw.len() {
        let item = parse_item(&raw, &mut pos, total_count, &mut parsed, 0, &resolve_url)?;
        items.push(item);
    }
    Ok(items)
}

fn parse_item<F>(
    raw: &[u8],
    pos: &mut usize,
    total_count: usize,
    parsed: &mut usize,
    depth: usize,
    resolve_url: &F,
) -> Result<OutlineItem>
where
    F: Fn(&str) -> Option<usize>,
{
    if depth > MAX_OUTLINE_DEPTH {
        return Err(Error::LimitExceeded("NAVM outline nesting depth"));
    }
    if *parsed >= total_count {
        return Err(Error::InvalidOutline(
            "NAVM children exceed declared count".into(),
        ));
    }
    if *pos + 4 > raw.len() {
        return Err(Error::InvalidOutline("truncated NAVM entry header".into()));
    }
    *parsed += 1;

    let n_children = raw[*pos] as usize;
    let desc_len = ((raw[*pos + 1] as usize) << 16)
        | ((raw[*pos + 2] as usize) << 8)
        | (raw[*pos + 3] as usize);
    *pos += 4;

    let desc_end = pos
        .checked_add(desc_len)
        .ok_or_else(|| Error::InvalidOutline("NAVM description length overflow".into()))?;
    if desc_end + 3 > raw.len() {
        return Err(Error::InvalidOutline(
            "truncated NAVM description or URL length".into(),
        ));
    }
    let title = String::from_utf8_lossy(&raw[*pos..desc_end]).into_owned();
    *pos = desc_end;

    let url_len =
        ((raw[*pos] as usize) << 16) | ((raw[*pos + 1] as usize) << 8) | (raw[*pos + 2] as usize);
    *pos += 3;

    let url_end = pos
        .checked_add(url_len)
        .ok_or_else(|| Error::InvalidOutline("NAVM URL length overflow".into()))?;
    if url_end > raw.len() {
        return Err(Error::InvalidOutline("truncated NAVM URL".into()));
    }
    let url = String::from_utf8_lossy(&raw[*pos..url_end]).into_owned();
    *pos = url_end;

    let page_index = resolve_url(&url);

    let mut children = Vec::with_capacity(n_children.min(64));
    for _ in 0..n_children {
        if *parsed >= total_count || *pos >= raw.len() {
            break;
        }
        children.push(parse_item(
            raw,
            pos,
            total_count,
            parsed,
            depth + 1,
            resolve_url,
        )?);
    }

    Ok(OutlineItem {
        title,
        url,
        page_index,
        children,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bzz::encode_bzz;

    #[test]
    fn parse_navm_spec_example() {
        // Matches §8.3.3 example:
        // Table of Contents (2 children, no URL)
        //   Introduction (#p0001.djvu)
        //   Datasheet (#p0002.djvu, 1 child)
        //     For More Info (Online) (https://example.org)
        let mut raw = Vec::new();
        raw.extend_from_slice(&4u16.to_be_bytes());
        let push_entry = |buf: &mut Vec<u8>, nch: u8, desc: &str, url: &str| {
            buf.push(nch);
            let dl = desc.len();
            buf.extend_from_slice(&[(dl >> 16) as u8, (dl >> 8) as u8, dl as u8]);
            buf.extend_from_slice(desc.as_bytes());
            let ul = url.len();
            buf.extend_from_slice(&[(ul >> 16) as u8, (ul >> 8) as u8, ul as u8]);
            buf.extend_from_slice(url.as_bytes());
        };
        push_entry(&mut raw, 2, "Table of Contents", "");
        push_entry(&mut raw, 0, "Introduction", "#p0001.djvu");
        push_entry(&mut raw, 1, "Datasheet", "#p0002.djvu");
        push_entry(&mut raw, 0, "For More Info (Online)", "https://example.org");

        let bzz = encode_bzz(&raw);
        let items = parse_navm(&bzz, 65536, 1000, |u| match u {
            "#p0001.djvu" => Some(0),
            "#p0002.djvu" => Some(1),
            _ => None,
        })
        .unwrap();

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Table of Contents");
        assert_eq!(items[0].page_index, None);
        assert_eq!(items[0].children.len(), 2);
        assert_eq!(items[0].children[0].page_index, Some(0));
        assert_eq!(items[0].children[1].page_index, Some(1));
        assert_eq!(items[0].children[1].children[0].url, "https://example.org");
    }
}
