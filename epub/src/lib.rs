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
//! - **Fonts.** `@font-face` sources inside the book, in its stylesheets
//!   and in content documents' `<style>` elements, become
//!   [`Content::fonts`], after undoing obfuscation and WOFF or WOFF2. Fonts
//!   the book embeds without an `@font-face` follow under the family name
//!   inside them, which is how such books' styles name them.
//! - **Links.** An `href` to a spine item is
//!   [`Target::Internal`](tree::Target::Internal) with that item's section
//!   index and the fragment as `id`. One with a scheme is `External`. One to
//!   a file in the book that isn't in the spine is no link.
//! - **Contents.** The EPUB 3 navigation document's `toc`, else the EPUB 2
//!   NCX, as [`Content::contents`]. The navigation document is laid out as
//!   a section only if the spine lists it.
//! - **Images.** [`Image::source`](tree::Image::source) is the file's path
//!   in the archive, which [`Content::resource`] reads on demand.

mod build;
mod cascade;
mod css;
mod dom;
mod fixed;
mod fonts;
mod path;

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::{Arc, Mutex, OnceLock};

use feuillet_flow::tree::{Section, Target};
use feuillet_flow::{Content, FontFace, Heading};
use feuillet_page::{Format, OpenError};

use fixed::FixedPage;
use fonts::Obfuscation;

/// An opened book. Keeps the archive's bytes and reads from them on demand.
pub struct Epub {
    archive: rbook::Epub,
    /// The same archive, for reading the start of an entry without
    /// inflating all of it.
    zip: zip::ZipArchive<Cursor<ArcBytes>>,
    title: Option<String>,
    book: Book,
    contents: Vec<Heading>,
    fonts: OnceLock<Vec<FontFace>>,
}

/// What the tree builder needs to know about the book.
pub(crate) struct Book {
    /// Each section's document path in the archive (no leading `/`).
    sections: Vec<SectionItem>,
    /// Section index by document path.
    by_path: HashMap<String, u32>,
    /// Media type by path, for every manifest item.
    media: HashMap<String, String>,
    language: Option<Arc<str>>,
    obfuscated: HashMap<String, Obfuscation>,
    /// The unique identifier, the IDPF obfuscation key.
    identifier: String,
    /// The `urn:uuid:` identifier, the Adobe obfuscation key.
    uuid: String,
    /// Stylesheets read so far, by path.
    sheets: Mutex<HashMap<String, Option<Arc<str>>>>,
}

struct SectionItem {
    path: String,
    fixed: Option<FixedPage>,
}

const IDPF: &str = "http://www.idpf.org/2008/embedding";
const ADOBE: &str = "http://ns.adobe.com/pdf/enc#RC";

