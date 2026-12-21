//! Lays styled text out into pages.
//!
//! A front end (`feuillet-markdown`, `feuillet-epub`) parses a file into a
//! [`Content`]: sections of [styled tree](tree), the files they refer to,
//! embedded fonts and a table of contents. [`layout`] turns a `Content` and
//! [`LayoutOptions`] into a [`Source`] of pages, which libfeuillet draws,
//! searches and navigates like any other document.
//!
//! The layout knows no format, parses no CSS and never looks outside the
//! `Content` it was given.

pub mod tree;

use std::sync::Arc;

use feuillet_page::peniko::FontData;
use feuillet_page::{Format, LayoutOptions, Source};

use tree::{Section, Target};

/// A parsed document, ready to lay out. Front ends implement it; the layout
/// calls it from several threads at once and keeps the `Arc` for as long as
/// any [`Source`] laid out from it lives, so a relayout parses nothing
/// again unless the implementation chooses to.
pub trait Content: Send + Sync {
    /// [`Format::Epub`] or [`Format::Markdown`]: what the laid-out
    /// [`Source::format`] reports.
    fn format(&self) -> Format;

    /// How many sections the document has, at least one. A Markdown file is
    /// one section; an EPUB has one for each spine item it shows, linear
    /// ones in spine order and then the others.
    fn section_count(&self) -> usize;

    /// A section's styled tree. Called once per section for each layout, in
    /// any order and concurrently, so an implementation can parse sections
    /// on the layout's threads and keep none of them. A section that fails
    /// to parse is an empty one. `index` is below [`Content::section_count`].
    fn section(&self, index: usize) -> Section;

    /// The encoded bytes of the file an [`Image`](tree::Image) names, or
    /// `None` if it is missing. The layout decodes them when the page is
    /// drawn and asks again after dropping them.
    fn resource(&self, source: &str) -> Option<Arc<[u8]>>;

    /// The fonts the document embeds, as plain OpenType or TrueType files
    /// (already taken out of WOFF and deobfuscated). Called once per layout.
    fn fonts(&self) -> Vec<FontFace> {
        Vec::new()
    }

    /// The table of contents, top level first. The layout resolves each
    /// target to a page.
    fn contents(&self) -> Vec<Heading> {
        Vec::new()
    }
}

/// An embedded font and what the document calls it.
#[derive(Clone)]
pub struct FontFace {
    /// The family name the document's styles use for it (`@font-face`'s
    /// `font-family`), which need not be the name inside the font.
    pub family: Arc<str>,
    /// The weight and style the document declares for the face, or `None` to
    /// take them from the font.
    pub weight: Option<u16>,
    pub italic: Option<bool>,
    pub data: FontData,
}

/// An entry of a document's table of contents.
#[derive(Clone, Debug, PartialEq)]
pub struct Heading {
    pub title: String,
    /// `None` for an entry that only groups its children.
    pub target: Option<Target>,
    pub children: Vec<Heading>,
}

/// Lays a document out into pages.
///
/// `fonts` are the host's own, used after the document's embedded fonts and
/// before any system font: a browser host, which has no system fonts, passes
/// at least one text face here.
///
/// The result reports `content.format()`, has at least one page, and
/// implements all of [`Source`]: `layout` returns `options` normalized (or
/// `None` when every section is a fixed page) and `relaid` lays the same
/// `content` out again. A [`Location`](feuillet_page::Location) names a
/// section and a byte of its source, as [`tree::Text::source`] and
/// [`tree::Element::source`] map them.
pub fn layout(
    content: Arc<dyn Content>,
    options: &LayoutOptions,
    fonts: &[FontData],
) -> Arc<dyn Source> {
    let _ = (content, options, fonts);
    unimplemented!("feuillet-flow has no layout yet")
}
