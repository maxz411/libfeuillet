//! Reads Markdown into `feuillet-flow`'s styled tree.
//!
//! The flavour is CommonMark with GitHub's tables, task lists, strikethrough
//! and alerts, footnotes, `$…$` and `$$…$$` math, and a YAML front matter
//! block, which is read for a `title` and not shown. What the tree gets:
//!
//! - One [`Section`] holding the whole file. Every [`Text`](tree::Text) and
//!   [`Element`](tree::Element) carries its byte offset in the file, from
//!   pulldown-cmark's offset iterator.
//! - Styles from one built-in stylesheet, computed here: there is no CSS.
//!   Body text is the generic sans-serif family at 16px; code is the generic
//!   monospace family; headings have `break_after: Avoid`.
//! - Headings carry the `id` GitHub gives them (lowercased, punctuation
//!   dropped, spaces to hyphens, `-1`, `-2`… for repeats), and make up
//!   [`Content::contents`], nested by level.
//! - A link to `#fragment` is [`Target::Internal`](tree::Target::Internal)
//!   in section 0. Every other link is `Target::External` with the
//!   destination as written, including links to sibling files.
//! - An image with a relative path is read through the host's
//!   [`Resources`] while parsing and kept; its `source` key is the path as
//!   written. An image with a scheme or an absolute path is never fetched
//!   and shows its alt text.
//! - Math is a [`Math`](tree::Math) element: inline for `$…$`, a centered
//!   block for `$$…$$`.
//! - Footnote definitions are collected at the end of the section under a
//!   rule, in order of first reference, each with a link back; references
//!   are superscript links to them.
//! - Task list items have [`Marker::Task`](tree::Marker::Task); ordered
//!   items their number as [`Marker::Text`](tree::Marker::Text).
//! - Tables are [`Display::Table`](tree::Display::Table) with `collapse`, a
//!   header row, and each column's alignment as its cells' `text_align`.
//! - Code blocks are `white_space: PreWrap` blocks, not highlighted: a page
//!   can't scroll sideways, so long lines wrap.
//! - Raw HTML: `<br>`, `<img>`, `<hr>`, `<a>`, the common inline tags
//!   (`<b>`, `<i>`, `<code>`, `<kbd>`, `<mark>`, `<sub>`, `<sup>`, `<u>`,
//!   `<s>` and their synonyms), `<p>`, `<div>` and `<h1>`–`<h6>` (with
//!   `align`), `<details>` (shown open), `<summary>` and simple tables map to
//!   the elements they name. Any other tag is dropped and its text kept;
//!   comments, `<script>` and `<style>` are dropped whole.

mod builder;
mod html;
mod style;

use std::collections::HashMap;
use std::sync::Arc;

use feuillet_flow::tree::Section;
use feuillet_flow::{Content, Heading};
use feuillet_page::{Format, Resources};

/// A parsed Markdown file.
pub struct Markdown {
    section: Arc<Section>,
    title: Option<String>,
    contents: Vec<Heading>,
    images: HashMap<Arc<str>, Arc<[u8]>>,
}

impl Markdown {
    /// Parses a file. Never fails: any text is Markdown, and each byte that
    /// isn't part of valid UTF-8 is read as `?`, so the offsets in the tree
    /// are always offsets into `source`. `resources` reads the images the
    /// file refers to; without it they show their alt text.
    pub fn parse(source: &[u8], resources: Option<&dyn Resources>) -> Self {
        let text = lossy(source);
        let built = builder::build(&text, resources);
        Self {
            section: Arc::new(built.section),
            title: built.title,
            contents: built.contents,
            images: built.images,
        }
    }

    /// The front matter's `title`, else the text of the first level-one
    /// heading, else `None`.
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }
}

impl Content for Markdown {
    fn format(&self) -> Format {
        Format::Markdown
    }

    fn section_count(&self) -> usize {
        1
    }

    fn section(&self, _index: usize) -> Arc<Section> {
        self.section.clone()
    }

    fn resource(&self, source: &str) -> Option<Arc<[u8]>> {
        self.images.get(source).cloned()
    }

    fn contents(&self) -> Vec<Heading> {
        self.contents.clone()
    }
}

/// `source` as text of the same length: each byte of invalid UTF-8 is `?`.
fn lossy(source: &[u8]) -> String {
    let mut text = String::with_capacity(source.len());
    for chunk in source.utf8_chunks() {
        text.push_str(chunk.valid());
        text.extend(std::iter::repeat_n('?', chunk.invalid().len()));
    }
    text
}

#[cfg(test)]
mod tests;
