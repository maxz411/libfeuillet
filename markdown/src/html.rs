//! Just enough HTML to read the raw tags people put in Markdown: a tokenizer
//! that keeps its state across pulldown-cmark's HTML events (a comment or a
//! tag can span several lines of an HTML block), and character references.

/// A token, with offsets into the file.
#[derive(Debug, PartialEq)]
pub enum Token {
    Text { text: String, start: u32, end: u32 },
    Start(Tag),
    End { name: String, start: u32 },
}

#[derive(Debug, PartialEq)]
pub struct Tag {
    /// Lowercased.
    pub name: String,
    /// Names lowercased, values decoded.
    pub attributes: Vec<(String, String)>,
    pub self_closing: bool,
    pub start: u32,
}

impl Tag {
    pub fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// Elements whose content is never shown.
const HIDDEN: [&str; 4] = ["script", "style", "title", "template"];

#[derive(Default)]
pub struct Tokenizer {
    in_comment: bool,
    /// The start of a tag cut off by the end of an event, and where it began.
    pending: Option<(String, u32)>,
    /// Inside a hidden element: skip until its end tag.
    hidden: Option<String>,
}

impl Tokenizer {
    /// Tokenizes one HTML event: `raw`, which starts at offset `start` and
    /// ends at `end` in the file.
    pub fn feed(&mut self, raw: &str, start: u32, end: u32) -> Vec<Token> {
        let (text, carried, carried_at) = match self.pending.take() {
            Some((mut pending, at)) => {
                let carried = pending.len();
                pending.push_str(raw);
                (pending, carried, at)
            }
            None => (raw.to_owned(), 0, start),
        };
        let at = |position: usize| -> u32 {
            if position < carried {
                carried_at + position as u32
            } else {
                (start + (position - carried) as u32).min(end)
            }
        };
        let bytes = text.as_bytes();
        let mut tokens = Vec::new();
        let mut i = 0;
        let mut text_from = 0;
        let flush = |tokens: &mut Vec<Token>, from: usize, to: usize| {
            if from < to {
                tokens.push(Token::Text {
                    text: decode_entities(&text[from..to]),
                    start: at(from),
                    end: at(to),
                });
            }
        };
        while i < bytes.len() {
            if self.in_comment {
                match text[i..].find("-->") {
                    Some(close) => {
                        i += close + 3;
                        self.in_comment = false;
                        text_from = i;
                    }
                    None => {
                        i = bytes.len();
                        text_from = i;
                    }
                }
                continue;
            }
            if let Some(hidden) = &self.hidden {
                let close = format!("</{hidden}");
                match find_ignoring_case(&text[i..], &close) {
                    Some(found) => {
                        i += found;
                        text_from = i;
                        self.hidden = None;
                    }
                    None => {
                        i = bytes.len();
                        text_from = i;
                        continue;
                    }
                }
            }
            let Some(open) = text[i..].find('<') else {
                break;
            };
            i += open;
            let rest = &text[i..];
            if rest.starts_with("<!--") {
                flush(&mut tokens, text_from, i);
                self.in_comment = true;
                i += 4;
                text_from = i;
                continue;
            }
            let next = rest.as_bytes().get(1).copied();
            let is_tag = match next {
                Some(b'!' | b'?') => true,
                Some(b'/') => rest.as_bytes().get(2).is_some_and(u8::is_ascii_alphabetic),
                Some(byte) => byte.is_ascii_alphabetic(),
                None => false,
            };
            if !is_tag {
                i += 1;
                continue;
            }
            let Some(length) = tag_length(rest) else {
                flush(&mut tokens, text_from, i);
                self.pending = Some((rest.to_owned(), at(i)));
                return tokens;
            };
            flush(&mut tokens, text_from, i);
            let source = &rest[..length];
            if let Some(token) = parse_tag(source, at(i)) {
                if let Token::Start(tag) = &token
                    && !tag.self_closing
                    && HIDDEN.contains(&tag.name.as_str())
                {
                    self.hidden = Some(tag.name.clone());
                } else {
                    tokens.push(token);
                }
            }
            i += length;
            text_from = i;
        }
        if !self.in_comment && self.hidden.is_none() {
            flush(&mut tokens, text_from, bytes.len());
        }
        tokens
    }
}

fn find_ignoring_case(haystack: &str, needle: &str) -> Option<usize> {
    let haystack = haystack.as_bytes();
    let needle = needle.as_bytes();
    haystack
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}

/// The length of the tag at the start of `text` up to and including its
/// `>`, skipping quoted attribute values, or `None` if it doesn't end here.
fn tag_length(text: &str) -> Option<usize> {
    let mut quote = None;
    for (i, byte) in text.bytes().enumerate().skip(1) {
        match (quote, byte) {
            (Some(open), _) if byte == open => quote = None,
            (Some(_), _) => {}
            (None, b'"' | b'\'') => quote = Some(byte),
            (None, b'>') => return Some(i + 1),
            _ => {}
        }
    }
    None
}

/// A start or end tag from its source, `<…>` included. Declarations and
/// processing instructions give `None`.
fn parse_tag(source: &str, start: u32) -> Option<Token> {
    let inner = &source[1..source.len() - 1];
    if let Some(name) = inner.strip_prefix('/') {
        let name: String = name
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect();
        return Some(Token::End {
            name: name.to_ascii_lowercase(),
            start,
        });
    }
    if inner.starts_with(['!', '?']) {
        return None;
    }
    let (inner, self_closing) = match inner.strip_suffix('/') {
        Some(inner) => (inner, true),
        None => (inner, false),
    };
    let name_length = inner
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .unwrap_or(inner.len());
    let name = inner[..name_length].to_ascii_lowercase();
    let mut attributes = Vec::new();
    let mut rest = &inner[name_length..];
    loop {
        rest = rest.trim_start();
        let key_length = rest
            .find(|c: char| c.is_whitespace() || c == '=')
            .unwrap_or(rest.len());
        if key_length == 0 {
            break;
        }
        let key = rest[..key_length].to_ascii_lowercase();
        rest = rest[key_length..].trim_start();
        let mut value = String::new();
        if let Some(after) = rest.strip_prefix('=') {
            let after = after.trim_start();
            let (raw, remaining) = match after.chars().next() {
                Some(quote @ ('"' | '\'')) => match after[1..].find(quote) {
                    Some(close) => (&after[1..close + 1], &after[close + 2..]),
                    None => (&after[1..], ""),
                },
                _ => {
                    let end = after.find(char::is_whitespace).unwrap_or(after.len());
                    (&after[..end], &after[end..])
                }
            };
            value = decode_entities(raw);
            rest = remaining;
        }
        attributes.push((key, value));
    }
    Some(Token::Start(Tag {
        name,
        attributes,
        self_closing,
        start,
    }))
}

/// Decodes character references: numeric ones and the few named ones people
/// write by hand. Others are left as written.
pub fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let decoded = rest[1..]
            .find(';')
            .filter(|&end| end <= 10)
            .and_then(|end| {
                let name = &rest[1..end + 1];
                let c = if let Some(number) = name.strip_prefix('#') {
                    let value = match number.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok(),
                        None => number.parse().ok(),
                    }?;
                    char::from_u32(value).unwrap_or('\u{FFFD}')
                } else {
                    match name {
                        "amp" => '&',
                        "lt" => '<',
                        "gt" => '>',
                        "quot" => '"',
                        "apos" => '\'',
                        "nbsp" => '\u{A0}',
                        "copy" => '©',
                        "reg" => '®',
                        "trade" => '™',
                        "hellip" => '…',
                        "mdash" => '—',
                        "ndash" => '–',
                        "middot" => '·',
                        _ => return None,
                    }
                };
                Some((c, end + 2))
            });
        match decoded {
            Some((c, length)) => {
                out.push(c);
                rest = &rest[length..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Decodes `%XX` escapes; a malformed one is kept as written.
pub fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = text.get(i + 1..i + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizes_tags_text_and_comments_across_events() {
        let mut tokenizer = Tokenizer::default();
        let tokens = tokenizer.feed("<p align=\"center\">a &amp; b<!-- x", 10, 43);
        assert_eq!(tokens.len(), 2);
        let Token::Start(tag) = &tokens[0] else {
            panic!()
        };
        assert_eq!(
            (tag.name.as_str(), tag.attribute("align")),
            ("p", Some("center"))
        );
        assert_eq!(
            tokens[1],
            Token::Text {
                text: "a & b".into(),
                start: 28,
                end: 37
            }
        );
        let tokens = tokenizer.feed("y --><img\n", 44, 54);
        assert!(tokens.is_empty());
        let tokens = tokenizer.feed("src='a.png' /></p>", 54, 72);
        let Token::Start(tag) = &tokens[0] else {
            panic!()
        };
        assert_eq!(tag.start, 49);
        assert!(tag.self_closing);
        assert_eq!(tag.attribute("src"), Some("a.png"));
        assert!(matches!(&tokens[1], Token::End { name, .. } if name == "p"));
    }

    #[test]
    fn hides_scripts_and_keeps_stray_angle_brackets() {
        let mut tokenizer = Tokenizer::default();
        let tokens = tokenizer.feed("a <script>x < y</script> 1 < 2", 0, 30);
        let texts: Vec<_> = tokens
            .iter()
            .filter_map(|token| match token {
                Token::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, ["a ", " 1 < 2"]);
    }

    #[test]
    fn decodes() {
        assert_eq!(decode_entities("&lt;&#65;&#x42;&bogus; &"), "<AB&bogus; &");
        assert_eq!(percent_decode("my%20file%2.png"), "my file%2.png");
    }
}
