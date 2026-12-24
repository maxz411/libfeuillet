//! Opening a document of any format, and what every format answers.
//!
//! A [`Document`] is a PDF read through hayro, or the [`Source`] of another
//! format.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use feuillet_page::peniko::FontData;
use feuillet_page::{
    Destination, Format, LayoutOptions, Link, Location, OpenError, OutlineEntry, Resources, Source,
};

use crate::document::Content;
use crate::laid::Laid;
use crate::theme::Theme;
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
    /// one text face; a native host needn't pass any with `system-fonts`. A
    /// book left with no face to set its text in is
    /// [`OpenError::Unsupported`].
    pub fonts: &'a [FontData],
}

impl Document {
    /// Opens a file of any format this build includes.
    ///
    /// A file whose format is neither named nor detected is tried as a PDF,
    /// as [`Document::new`] does, and is [`OpenError::Unsupported`] if it
    /// isn't one.
    pub fn open(data: Vec<u8>, options: &OpenOptions<'_>) -> Result<Self, OpenError> {
        match FileKind::of(&data, options)? {
            FileKind::Pdf { detected } => Self::open_pdf(data, options.password, detected),
            FileKind::Laid(format) => Self::open_laid(format, data.into(), options),
        }
    }

    pub(crate) fn open_pdf(
        data: Vec<u8>,
        password: &str,
        detected: bool,
    ) -> Result<Self, OpenError> {
        Self::new_with_password(data, password).map_err(|error| match error {
            LoadPdfError::Decryption(DecryptionError::PasswordProtected) => OpenError::Password,
            _ if !detected => OpenError::Unsupported("unrecognised format".into()),
            other => OpenError::Damaged(other.to_string()),
        })
    }

    pub(crate) fn open_laid(
        format: Format,
        bytes: Arc<[u8]>,
        options: &OpenOptions<'_>,
    ) -> Result<Self, OpenError> {
        let source = source(format, bytes.clone(), options)?;
        Ok(Self::from_source(source, bytes))
    }

    /// A document of pages from any [`Source`], such as a format libfeuillet
    /// doesn't read itself. `bytes` is the file it was opened from, which
    /// [`Document::carry`] compares for Markdown.
    pub fn from_source(source: Arc<dyn Source>, bytes: Arc<[u8]>) -> Self {
        Self::from_laid(Laid::new(source, bytes, Arc::default(), None))
    }

    /// The file's format.
    ///
    /// Only a PDF takes annotations. For any other kind `annotations` is
    /// empty, `hit_tester` hits nothing, `may_annotate` is false,
    /// `encryption` is `None`, `edit_error` is `Some(EditError::Unsupported)`,
    /// and `set_layer` and `save` return that error, except that an empty
    /// `set_layer` succeeds and changes nothing.
    pub fn format(&self) -> Format {
        match &self.content {
            Content::Pdf(_) => Format::Pdf,
            Content::Laid(laid) => laid.source.format(),
        }
    }

    /// The table of contents, top level first. A PDF's is its outline, as the
    /// opened file has it.
    pub fn outline(&self) -> Vec<OutlineEntry> {
        match &self.content {
            Content::Pdf(pdf) => pdf.navigator().outline(),
            Content::Laid(laid) => laid.source.outline(),
        }
    }

    /// A page's links, later ones on top where they overlap. An invalid page
    /// has none.
    pub fn links(&self, page: usize) -> Vec<Link> {
        if page >= self.page_count() {
            return Vec::new();
        }
        match &self.content {
            Content::Pdf(pdf) => pdf.navigator().links(page),
            Content::Laid(laid) => laid.source.links(page),
        }
    }

    /// The location of what is shown `y` points down a page, to find again
    /// with [`Document::resolve`] in this document or one
    /// [relaid](Document::relaid) from it. An invalid page is the last one.
    pub fn locate(&self, page: usize, y: f64) -> Location {
        let page = page.min(self.page_count().saturating_sub(1));
        match &self.content {
            Content::Laid(laid) => laid.source.locate(page, y),
            Content::Pdf(_) => Location::on_page(page, y, self.page_size(page).height),
        }
    }

    /// Where a location is now: its page and a point on it.
    pub fn resolve(&self, location: Location) -> Destination {
        match &self.content {
            Content::Laid(laid) => laid.source.resolve(location),
            Content::Pdf(_) if self.page_count() == 0 => Destination {
                page: 0,
                point: None,
            },
            Content::Pdf(_) => {
                location.page_position(self.page_count(), |page| self.page_size(page))
            }
        }
    }

    pub(crate) fn is_continuous(&self) -> bool {
        self.layout().is_some_and(|layout| layout.continuous)
    }

    /// The options an EPUB or Markdown document's pages were laid out with,
    /// or `None` for a document whose pages are the file's own.
    pub fn layout(&self) -> Option<LayoutOptions> {
        match &self.content {
            Content::Pdf(_) => None,
            Content::Laid(laid) => laid.source.layout(),
        }
    }

