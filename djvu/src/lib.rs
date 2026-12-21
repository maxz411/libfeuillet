//! Pure-Rust DjVu v3 decoder (`feuillet-djvu`).
//!
//! # Supported features
//! - IFF85 `AT&TFORM` containers: single-page (`FORM:DJVU`), bundled multi-page (`FORM:DJVM`
//!   with `DIRM`), and shared components (`FORM:DJVI` referenced via `INCL`).
//! - Codecs: Z'-Coder (ZP-Coder), BZZ, JB2 (`Sjbz` and shared `Djbz` dictionaries),
//!   IW44 wavelets (`BG44`, `FG44`, `TH44`, progressive multi-chunk color & grayscale),
//!   and `FGbz` foreground palettes.
//! - Three-layer MRC compositing at any subsample reduction `1..=12` and sub-region,
//!   reconstructing IW44 planes at reduced wavelet resolution when zoomed out.
//! - Page metadata (`INFO`: dimensions, dpi, gamma, rotation), hidden text (`TXTa`/`TXTz`),
//!   document outline (`NAVM`), and maparea hyperlinks/annotations (`ANTa`/`ANTz`).
//!
//! # Out of scope
//! - Indirect (multi-file) DjVu documents return [`Error::UnsupportedIndirectDocument`].
//! - Legacy alternative layer codecs (`Smmr`, `BGjp`, `FGjp`) return [`Error::UnsupportedFormat`].

mod anno;
mod bzz;
mod compose;
mod error;
mod fgbz;
mod iff;
mod iw44;
mod jb2;
mod navm;
mod text;
mod zp;

#[cfg(any(test, feature = "fixtures"))]
pub mod fixtures;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, OnceLock};

pub use anno::{Link, LinkArea, PageAnnotations};
pub use compose::{FgLayer, PageLayers, RenderRegion, RgbaImage, reduced_size, render_region};
pub use error::{Error, Result};
pub use fgbz::FgPalette;
pub use iff::{PageInfo, Rotation};
pub use iw44::Iw44Image;
pub use jb2::{Jb2Dictionary, Jb2Mask};
pub use navm::OutlineItem;
pub use text::{PageText, Rect, TextSpan, TextZone, TextZoneKind};

use iff::{ChunkIter, ComponentKind, parse_dirm, parse_form_at, parse_info, parse_root_form};
use jb2::Jb2Limits;

/// Configurable resource limits protecting against hostile or malformed DjVu inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Maximum raw pixels (`width * height`) allowed for a single page or IW44 layer.
    pub max_page_pixels: u64,
    /// Maximum uncompressed bytes allowed from a single BZZ stream.
    pub max_bzz_output: usize,
    /// Maximum number of symbols allowed in a JB2 dictionary/page library.
    pub max_jb2_symbols: usize,
    /// Maximum number of blits allowed on a single JB2 page.
    pub max_jb2_blits: usize,
    /// Maximum recursive `INCL` indirection depth.
    pub max_incl_depth: usize,
    /// Maximum number of entries in a `NAVM` outline.
    pub max_outline_entries: usize,
    /// Maximum number of zones in a `TXTa`/`TXTz` tree.
    pub max_text_zones: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_page_pixels: 256_000_000, // 16,000 x 16,000
            max_bzz_output: 64 * 1024 * 1024,
            max_jb2_symbols: 1_000_000,
            max_jb2_blits: 2_000_000,
            max_incl_depth: 16,
            max_outline_entries: 65_535,
            max_text_zones: 1_000_000,
        }
    }
}

struct PageEntry {
    id: Option<String>,
    name: Option<String>,
    title: Option<String>,
    info: PageInfo,
    /// Where the payload of this page's `FORM:DJVU` (after the 4-byte `DJVU` form ID) is in
    /// the document's bytes.
    form_data: Range<usize>,
}

struct SharedComponent {
    form_data: Range<usize>,
    /// Lazily decoded shared `Djbz` dictionary (resolved at most once per document).
    dict_cache: OnceLock<Result<Option<Arc<Jb2Dictionary>>>>,
}

