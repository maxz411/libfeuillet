//! Paths inside the archive: no leading `/`, percent-decoded, `.` and `..`
//! resolved.

use feuillet_page::scheme;
use percent_encoding::percent_decode_str;

pub fn percent_decode(s: &str) -> String {
    percent_decode_str(s).decode_utf8_lossy().into_owned()
}

/// `relative` (decoded) joined to the directory `dir`, normalized.
pub fn normalize(dir: &str, relative: &str) -> String {
    let mut parts: Vec<&str> = if relative.starts_with('/') {
        Vec::new()
    } else {
        dir.split('/').filter(|p| !p.is_empty()).collect()
    };
    for part in relative.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

fn directory(file: &str) -> &str {
    file.rfind('/').map_or("", |i| &file[..i])
}

/// A path as rbook gives it (absolute and percent-encoded) in our form.
pub fn archive_path(href: &str) -> String {
    let href = href.split(['#', '?']).next().unwrap_or("");
    normalize("", &percent_decode(href))
}

/// Resolves an `href` without a scheme in the file at `base`: the target's
/// path and its fragment. An `href` that is only a fragment is `base`.
pub fn resolve(base: &str, href: &str) -> Option<(String, Option<String>)> {
    if scheme(href).is_some() {
        return None;
    }
    let (rest, fragment) = match href.split_once('#') {
        Some((rest, fragment)) => (rest, Some(percent_decode(fragment))),
        None => (href, None),
    };
    let rest = rest.split('?').next().unwrap_or("");
    let path = if rest.is_empty() {
        base.to_string()
    } else {
        normalize(directory(base), &percent_decode(rest))
    };
    Some((path, fragment))
}

/// The bytes of a `data:` URI (after `data:`): base64 or percent-encoded.
pub fn data_uri(data: &str) -> Option<Vec<u8>> {
    let (header, payload) = data.split_once(',')?;
    let payload: Vec<u8> = percent_decode_str(payload).collect();
    if !header.to_ascii_lowercase().ends_with(";base64") {
        return Some(payload);
    }
    let mut out = Vec::with_capacity(payload.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0;
    for c in payload {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            c if c.is_ascii_whitespace() => continue,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_relative_paths() {
        assert_eq!(
            resolve("OEBPS/text/ch1.xhtml", "../images/a%20b.png"),
            Some(("OEBPS/images/a b.png".into(), None))
        );
        assert_eq!(
            resolve("OEBPS/ch1.xhtml", "#note-3"),
            Some(("OEBPS/ch1.xhtml".into(), Some("note-3".into())))
        );
        assert_eq!(
            resolve("OEBPS/ch1.xhtml", "ch2.xhtml?x=1#top"),
            Some(("OEBPS/ch2.xhtml".into(), Some("top".into())))
        );
        assert_eq!(resolve("a.xhtml", "https://example.com"), None);
        assert_eq!(
            archive_path("/OEBPS/My%20Book.xhtml"),
            "OEBPS/My Book.xhtml"
        );
    }

    #[test]
    fn decodes_data_uris() {
        assert_eq!(
            data_uri("image/png;base64,aGVsbG8="),
            Some(b"hello".to_vec())
        );
        assert_eq!(
            data_uri("image/png;base64,aGVsbG8%3D"),
            Some(b"hello".to_vec())
        );
        assert_eq!(
            data_uri("image/png;base64,%2B%2F%2B%2F"),
            Some(vec![0xfb, 0xff, 0xbf])
        );
        assert_eq!(data_uri("text/plain,a%20b"), Some(b"a b".to_vec()));
        assert_eq!(
            data_uri("image/png,%89PNG%FF"),
            Some(b"\x89PNG\xff".to_vec())
        );
    }
}