impl Epub {
    /// Opens a book: reads the container, the package and the navigation,
    /// and checks protection and layout. Content documents are parsed later,
    /// in [`Content::section`]. A file that isn't a zip archive or has no
    /// readable package is [`OpenError::Damaged`].
    pub fn open(bytes: Arc<[u8]>) -> Result<Self, OpenError> {
        // Protection first: a protected book's navigation may be encrypted,
        // which rbook would report as damage.
        let mut zip = zip::ZipArchive::new(Cursor::new(ArcBytes(bytes.clone())))
            .map_err(|e| OpenError::Damaged(e.to_string()))?;
        if zip.index_for_name("META-INF/rights.xml").is_some()
            || zip.index_for_name("META-INF/sinf.xml").is_some()
        {
            return Err(OpenError::Protected);
        }
        let mut obfuscated = HashMap::new();
        if let Ok(mut file) = zip.by_name("META-INF/encryption.xml") {
            let mut xml = Vec::new();
            std::io::Read::read_to_end(&mut file, &mut xml)
                .map_err(|e| OpenError::Damaged(e.to_string()))?;
            for (uri, algorithm) in fonts::encryption_entries(&xml) {
                let kind = match algorithm.as_str() {
                    IDPF => Obfuscation::Idpf,
                    ADOBE => Obfuscation::Adobe,
                    _ => return Err(OpenError::Protected),
                };
                obfuscated.insert(path::normalize("", &path::percent_decode(&uri)), kind);
            }
        }

        // A book whose navigation is unreadable still opens, without an
        // outline.
        let archive = rbook::Epub::read(Cursor::new(ArcBytes(bytes.clone())))
            .or_else(|error| {
                rbook::Epub::options()
                    .skip_toc(true)
                    .read(Cursor::new(ArcBytes(bytes)))
                    .map_err(|_| error)
            })
            .map_err(|e| OpenError::Damaged(e.to_string()))?;
        let read = |path: &str| archive.read_resource_bytes(format!("/{path}")).ok();

        let metadata = archive.metadata();
        let title = metadata.title().map(|t| t.value().trim().to_string());
        let language = metadata
            .language()
            .map(|l| l.value().trim())
            .filter(|l| !l.is_empty())
            .map(Arc::<str>::from);
        let identifier = metadata
            .identifier()
            .map(|i| i.value().to_string())
            .unwrap_or_default();
        let uuid = std::iter::once(identifier.clone())
            .chain(metadata.identifiers().map(|i| i.value().to_string()))
            .find(|i| i.trim().to_ascii_lowercase().starts_with("urn:uuid:"))
            .unwrap_or_default();
        let book_fixed = metadata
            .by_property("rendition:layout")
            .any(|m| m.value().trim() == "pre-paginated");

        let mut media = HashMap::new();
        for item in archive.manifest().iter() {
            media.insert(
                path::archive_path(item.href().as_str()),
                item.media_type().to_ascii_lowercase(),
            );
        }

        let mut linear = Vec::new();
        let mut nonlinear = Vec::new();
        for entry in archive.spine().iter() {
            let Some(item) = entry.manifest_entry() else {
                continue;
            };
            let kind = item.media_type().to_ascii_lowercase();
            if !matches!(
                kind.as_str(),
                "application/xhtml+xml" | "text/html" | "image/svg+xml" | "application/xml"
            ) {
                continue;
            }
            let path = path::archive_path(item.href().as_str());
            if !archive.contains_resource(format!("/{path}").as_str()) {
                continue;
            }
            let properties = entry.properties();
            let fixed = if properties.has_property("rendition:layout-pre-paginated") {
                true
            } else if properties.has_property("rendition:layout-reflowable") {
                false
            } else {
                book_fixed
            };
            let target = if entry.is_linear() {
                &mut linear
            } else {
                &mut nonlinear
            };
            target.push((path, fixed));
        }
        linear.extend(nonlinear);

        let mut book = Book {
            sections: Vec::new(),
            by_path: HashMap::new(),
            media,
            language,
            obfuscated,
            identifier,
            uuid,
            sheets: Mutex::new(HashMap::new()),
        };
        let viewport = metadata
            .by_property("rendition:viewport")
            .next()
            .and_then(|m| fixed::viewport(m.value()));
        for (path, fixed) in linear {
            if book.by_path.contains_key(&path) {
                continue;
            }
            let fixed = if fixed {
                let bytes = read(&path).ok_or(OpenError::FixedLayout)?;
                let page = fixed::page(&book, &path, &bytes, viewport, |p| read(p))
                    .ok_or(OpenError::FixedLayout)?;
                Some(page)
            } else {
                None
            };
            book.by_path
                .insert(path.clone(), book.sections.len() as u32);
            book.sections.push(SectionItem { path, fixed });
        }

        let contents = archive
            .toc()
            .contents()
            .map(|root| headings(&book, root.iter()))
            .unwrap_or_default();

        Ok(Self {
            archive,
            zip,
            title: title.filter(|t| !t.is_empty()),
            book,
            contents,
            fonts: OnceLock::new(),
        })
    }

    /// The package's first `dc:title`, if it has one.
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    fn read(&self, path: &str) -> Option<Vec<u8>> {
        self.archive.read_resource_bytes(format!("/{path}")).ok()
    }

    /// The first `len` bytes of an entry (all of it if shorter), inflating
    /// no more than that.
    fn read_prefix(&self, path: &str, len: usize) -> Option<Vec<u8>> {
        let mut zip = self.zip.clone();
        let Ok(entry) = zip.by_name(path) else {
            // Names the archive spells differently: read it as rbook does.
            return self.read(path);
        };
        let mut out = Vec::with_capacity(len.min(entry.size() as usize));
        std::io::Read::read_to_end(&mut std::io::Read::take(entry, len as u64), &mut out).ok()?;
        Some(out)
    }