/// An opened DjVu document, holding its bytes.
///
/// Opening parses only the `DIRM` directory and each page's 10-byte `INFO` chunk;
/// no pixel or text streams are decoded until requested. `Document` is `Send + Sync`
/// with no global state.
pub struct Document {
    data: Arc<[u8]>,
    limits: Limits,
    pages: Vec<PageEntry>,
    shared: Vec<SharedComponent>,
    shared_by_id: HashMap<String, usize>,
    page_by_id: HashMap<String, usize>,
    navm_chunk: Option<Range<usize>>,
    shared_anno_indices: Vec<usize>,
}

// Compile-time assertion that `Document`, `Page`, and all layer types are `Send + Sync`.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Document>();
    assert_send_sync::<Page<'static>>();
    assert_send_sync::<PageLayers>();
    assert_send_sync::<Jb2Mask>();
    assert_send_sync::<Jb2Dictionary>();
    assert_send_sync::<Iw44Image>();
    assert_send_sync::<FgLayer>();
};

impl Document {
    /// Opens a DjVu document from bytes using [`Limits::default()`].
    ///
    /// Parses only the document directory (`DIRM`) and each page's `INFO` chunk.
    pub fn open(data: impl Into<Arc<[u8]>>) -> Result<Self> {
        Self::open_with_limits(data, Limits::default())
    }

    /// Opens a DjVu document from bytes with custom resource [`Limits`].
    pub fn open_with_limits(data: impl Into<Arc<[u8]>>, limits: Limits) -> Result<Self> {
        let data: Arc<[u8]> = data.into();
        let (form_type, body) = parse_root_form(&data)?;
        let form_data = range_in(&data, body);
        match &form_type {
            b"DJVU" => {
                let info = extract_page_info(body, limits.max_page_pixels)?;
                Ok(Self {
                    data,
                    limits,
                    pages: vec![PageEntry {
                        id: None,
                        name: None,
                        title: None,
                        info,
                        form_data: form_data.clone(),
                    }],
                    shared: Vec::new(),
                    shared_by_id: HashMap::new(),
                    page_by_id: HashMap::new(),
                    navm_chunk: None,
                    shared_anno_indices: Vec::new(),
                })
            }
            b"DJVM" => Self::open_djvm(data, limits),
            b"PM44" | b"BM44" => {
                // Standalone IW44 photo/grayscale image (single page without INFO).
                let info = extract_iw44_standalone_info(body, limits.max_page_pixels)?;
                Ok(Self {
                    data,
                    limits,
                    pages: vec![PageEntry {
                        id: None,
                        name: None,
                        title: None,
                        info,
                        form_data: form_data.clone(),
                    }],
                    shared: Vec::new(),
                    shared_by_id: HashMap::new(),
                    page_by_id: HashMap::new(),
                    navm_chunk: None,
                    shared_anno_indices: Vec::new(),
                })
            }
            other => Err(Error::UnsupportedFormat(format!(
                "unsupported root FORM type {:?}",
                String::from_utf8_lossy(other)
            ))),
        }
    }

