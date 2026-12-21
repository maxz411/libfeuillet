//! Opening a document of any format, and what every format answers.
//!
//! [`Document`] is still a PDF inside. What is here is the interface the
//! other formats come in through, with the answers a PDF gives to it; the
//! formats themselves arrive as [`Source`]s from [`source`].

use std::sync::Arc;

use feuillet_page::peniko::FontData;
use feuillet_page::{
    Destination, Format, LayoutOptions, Link, Location, OpenError, OutlineEntry, Resources, Source,
};

use crate::{DecryptionError, Document, LoadPdfError};

/// How to open a file. The default detects the format, gives no password and
/// lays EPUB and Markdown out on [`LayoutOptions::default`] pages.
#[derive(Clone, Copy, Default)]
pub struct OpenOptions<'a> {
    /// The file's format, or `None` to tell from its first bytes
    /// ([`Format::detect`]). Markdown is never detected: name it.
    pub format: Option<Format>,
    /// For a protected PDF; empty for none. Other formats ignore it.
    pub password: &'a str,
    /// The pages EPUB and Markdown are laid out into. Other formats ignore
    /// it.
    pub layout: LayoutOptions,
    /// Reads the images a Markdown file refers to. Used only during the
    /// call that opens the file. Other formats ignore it.
    pub resources: Option<&'a dyn Resources>,
    /// The host's fonts for EPUB and Markdown text, tried after the fonts a
    /// book embeds and before the system's. A browser host passes at least
    /// one text face; a native host needn't pass any.
    pub fonts: &'a [FontData],
}

impl Document {
    /// Opens a file of any format this build includes.
    ///
    /// A file whose format is neither named nor detected is tried as a PDF,
    /// as [`Document::new`] does, and is [`OpenError::Unsupported`] if it
    /// isn't one.
    pub fn open(data: Vec<u8>, options: &OpenOptions<'_>) -> Result<Self, OpenError> {
        let detected = options.format.or_else(|| Format::detect(&data));
        match detected.unwrap_or(Format::Pdf) {
            Format::Pdf => {
                Self::new_with_password(data, options.password).map_err(|error| match error {
                    LoadPdfError::Decryption(DecryptionError::PasswordProtected) => {
                        OpenError::Password
                    }
                    _ if detected.is_none() => OpenError::Unsupported("unrecognised format".into()),
                    other => OpenError::Damaged(other.to_string()),
                })
            }
            // Until a document can hold a `Source`: see `source`.
            format => Err(OpenError::Unsupported(format!("{format:?} isn't built in"))),
        }
    }

    /// The file's format.
    ///
    /// Only a PDF takes annotations. For any other kind `annotations` is
    /// empty, `hit_tester` hits nothing, `may_annotate` is false,
    /// `encryption` is `None`, `edit_error` is `Some(EditError::Unsupported)`
    /// (a case libfeuillet's own `EditError` gains, beside hayro-edit's), and
    /// `set_layer` and `save` return that error, except that an empty
    /// `set_layer` succeeds and changes nothing.
    pub fn format(&self) -> Format {
        Format::Pdf
    }

    /// The table of contents. Empty for a PDF for now: hosts still read a
    /// PDF's own outline themselves.
    pub fn outline(&self) -> Vec<OutlineEntry> {
        Vec::new()
    }

    /// A page's links. Empty for a PDF for now, as for [`Document::outline`].
    pub fn links(&self, _page: usize) -> Vec<Link> {
        Vec::new()
    }

    /// The location of what is shown `y` points down a page, to find again
    /// with [`Document::resolve`] in this document or one
    /// [relaid](Document::relaid) from it.
    pub fn locate(&self, page: usize, y: f64) -> Location {
        Location::on_page(page, y, self.page_size(page).height)
    }

    /// Where a location is now: its page and a point on it.
    pub fn resolve(&self, location: Location) -> Destination {
        if self.page_count() == 0 {
            return Destination {
                page: 0,
                point: None,
            };
        }
        location.page_position(self.page_count(), |page| self.page_size(page))
    }

    /// The options an EPUB or Markdown document's pages were laid out with,
    /// or `None` for a document whose pages are the file's own.
    pub fn layout(&self) -> Option<LayoutOptions> {
        None
    }

    /// The same EPUB or Markdown document on other pages, sharing what was
    /// parsed. `None` exactly when [`Document::layout`] is. The new document
    /// is independent of this one, which stays as it is.
    pub fn relaid(&self, _options: &LayoutOptions) -> Option<Self> {
        None
    }

    /// Where a location in this document is in `onto`, a later version of
    /// the same file opened afresh. For Markdown this follows the edit
    /// ([`Location::carried`] over the two files' bytes); for every other
    /// kind, and between documents of different kinds, the location is
    /// returned unchanged.
    pub fn carry(&self, location: Location, _onto: &Self) -> Location {
        location
    }
}

/// Opens a format that isn't PDF as a [`Source`]. [`Document::open`] holds
/// and draws the result once a document is no longer only a PDF.
#[allow(dead_code)]
pub(crate) fn source(
    format: Format,
    bytes: Arc<[u8]>,
    options: &OpenOptions<'_>,
) -> Result<Arc<dyn Source>, OpenError> {
    let _ = (&bytes, options);
    match format {
        #[cfg(feature = "djvu")]
        Format::Djvu => crate::djvu::open(bytes),
        #[cfg(feature = "epub")]
        Format::Epub => Ok(feuillet_flow::layout(
            Arc::new(feuillet_epub::Epub::open(bytes)?),
            &options.layout,
            options.fonts,
        )),
        #[cfg(feature = "markdown")]
        Format::Markdown => Ok(feuillet_flow::layout(
            Arc::new(feuillet_markdown::Markdown::parse(
                &bytes,
                options.resources,
            )),
            &options.layout,
            options.fonts,
        )),
        format => Err(OpenError::Unsupported(format!("{format:?} isn't built in"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_a_pdf_by_detection_and_refuses_what_it_cannot_read() {
        let pdf = std::fs::read("tests/no_annotating.pdf").unwrap();
        let document = Document::open(pdf, &OpenOptions::default()).unwrap();
        assert_eq!(document.format(), Format::Pdf);
        assert!(document.layout().is_none());
        let location = document.locate(0, document.page_size(0).height / 2.);
        assert_eq!((location.section, location.offset), (0, 32768));
        assert_eq!(document.resolve(location).page, 0);
        assert_eq!(document.carry(location, &document), location);

        let locked = std::fs::read("tests/locked.pdf").unwrap();
        assert_eq!(
            Document::open(locked, &OpenOptions::default()).err(),
            Some(OpenError::Password)
        );
        assert!(matches!(
            Document::open(b"# Notes\n".to_vec(), &OpenOptions::default()).err(),
            Some(OpenError::Unsupported(_))
        ));
        let named = OpenOptions {
            format: Some(Format::Markdown),
            ..Default::default()
        };
        assert!(matches!(
            Document::open(b"# Notes\n".to_vec(), &named).err(),
            Some(OpenError::Unsupported(_))
        ));
    }
}