    /// The stylesheets that apply to a document, in cascade order with
    /// imports expanded.
    fn stylesheets(&self, dom: &dom::Dom, doc: &str) -> Vec<String> {
        let mut out = Vec::new();
        for id in dom.descendants(dom::Dom::ROOT) {
            let Some(e) = dom.element(id) else { continue };
            match e.local() {
                "link" => {
                    let rel = e.attr("rel").unwrap_or("").to_ascii_lowercase();
                    let rel: Vec<&str> = rel.split_ascii_whitespace().collect();
                    if !rel.contains(&"stylesheet") || rel.contains(&"alternate") {
                        continue;
                    }
                    if !css::media_applies(e.attr("media").unwrap_or("")) {
                        continue;
                    }
                    if let Some(href) = e.attr("href")
                        && let Some((path, _)) = path::resolve(doc, href)
                    {
                        self.import(&path, 0, &mut out);
                    }
                }
                "style" if e.is_html() && css::media_applies(e.attr("media").unwrap_or("")) => {
                    self.expand(dom.text_content(id), doc, 0, &mut out);
                }
                _ => {}
            }
        }
        out
    }

    fn import(&self, path: &str, depth: u32, out: &mut Vec<String>) {
        if depth > 4 {
            return;
        }
        if let Some(text) = self.book.stylesheet(path, |p| self.read(p)) {
            self.expand(text.to_string(), path, depth, out);
        }
    }

    fn expand(&self, text: String, base: &str, depth: u32, out: &mut Vec<String>) {
        let mut items = Vec::new();
        css::split(&text, &mut items);
        for item in items {
            if let css::Item::Import(url) = item
                && let Some((path, _)) = path::resolve(base, &url)
            {
                self.import(&path, depth + 1, out);
            }
        }
        out.push(text);
    }
    /// The `@font-face` fonts of the book's stylesheets and of the content
    /// documents' `<style>` elements, then the book's other fonts under the
    /// family names inside them, which is how styles name fonts a book
    /// embeds without `@font-face`.
    fn load_fonts(&self) -> Vec<FontFace> {
        let mut sheets: Vec<(String, String)> = Vec::new();
        let mut css_paths: Vec<&String> = self
            .book
            .media
            .iter()
            .filter(|(_, kind)| kind.as_str() == "text/css")
            .map(|(path, _)| path)
            .collect();
        css_paths.sort();
        for path in css_paths {
            if let Some(text) = self.book.stylesheet(path, |p| self.read(p)) {
                sheets.push((path.clone(), text.to_string()));
            }
        }
        for item in &self.book.sections {
            if item.fixed.is_some() {
                continue;
            }
            let Some(bytes) = self.read(&item.path) else {
                continue;
            };
            if !bytes
                .windows(9)
                .any(|w| w.eq_ignore_ascii_case(b"font-face"))
            {
                continue;
            }
            let (text, base) = dom::decode(&bytes);
            let dom = dom::parse(&text, base);
            for id in dom.descendants(dom::Dom::ROOT) {
                if dom.element(id).is_some_and(|e| e.local() == "style") {
                    sheets.push((item.path.clone(), dom.text_content(id)));
                }
            }
        }

        let mut faces = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut used = std::collections::HashSet::new();
        for (base, text) in &sheets {
            let mut items = Vec::new();
            css::split(text, &mut items);
            for item in items {
                let css::Item::FontFace(body) = item else {
                    continue;
                };
                let Some((face, path)) = fonts::face(&self.book, base, body, |p| self.read(p))
                else {
                    continue;
                };
                used.insert(path.clone());
                if seen.insert((face.family.clone(), face.weight, face.italic, path)) {
                    faces.push(face);
                }
            }
        }

        let mut others: Vec<&String> = self
            .book
            .media
            .iter()
            .filter(|(path, kind)| !used.contains(*path) && fonts::is_font(path, kind))
            .map(|(path, _)| path)
            .collect();
        others.sort();
        for path in others {
            if let Some(face) = self
                .read(path)
                .and_then(|data| fonts::named(&self.book, path, data))
            {
                faces.push(face);
            }
        }
        faces
    }
}

impl Book {
    fn stylesheet(&self, path: &str, read: impl Fn(&str) -> Option<Vec<u8>>) -> Option<Arc<str>> {
        let mut sheets = self.sheets.lock().unwrap_or_else(|e| e.into_inner());
        sheets
            .entry(path.to_string())
            .or_insert_with(|| {
                read(path).map(|bytes| Arc::from(dom::decode(&bytes).0.into_owned()))
            })
            .clone()
    }