    fn open_djvm(data: Arc<[u8]>, limits: Limits) -> Result<Self> {
        let file = &data[..];
        let (_, djvm_body) = parse_root_form(file)?;
        let mut iter = ChunkIter::new(djvm_body);
        let first = iter
            .next()
            .ok_or_else(|| Error::InvalidDirectory("empty FORM:DJVM".into()))??;
        if &first.id != b"DIRM" {
            return Err(Error::InvalidDirectory(
                "first chunk in FORM:DJVM must be DIRM".into(),
            ));
        }

        let dir_entries = parse_dirm(first.data, limits.max_bzz_output)?;

        // Check for optional NAVM chunk immediately following DIRM (or before component FORMs).
        let mut navm_chunk = None;
        for chunk_res in iter {
            let chunk = chunk_res?;
            if &chunk.id == b"NAVM" {
                navm_chunk = Some(range_in(file, chunk.data));
                break;
            }
            if &chunk.id == b"FORM" {
                break;
            }
        }

        let mut pages = Vec::new();
        let mut shared = Vec::new();
        let mut shared_by_id = HashMap::new();
        let mut page_by_id = HashMap::new();
        let mut shared_anno_indices = Vec::new();

        for entry in dir_entries {
            let (comp_type, comp_body) = parse_form_at(file, entry.offset)?;
            match entry.kind {
                ComponentKind::Page => {
                    if &comp_type != b"DJVU" && &comp_type != b"PM44" && &comp_type != b"BM44" {
                        return Err(Error::InvalidContainer(format!(
                            "page component {:?} has unexpected FORM type {:?}",
                            entry.id,
                            String::from_utf8_lossy(&comp_type)
                        )));
                    }
                    let info = if &comp_type == b"DJVU" {
                        extract_page_info(comp_body, limits.max_page_pixels)?
                    } else {
                        extract_iw44_standalone_info(comp_body, limits.max_page_pixels)?
                    };
                    let page_idx = pages.len();
                    page_by_id.insert(entry.id.clone(), page_idx);
                    if let Some(ref name) = entry.name {
                        page_by_id.entry(name.clone()).or_insert(page_idx);
                    }
                    if let Some(ref title) = entry.title {
                        page_by_id.entry(title.clone()).or_insert(page_idx);
                    }
                    pages.push(PageEntry {
                        id: Some(entry.id),
                        name: entry.name,
                        title: entry.title,
                        info,
                        form_data: range_in(file, comp_body),
                    });
                }
                ComponentKind::Included | ComponentKind::SharedAnno => {
                    let sidx = shared.len();
                    shared_by_id.insert(entry.id.clone(), sidx);
                    if let Some(ref name) = entry.name {
                        shared_by_id.entry(name.clone()).or_insert(sidx);
                    }
                    if entry.kind == ComponentKind::SharedAnno {
                        shared_anno_indices.push(sidx);
                    }
                    shared.push(SharedComponent {
                        form_data: range_in(file, comp_body),
                        dict_cache: OnceLock::new(),
                    });
                }
                ComponentKind::Thumbnails => {
                    // Embedded thumbnails are ignored; pages can be rendered directly at reduction 1..=12.
                }
            }
        }

        Ok(Self {
            data,
            limits,
            pages,
            shared,
            shared_by_id,
            page_by_id,
            navm_chunk,
            shared_anno_indices,
        })
    }