    /// The colors an EPUB or Markdown document is drawn in, or `None` for
    /// black on white with the document's own colors.
    pub fn theme(&self) -> Option<Theme> {
        match &self.content {
            Content::Pdf(_) => None,
            Content::Laid(laid) => laid.theme,
        }
    }

    /// The same EPUB or Markdown document drawn in other colors, on the same
    /// pages: nothing is laid out again. Documents
    /// [relaid](Document::relaid) from it have them too. `None` exactly when
    /// [`Document::layout`] is. This document stays as it is.
    pub fn themed(&self, theme: Option<Theme>) -> Option<Self> {
        self.layout()?;
        let Content::Laid(laid) = &self.content else {
            return None;
        };
        Some(Self::from_laid(Laid::new(
            laid.source.clone(),
            laid.bytes.clone(),
            laid.shared.clone(),
            theme,
        )))
    }

    /// The same EPUB or Markdown document on other pages, sharing what was
    /// parsed. `None` exactly when [`Document::layout`] is. The new document
    /// is independent of this one, which stays as it is.
    pub fn relaid(&self, options: &LayoutOptions) -> Option<Self> {
        self.relaid_unless(options, &AtomicBool::new(false))
    }

    /// As [`Document::relaid`], but gives up with `None` once `stop` is set.
    pub(crate) fn relaid_unless(&self, options: &LayoutOptions, stop: &AtomicBool) -> Option<Self> {
        let Content::Laid(laid) = &self.content else {
            return None;
        };
        let source = laid.source.relaid_unless(&options.normalized(), stop)?;
        Some(Self::from_laid(Laid::new(
            source,
            laid.bytes.clone(),
            laid.shared.clone(),
            laid.theme,
        )))
    }

    /// As [`Document::relaid`], but only the text around `near`: at least
    /// `above` points of its section before it and `below` points from it on,
    /// into the next sections. The rest has no pages, and there is no table
    /// of contents. Fast enough to follow a changing text size.
    pub fn relaid_near(
        &self,
        options: &LayoutOptions,
        near: Location,
        above: f64,
        below: f64,
    ) -> Option<Self> {
        let Content::Laid(laid) = &self.content else {
            return None;
        };
        let source = laid
            .source
            .relaid_near(&options.normalized(), near, above, below)?;
        Some(Self::from_laid(Laid::new(
            source,
            laid.bytes.clone(),
            laid.shared.clone(),
            laid.theme,
        )))
    }

    /// Where a location in this document is in `onto`, a later version of
    /// the same file opened afresh. For Markdown this follows the edit
    /// ([`Location::carried`] over the two files' bytes); for every other
    /// kind, and between documents of different kinds, the location is
    /// returned unchanged.
    pub fn carry(&self, location: Location, onto: &Self) -> Location {
        match (&self.content, &onto.content) {
            (Content::Laid(from), Content::Laid(to))
                if from.source.format() == Format::Markdown
                    && to.source.format() == Format::Markdown =>
            {
                location.carried(&from.bytes, &to.bytes)
            }
            _ => location,
        }
    }
}

/// Opens a format that isn't PDF as a [`Source`].
/// What [`Document::open`] reads a file as.
pub(crate) enum FileKind {
    /// A PDF, `detected` from its header or named, or tried as one.
    Pdf { detected: bool },
    /// Another format this build includes.
    Laid(Format),
}

impl FileKind {
    /// Refuses a format this build doesn't include.
    pub(crate) fn of(data: &[u8], options: &OpenOptions<'_>) -> Result<Self, OpenError> {
        const BUILT_IN: &[Format] = &[
            #[cfg(feature = "djvu")]
            Format::Djvu,
            #[cfg(feature = "epub")]
            Format::Epub,
            #[cfg(feature = "markdown")]
            Format::Markdown,
        ];
        match options.format.or_else(|| Format::detect(data)) {
            None => Ok(Self::Pdf { detected: false }),
            Some(Format::Pdf) => Ok(Self::Pdf { detected: true }),
            Some(format) if BUILT_IN.contains(&format) => Ok(Self::Laid(format)),
            Some(format) => Err(OpenError::Unsupported(format!("{format:?} isn't built in"))),
        }
    }
}

fn source(
    format: Format,
    bytes: Arc<[u8]>,
    options: &OpenOptions<'_>,
) -> Result<Arc<dyn Source>, OpenError> {
    let _ = (&bytes, options);
    match format {
        #[cfg(feature = "djvu")]
        Format::Djvu => crate::djvu::open(bytes),
        #[cfg(feature = "epub")]
        Format::Epub => feuillet_flow::layout(
            Arc::new(feuillet_epub::Epub::open(bytes)?),
            &options.layout,
            options.fonts,
        ),
        #[cfg(feature = "markdown")]
        Format::Markdown => feuillet_flow::layout(
            Arc::new(feuillet_markdown::Markdown::parse(
                &bytes,
                options.resources,
            )),
            &options.layout,
            options.fonts,
        ),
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
        #[cfg(not(feature = "markdown"))]
        {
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
}