    /// Where an `href` in the document at `base` leads, if anywhere.
    pub(crate) fn link(&self, base: &str, href: &str) -> Option<Target> {
        let href = href.trim();
        if let Some(scheme) = path::scheme(href) {
            let scheme = scheme.to_ascii_lowercase();
            return matches!(scheme.as_str(), "http" | "https" | "mailto")
                .then(|| Target::External(href.into()));
        }
        let (path, fragment) = path::resolve(base, href)?;
        let section = *self.by_path.get(&path)?;
        Some(Target::Internal {
            section,
            id: fragment.filter(|f| !f.is_empty()).map(Into::into),
        })
    }

    /// The resource key of an image the document at `base` shows, if it is
    /// one this tree can show (not SVG).
    pub(crate) fn image_source(&self, base: &str, src: &str) -> Option<Arc<str>> {
        let src = src.trim();
        if let Some(data) = src.strip_prefix("data:") {
            let kind = data
                .split([';', ','])
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            return (kind.starts_with("image/") && !kind.contains("svg")).then(|| src.into());
        }
        if path::scheme(src).is_some() {
            return None;
        }
        let (path, _) = path::resolve(base, src)?;
        let raster = match self.media.get(&path) {
            Some(kind) => matches!(
                kind.as_str(),
                "image/jpeg" | "image/jpg" | "image/png" | "image/gif" | "image/webp"
            ),
            None => {
                let lower = path.to_ascii_lowercase();
                [".jpg", ".jpeg", ".png", ".gif", ".webp"]
                    .iter()
                    .any(|ext| lower.ends_with(ext))
            }
        };
        raster.then(|| path.into())
    }
}

fn headings<'a>(
    book: &Book,
    entries: impl Iterator<Item = rbook::epub::toc::EpubTocEntry<'a>>,
) -> Vec<Heading> {
    entries
        .filter_map(|entry| {
            let children = headings(book, entry.iter());
            let title = entry
                .label()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let target = entry.href().and_then(|href| {
                let href = href.as_str();
                let (path, fragment) = match href.split_once('#') {
                    Some((p, f)) => (p, Some(f)),
                    None => (href, None),
                };
                let section = *book.by_path.get(&path::archive_path(path))?;
                Some(Target::Internal {
                    section,
                    id: fragment
                        .map(path::percent_decode)
                        .filter(|f| !f.is_empty())
                        .map(Into::into),
                })
            });
            if title.is_empty() && children.is_empty() {
                return None;
            }
            Some(Heading {
                title,
                target,
                children,
            })
        })
        .collect()
}

impl Content for Epub {
    fn format(&self) -> Format {
        Format::Epub
    }

    fn section_count(&self) -> usize {
        self.book.sections.len().max(1)
    }

    fn section(&self, index: usize) -> Arc<Section> {
        let Some(item) = self.book.sections.get(index) else {
            return Arc::default();
        };
        if let Some(page) = &item.fixed {
            return Arc::new(page.section());
        }
        let Some(bytes) = self.read(&item.path) else {
            return Arc::default();
        };
        let (text, base) = dom::decode(&bytes);
        let dom = dom::parse(&text, base);
        let sheets = self.stylesheets(&dom, &item.path);
        let cascade = cascade::Cascade::new(&sheets);
        Arc::new(Section {
            nodes: build::Builder::new(&dom, &cascade, &self.book, &item.path).build(),
            page: None,
        })
    }

    fn resource(&self, source: &str) -> Option<Arc<[u8]>> {
        if let Some(data) = source.strip_prefix("data:") {
            return path::data_uri(data).map(Into::into);
        }
        self.read(source).map(Into::into)
    }

    fn resource_prefix(&self, source: &str, len: usize) -> Option<Arc<[u8]>> {
        if source.starts_with("data:") {
            return self.resource(source);
        }
        self.read_prefix(source, len).map(Into::into)
    }

    fn fonts(&self) -> Vec<FontFace> {
        self.fonts.get_or_init(|| self.load_fonts()).clone()
    }

    fn contents(&self) -> Vec<Heading> {
        self.contents.clone()
    }
}

/// Lets rbook read the shared bytes without copying them.
#[derive(Clone)]
struct ArcBytes(Arc<[u8]>);

impl AsRef<[u8]> for ArcBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

#[cfg(test)]
mod tests;