    /// Number of pages in the document.
    #[inline]
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Returns `true` if the document contains zero pages.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }

    /// Returns the `INFO` metadata (dimensions, dpi, gamma, rotation) for page `index`.
    pub fn page_info(&self, index: usize) -> Result<PageInfo> {
        let entry = self.pages.get(index).ok_or(Error::PageOutOfBounds {
            index,
            count: self.pages.len(),
        })?;
        Ok(entry.info)
    }

    /// Returns a lightweight handle to page `index` (0-based).
    pub fn page(&self, index: usize) -> Result<Page<'_>> {
        let entry = self.pages.get(index).ok_or(Error::PageOutOfBounds {
            index,
            count: self.pages.len(),
        })?;
        Ok(Page {
            doc: self,
            index,
            entry,
        })
    }

    /// Parses and returns the document outline (`NAVM`), if present.
    pub fn outline(&self) -> Result<Option<Vec<OutlineItem>>> {
        let Some(navm_data) = self.navm_chunk.clone().map(|range| &self.data[range]) else {
            return Ok(None);
        };
        let items = navm::parse_navm(
            navm_data,
            self.limits.max_bzz_output,
            self.limits.max_outline_entries,
            |url| self.resolve_page_url(url, None),
        )?;
        Ok(Some(items))
    }

    /// Resolves a DjVu internal URL (`#1`, `#+1`, `#-1`, `#p0001.djvu`, `#title`) to a 0-based page index.
    pub(crate) fn resolve_page_url(&self, url: &str, current_page: Option<usize>) -> Option<usize> {
        let target = url.strip_prefix('#')?;
        if target.is_empty() {
            return None;
        }
        if let Some(rest) = target.strip_prefix('+')
            && let (Some(cur), Ok(delta)) = (current_page, rest.parse::<usize>())
        {
            let idx = cur.checked_add(delta)?;
            return (idx < self.pages.len()).then_some(idx);
        }
        if let Some(rest) = target.strip_prefix('-')
            && let (Some(cur), Ok(delta)) = (current_page, rest.parse::<usize>())
        {
            return cur.checked_sub(delta);
        }
        if let Ok(one_based) = target.parse::<usize>()
            && one_based >= 1
            && one_based <= self.pages.len()
        {
            return Some(one_based - 1);
        }
        if let Some(&idx) = self.page_by_id.get(target) {
            return Some(idx);
        }
        // Fallback: match against page titles/ids if not indexed.
        self.pages.iter().position(|p| {
            p.id.as_deref() == Some(target)
                || p.name.as_deref() == Some(target)
                || p.title.as_deref() == Some(target)
        })
    }

    /// Resolves and caches a shared JB2 dictionary (`Djbz`) inside `FORM:DJVI` component `sidx`.
    ///
    /// Resolves child `INCL` references *before* initializing `comp.dict_cache` so that
    /// multi-node cycles (`A -> B -> A`) return `Error::InvalidInclude` instead of deadlocking
    /// `OnceLock`, and concurrent threads can never trigger lock-order inversions.
    fn resolve_shared_dict(
        &self,
        sidx: usize,
        depth: usize,
        visited: &mut Vec<usize>,
    ) -> Result<Option<Arc<Jb2Dictionary>>> {
        if depth > self.limits.max_incl_depth {
            return Err(Error::LimitExceeded("INCL recursion depth"));
        }
        if visited.contains(&sidx) {
            return Err(Error::InvalidInclude(format!(
                "cyclic INCL reference involving shared component {sidx}"
            )));
        }
        let comp = self
            .shared
            .get(sidx)
            .ok_or_else(|| Error::InvalidInclude(format!("missing shared component {sidx}")))?;

        // Fast lock-free path if already decoded and cached.
        if let Some(cached) = comp.dict_cache.get() {
            return cached.clone();
        }

        visited.push(sidx);
        let computed = (|| -> Result<Option<Arc<Jb2Dictionary>>> {
            let mut parent_dict: Option<Arc<Jb2Dictionary>> = None;
            let mut djbz_data: Option<&[u8]> = None;

            for chunk_res in ChunkIter::new(self.form(&comp.form_data)) {
                let chunk = chunk_res?;
                match &chunk.id {
                    b"INCL" => {
                        let inc_id = parse_incl_id(chunk.data);
                        if let Some(&child_sidx) = self.shared_by_id.get(inc_id)
                            && let Some(d) =
                                self.resolve_shared_dict(child_sidx, depth + 1, visited)?
                        {
                            parent_dict = Some(d);
                        }
                    }
                    b"Djbz" => {
                        djbz_data = Some(chunk.data);
                    }
                    _ => {}
                }
            }

            if let Some(raw) = djbz_data {
                let dict = jb2::decode_djbz(raw, parent_dict, self.jb2_limits())?;
                Ok(Some(Arc::new(dict)))
            } else {
                Ok(parent_dict)
            }
        })();
        visited.pop();

        // Store into OnceLock (if another thread raced and succeeded first, reuse its Arc).
        let cached = comp.dict_cache.get_or_init(|| computed);
        cached.clone()
    }

    fn collect_shared_annotations<'b>(
        &'b self,
        sidx: usize,
        depth: usize,
        visited: &mut Vec<usize>,
        out: &mut Vec<(&'b [u8], bool)>,
    ) -> Result<()> {
        if depth > self.limits.max_incl_depth {
            return Err(Error::LimitExceeded("INCL recursion depth"));
        }
        if visited.contains(&sidx) {
            return Err(Error::InvalidInclude(format!(
                "cyclic INCL reference involving shared component {sidx}"
            )));
        }
        let Some(comp) = self.shared.get(sidx) else {
            return Ok(());
        };
        visited.push(sidx);
        let res = (|| -> Result<()> {
            for chunk_res in ChunkIter::new(self.form(&comp.form_data)) {
                let chunk = chunk_res?;
                match &chunk.id {
                    b"INCL" => {
                        let inc_id = parse_incl_id(chunk.data);
                        if let Some(&child_sidx) = self.shared_by_id.get(inc_id) {
                            self.collect_shared_annotations(child_sidx, depth + 1, visited, out)?;
                        }
                    }
                    b"ANTa" => out.push((chunk.data, false)),
                    b"ANTz" => out.push((chunk.data, true)),
                    _ => {}
                }
            }
            Ok(())
        })();
        visited.pop();
        res
    }

    /// The bytes at `range` of the document.
    #[inline]
    fn form(&self, range: &Range<usize>) -> &[u8] {
        &self.data[range.clone()]
    }

    #[inline]
    fn jb2_limits(&self) -> Jb2Limits {
        Jb2Limits {
            max_page_pixels: self.limits.max_page_pixels,
            max_symbols: self.limits.max_jb2_symbols,
            max_blits: self.limits.max_jb2_blits,
        }
    }
}

