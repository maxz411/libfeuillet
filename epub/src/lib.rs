//! Reads EPUB 2 and 3 books into `feuillet-flow`'s styled tree.
//!
//! - **Container.** The first rootfile of `META-INF/container.xml` is the
//!   package. Each spine item is a [`Section`]: the linear ones in spine
//!   order, then the non-linear ones, so links into them resolve. Items that
//!   aren't XHTML or are missing from the archive are skipped.
//! - **Protection.** A book with `META-INF/rights.xml` or `META-INF/sinf.xml`,
//!   or whose `META-INF/encryption.xml` names any algorithm other than the
//!   two font obfuscations (`http://www.idpf.org/2008/embedding` and
//!   `http://ns.adobe.com/pdf/enc#RC`), fails with
//!   [`OpenError::Protected`]. Nothing is ever decrypted.
//! - **Fixed layout.** A book whose package says
//!   `rendition:layout` is `pre-paginated` opens only if every spine item
//!   shows nothing but one image (an `<img>`, or an `<svg>` wrapping one
//!   `<image>`): each becomes a section with [`Section::page`] set to the
//!   item's viewport and that image filling it. Otherwise it fails with
//!   [`OpenError::FixedLayout`].
//! - **Content.** XHTML is parsed leniently. Scripts, forms, audio, video,
//!   MathML and inline SVG are dropped, each replaced by its fallback text
//!   or image where it has one (`alt`, `alttext`, a poster), except an
//!   `<svg>` that only wraps one `<image>`, which is that image.
//! - **Styles.** The cascade runs here, over a built-in stylesheet for the
//!   HTML elements, then the book's linked and inline stylesheets, then
//!   `style` attributes, with specificity, `!important` and inheritance.
//!   Selectors are simplecss's (type, class, id, attribute, descendant,
//!   child, adjacent, `:first-child`); rules with others are skipped. Of
//!   at-rules only `@font-face`, `@import` and `@media` (applied when the
//!   query is empty, `all` or `screen`) are read. The properties understood
//!   are the fields of [`Style`](tree::Style), under the lowering rules at
//!   the top of [`feuillet_flow::tree`]. Lengths are resolved against a
//!   16px root.
//! - **Fonts.** `@font-face` sources inside the book become
//!   [`Content::fonts`], after undoing obfuscation and WOFF or WOFF2.
//! - **Links.** An `href` to a spine item is
//!   [`Target::Internal`](tree::Target::Internal) with that item's section
//!   index and the fragment as `id`. One with a scheme is `External`. One to
//!   a file in the book that isn't in the spine is no link.
//! - **Contents.** The EPUB 3 navigation document's `toc`, else the EPUB 2
//!   NCX, as [`Content::contents`]. The navigation document is laid out as
//!   a section only if the spine lists it.
//! - **Images.** [`Image::source`](tree::Image::source) is the file's path
//!   in the archive, which [`Content::resource`] reads on demand.

use std::sync::Arc;

use feuillet_flow::tree::Section;
use feuillet_flow::{Content, FontFace, Heading};
use feuillet_page::{Format, OpenError};

/// An opened book. Keeps the archive's bytes and reads from them on demand.
pub struct Epub {}

impl Epub {
    /// Opens a book: reads the container, the package and the navigation,
    /// and checks protection and layout. Content documents are parsed later,
    /// in [`Content::section`]. A file that isn't a zip archive or has no
    /// readable package is [`OpenError::Damaged`].
    pub fn open(bytes: Arc<[u8]>) -> Result<Self, OpenError> {
        let _ = bytes;
        Err(OpenError::Unsupported("EPUB isn't read yet".into()))
    }

    /// The package's first `dc:title`, if it has one.
    pub fn title(&self) -> Option<&str> {
        None
    }
}

impl Content for Epub {
    fn format(&self) -> Format {
        Format::Epub
    }

    fn section_count(&self) -> usize {
        1
    }

    fn section(&self, _index: usize) -> Section {
        Section::default()
    }

    fn resource(&self, _source: &str) -> Option<Arc<[u8]>> {
        None
    }

    fn fonts(&self) -> Vec<FontFace> {
        Vec::new()
    }

    fn contents(&self) -> Vec<Heading> {
        Vec::new()
    }
}