/// Lightweight handle to a single page in a [`Document`].
pub struct Page<'doc> {
    doc: &'doc Document,
    index: usize,
    entry: &'doc PageEntry,
}

impl<'doc> Page<'doc> {
    #[inline]
    fn form_data(&self) -> &'doc [u8] {
        self.doc.form(&self.entry.form_data)
    }

    /// 0-based page index in the document.
    #[inline]
    pub fn index(&self) -> usize {
        self.index
    }

    /// Page metadata (`INFO`: dimensions, dpi, gamma, rotation).
    #[inline]
    pub fn info(&self) -> PageInfo {
        self.entry.info
    }

    /// Optional component ID of this page from `DIRM`.
    #[inline]
    pub fn id(&self) -> Option<&str> {
        self.entry.id.as_deref()
    }

    /// Optional display title of this page from `DIRM`.
    #[inline]
    pub fn title(&self) -> Option<&str> {
        self.entry.title.as_deref()
    }

    /// The IDs of the page's chunks in file order (`INFO`, `Sjbz`, `BG44`, ...), read from
    /// the chunk headers without decoding anything: enough to tell which layers a page has
    /// and whether it uses a codec this decoder lacks.
    pub fn chunk_ids(&self) -> Result<Vec<[u8; 4]>> {
        ChunkIter::new(self.form_data())
            .map(|chunk| chunk.map(|chunk| chunk.id))
            .collect()
    }

    /// Decodes the page's JB2 bitonal foreground mask (`Sjbz`), resolving any `INCL`/`Djbz`
    /// shared dictionary (cached once per document).
    pub fn decode_mask(&self) -> Result<Option<Jb2Mask>> {
        let mut dict: Option<Arc<Jb2Dictionary>> = None;
        let mut sjbz_data: Option<&[u8]> = None;

        for chunk_res in ChunkIter::new(self.form_data()) {
            let chunk = chunk_res?;
            match &chunk.id {
                b"INCL" => {
                    let inc_id = parse_incl_id(chunk.data);
                    let &sidx = self.doc.shared_by_id.get(inc_id).ok_or_else(|| {
                        Error::InvalidInclude(format!("missing INCL target {inc_id:?}"))
                    })?;
                    let mut visited = Vec::new();
                    if let Some(d) = self.doc.resolve_shared_dict(sidx, 1, &mut visited)? {
                        dict = Some(d);
                    }
                }
                b"Djbz" => {
                    let local_d = jb2::decode_djbz(chunk.data, dict, self.doc.jb2_limits())?;
                    dict = Some(Arc::new(local_d));
                }
                b"Sjbz" => {
                    sjbz_data = Some(chunk.data);
                }
                b"Smmr" => {
                    return Err(Error::UnsupportedFormat(
                        "Smmr (Fax G4/MMR) mask chunks are not supported".into(),
                    ));
                }
                _ => {}
            }
        }

        match sjbz_data {
            Some(raw) => Ok(Some(jb2::decode_sjbz(raw, dict, self.doc.jb2_limits())?)),
            None => Ok(None),
        }
    }

    /// Decodes the page's IW44 background layer (`BG44`, `PM44`, or `BM44`) as wavelet coefficients.
    pub fn decode_background(&self) -> Result<Option<Iw44Image>> {
        let mut bg_chunks: Vec<&[u8]> = Vec::new();
        for chunk_res in ChunkIter::new(self.form_data()) {
            let chunk = chunk_res?;
            match &chunk.id {
                b"BG44" | b"PM44" | b"BM44" => bg_chunks.push(chunk.data),
                b"BGjp" => {
                    return Err(Error::UnsupportedFormat(
                        "BGjp (JPEG) background chunks are not supported".into(),
                    ));
                }
                _ => {}
            }
        }
        if bg_chunks.is_empty() {
            Ok(None)
        } else {
            Ok(Some(iw44::decode_iw44_chunks(
                &bg_chunks,
                self.doc.limits.max_page_pixels,
            )?))
        }
    }

    /// Decodes the page's foreground color layer (`FG44`, `FGbz`, or [`FgLayer::SolidBlack`]).
    pub fn decode_foreground(&self) -> Result<FgLayer> {
        let mut fg44_chunks: Vec<&[u8]> = Vec::new();
        let mut fgbz_data: Option<&[u8]> = None;

        for chunk_res in ChunkIter::new(self.form_data()) {
            let chunk = chunk_res?;
            match &chunk.id {
                b"FG44" => fg44_chunks.push(chunk.data),
                b"FGbz" => fgbz_data = Some(chunk.data),
                b"FGjp" => {
                    return Err(Error::UnsupportedFormat(
                        "FGjp (JPEG) foreground chunks are not supported".into(),
                    ));
                }
                _ => {}
            }
        }

        if let Some(raw) = fgbz_data {
            let pal = fgbz::parse_fgbz(raw, self.doc.limits.max_bzz_output)?;
            return Ok(FgLayer::Palette(pal));
        }
        if !fg44_chunks.is_empty() {
            let iw = iw44::decode_iw44_chunks(&fg44_chunks, self.doc.limits.max_page_pixels)?;
            return Ok(FgLayer::Iw44(iw));
        }
        Ok(FgLayer::SolidBlack)
    }

    /// Decodes all visual layers of this page into a cacheable [`PageLayers`] bundle.
    pub fn decode_layers(&self) -> Result<PageLayers> {
        let mask = self.decode_mask()?;
        let background = self.decode_background()?;
        let foreground = self.decode_foreground()?;
        Ok(PageLayers {
            info: self.entry.info,
            mask,
            background,
            foreground,
        })
    }

    /// Convenience helper: decodes the page layers and renders the full page at `reduction` (`1..=12`).
    pub fn render(&self, reduction: u32) -> Result<RgbaImage> {
        let layers = self.decode_layers()?;
        layers.render(reduction)
    }

    /// Convenience helper: decodes the page layers and renders `region` at `reduction` (`1..=12`) into `out`.
    pub fn render_region(
        &self,
        region: RenderRegion,
        reduction: u32,
        out: &mut [u8],
    ) -> Result<()> {
        let layers = self.decode_layers()?;
        layers.render_region(region, reduction, out)
    }

    /// Decodes the hidden text layer (`TXTa` or `TXTz`) for this page, if present.
    pub fn text(&self) -> Result<Option<PageText>> {
        for chunk_res in ChunkIter::new(self.form_data()) {
            let chunk = chunk_res?;
            match &chunk.id {
                b"TXTa" => {
                    return Ok(Some(text::parse_text_chunk(
                        chunk.data,
                        false,
                        self.entry.info,
                        self.doc.limits.max_bzz_output,
                        self.doc.limits.max_text_zones,
                    )?));
                }
                b"TXTz" => {
                    return Ok(Some(text::parse_text_chunk(
                        chunk.data,
                        true,
                        self.entry.info,
                        self.doc.limits.max_bzz_output,
                        self.doc.limits.max_text_zones,
                    )?));
                }
                _ => {}
            }
        }
        Ok(None)
    }

    /// Parses all annotations (`ANTa`/`ANTz`, including `INCL` shared annotations) for this page.
    pub fn annotations(&self) -> Result<PageAnnotations> {
        let mut chunks: Vec<(&[u8], bool)> = Vec::new();

        for &sidx in &self.doc.shared_anno_indices {
            let mut visited = Vec::new();
            self.doc
                .collect_shared_annotations(sidx, 1, &mut visited, &mut chunks)?;
        }

        for chunk_res in ChunkIter::new(self.form_data()) {
            let chunk = chunk_res?;
            match &chunk.id {
                b"INCL" => {
                    let inc_id = parse_incl_id(chunk.data);
                    if let Some(&sidx) = self.doc.shared_by_id.get(inc_id) {
                        let mut visited = Vec::new();
                        self.doc
                            .collect_shared_annotations(sidx, 1, &mut visited, &mut chunks)?;
                    }
                }
                b"ANTa" => chunks.push((chunk.data, false)),
                b"ANTz" => chunks.push((chunk.data, true)),
                _ => {}
            }
        }

        if chunks.is_empty() {
            return Ok(PageAnnotations::default());
        }

        let (_dw, dh) = self.entry.info.display_size();
        anno::parse_annotations(&chunks, dh, self.doc.limits.max_bzz_output, |url| {
            self.doc.resolve_page_url(url, Some(self.index))
        })
    }

    /// Returns all parsed `maparea` hyperlinks/annotations for this page.
    pub fn links(&self) -> Result<Vec<Link>> {
        Ok(self.annotations()?.links)
    }
}

/// Where `sub`, a slice of `base`, starts and ends in it.
fn range_in(base: &[u8], sub: &[u8]) -> Range<usize> {
    let start = sub.as_ptr() as usize - base.as_ptr() as usize;
    start..start + sub.len()
}

fn parse_incl_id(data: &[u8]) -> &str {
    let trimmed = match data.iter().position(|&b| b == 0) {
        Some(pos) => &data[..pos],
        None => data,
    };
    std::str::from_utf8(trimmed)
        .unwrap_or("")
        .trim_end_matches(['\r', '\n'])
}

fn extract_page_info(form_body: &[u8], max_page_pixels: u64) -> Result<PageInfo> {
    let mut iter = ChunkIter::new(form_body);
    let first = iter
        .next()
        .ok_or_else(|| Error::InvalidInfo("empty FORM:DJVU".into()))??;
    if &first.id != b"INFO" {
        return Err(Error::InvalidInfo(
            "first chunk in FORM:DJVU must be INFO".into(),
        ));
    }
    let info = parse_info(first.data)?;
    if (info.width as u64).saturating_mul(info.height as u64) > max_page_pixels {
        return Err(Error::LimitExceeded("page INFO pixel count"));
    }
    Ok(info)
}

fn extract_iw44_standalone_info(form_body: &[u8], max_page_pixels: u64) -> Result<PageInfo> {
    for chunk_res in ChunkIter::new(form_body) {
        let chunk = chunk_res?;
        if (&chunk.id == b"PM44" || &chunk.id == b"BM44" || &chunk.id == b"BG44")
            && chunk.data.len() >= 9
            && chunk.data[0] == 0
        {
            let width = u16::from_be_bytes([chunk.data[4], chunk.data[5]]) as u32;
            let height = u16::from_be_bytes([chunk.data[6], chunk.data[7]]) as u32;
            if width == 0 || height == 0 {
                return Err(Error::InvalidIw44(format!(
                    "invalid standalone IW44 dimensions {width}x{height}"
                )));
            }
            if (width as u64).saturating_mul(height as u64) > max_page_pixels {
                return Err(Error::LimitExceeded("IW44 standalone pixel count"));
            }
            return Ok(PageInfo {
                width,
                height,
                dpi: 100,
                gamma: 2.2,
                rotation: Rotation::Rot0,
                version: (1, 2),
            });
        }
    }
    Err(Error::InvalidIw44(
        "no initial IW44 chunk found in standalone FORM".into(),
    ))
}
