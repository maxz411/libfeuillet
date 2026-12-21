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
use std::sync::{Arc, Mutex};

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
    /// Bytes the document's shared shape dictionaries may hold decoded. Past it, those no
    /// decoded page uses are dropped and decoded again when needed.
    pub max_shared_dict_bytes: usize,
    /// Maximum bytes the wavelet coefficients of one page's background and foreground
    /// images may take together, charged as they are allocated while decoding.
    pub max_layer_bytes: u64,
}

/// How many times over its canvas a page's copied symbols may cover it.
const MAX_COPY_COVERAGE: u64 = 16;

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
            max_shared_dict_bytes: if cfg!(target_pointer_width = "32") {
                32 << 20
            } else {
                128 << 20
            },
            // A 32-bit address space (wasm32) holds far less than a 64-bit one.
            max_layer_bytes: if cfg!(target_pointer_width = "32") {
                512 << 20
            } else {
                2 << 30
            },
        }
    }
}

struct PageEntry {
    id: Option<String>,
    title: Option<String>,
    info: PageInfo,
    /// Where the payload of this page's `FORM:DJVU` (after the 4-byte `DJVU` form ID) is in
    /// the document's bytes.
    form_data: Range<usize>,
}

/// A component's resolved dictionary, and how many levels of includes it spans counting
/// itself: what it is doesn't depend on which page asked first.
type SharedDict = (Option<Arc<Jb2Dictionary>>, usize);

/// Why resolving an include stopped.
enum Unresolved {
    /// The component's own answer, cached with it.
    Failed(Error),
    /// The include path from where resolving started is longer than the limit. Says
    /// nothing about the components on that path, so it isn't cached except for the
    /// component resolving started from.
    TooDeep,
}

struct SharedComponent {
    form_data: Range<usize>,
}

/// The shared components' dictionaries decoded so far, with their include heights,
/// by component, and the bytes they hold.
#[derive(Default)]
struct SharedDicts {
    entries: Vec<Option<Result<SharedDict>>>,
    bytes: usize,
}

impl SharedDicts {
    /// Keeps `value` for component `sidx`, unless another thread got there first, and
    /// returns what is kept. A dictionary that takes the total past `budget` first drops
    /// those nothing else holds: no decoded page uses them, nor any kept dictionary.
    fn keep(
        &mut self,
        sidx: usize,
        value: Result<SharedDict>,
        budget: usize,
    ) -> Result<SharedDict> {
        if self.entries.len() <= sidx {
            self.entries.resize_with(sidx + 1, || None);
        }
        if let Some(kept) = &self.entries[sidx] {
            return kept.clone();
        }
        let bytes = match &value {
            Ok((Some(dict), _)) => dict.own_bytes(),
            _ => 0,
        };
        if self.bytes + bytes > budget {
            for entry in &mut self.entries {
                if let Some(Ok((Some(dict), _))) = entry
                    && Arc::strong_count(dict) == 1
                {
                    self.bytes -= dict.own_bytes();
                    *entry = None;
                }
            }
        }
        self.bytes += bytes;
        self.entries[sidx] = Some(value.clone());
        value
    }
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
    dicts: Mutex<SharedDicts>,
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
                        title: None,
                        info,
                        form_data: form_data.clone(),
                    }],
                    shared: Vec::new(),
                    shared_by_id: HashMap::new(),
                    page_by_id: HashMap::new(),
                    navm_chunk: None,
                    shared_anno_indices: Vec::new(),
                    dicts: Mutex::default(),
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
                        title: None,
                        info,
                        form_data: form_data.clone(),
                    }],
                    shared: Vec::new(),
                    shared_by_id: HashMap::new(),
                    page_by_id: HashMap::new(),
                    navm_chunk: None,
                    shared_anno_indices: Vec::new(),
                    dicts: Mutex::default(),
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
        let mut component_ranges = Vec::with_capacity(dir_entries.len());

        for entry in dir_entries {
            let (comp_type, comp_body) = parse_form_at(file, entry.offset)?;
            component_ranges.push((entry.offset, range_in(file, comp_body).end));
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
                    });
                }
                ComponentKind::Thumbnails => {
                    // Embedded thumbnails are ignored; pages can be rendered directly at reduction 1..=12.
                }
            }
        }

        // Components are separate stretches of the file: two entries naming the same or
        // overlapping bytes would let a small file stand for a large one.
        component_ranges.sort_unstable();
        if component_ranges
            .windows(2)
            .any(|pair| pair[1].0 < pair[0].1)
        {
            return Err(Error::InvalidDirectory("DIRM components overlap".into()));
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
            dicts: Mutex::default(),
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
        // Every page's id, name and title are indexed at open.
        self.page_by_id.get(target).copied()
    }

    /// The shared JB2 dictionary (`Djbz`) of `FORM:DJVI` component `sidx` and the
    /// components it includes, kept decoded within [`Limits::max_shared_dict_bytes`].
    fn shared_dict(&self, sidx: usize) -> Result<Option<Arc<Jb2Dictionary>>> {
        if sidx >= self.shared.len() {
            return Err(Error::InvalidInclude(format!(
                "missing shared component {sidx}"
            )));
        }
        match self.resolve_shared_dict(sidx, &mut Vec::new()) {
            Ok((dict, _)) => Ok(dict),
            Err(Unresolved::Failed(error)) => Err(error),
            // Too deep from here is too deep for this component whoever asks.
            Err(Unresolved::TooDeep) => self
                .keep_dict(sidx, Err(Error::LimitExceeded("INCL recursion depth")))
                .map(|(dict, _)| dict),
        }
    }

    fn keep_dict(&self, sidx: usize, value: Result<SharedDict>) -> Result<SharedDict> {
        let mut dicts = self.dicts.lock().unwrap_or_else(|e| e.into_inner());
        dicts.keep(sidx, value, self.limits.max_shared_dict_bytes)
    }

    /// The bytes the shared dictionaries kept decoded hold.
    #[cfg(test)]
    fn shared_dict_bytes(&self) -> usize {
        self.dicts.lock().unwrap().bytes
    }

    /// Resolves component `sidx` below the components on `path`. A component's cached
    /// answer depends only on it and what it includes: its include height is checked
    /// against the limit, not the depth it was reached at. Two threads may decode one
    /// component at once; the first answer kept is the one both use.
    fn resolve_shared_dict(
        &self,
        sidx: usize,
        path: &mut Vec<usize>,
    ) -> std::result::Result<SharedDict, Unresolved> {
        if path.contains(&sidx) {
            // `sidx` reaches itself: every component on the cycle fails, whichever is
            // resolved first.
            return Err(Unresolved::Failed(Error::InvalidInclude(format!(
                "cyclic INCL reference involving shared component {sidx}"
            ))));
        }
        let Some(comp) = self.shared.get(sidx) else {
            return Err(Unresolved::Failed(Error::InvalidInclude(format!(
                "missing shared component {sidx}"
            ))));
        };
        let cached = self
            .dicts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .get(sidx)
            .cloned()
            .flatten();
        if let Some(cached) = cached {
            return cached.map_err(Unresolved::Failed);
        }
        if path.len() >= self.limits.max_incl_depth {
            return Err(Unresolved::TooDeep);
        }

        path.push(sidx);
        let computed = (|| {
            let mut parent_dict: Option<Arc<Jb2Dictionary>> = None;
            let mut djbz_data: Option<&[u8]> = None;
            let mut below = 0;
            for chunk_res in ChunkIter::new(self.form(&comp.form_data)) {
                let chunk = chunk_res.map_err(Unresolved::Failed)?;
                match &chunk.id {
                    b"INCL" => {
                        let inc_id = parse_incl_id(chunk.data);
                        if let Some(&child) = self.shared_by_id.get(inc_id) {
                            let (dict, height) = self.resolve_shared_dict(child, path)?;
                            below = below.max(height);
                            if dict.is_some() {
                                parent_dict = dict;
                            }
                        }
                    }
                    b"Djbz" => djbz_data = Some(chunk.data),
                    _ => {}
                }
            }
            let height = below + 1;
            if height > self.limits.max_incl_depth {
                return Err(Unresolved::Failed(Error::LimitExceeded(
                    "INCL recursion depth",
                )));
            }
            let dict = match djbz_data {
                Some(raw) => Some(Arc::new(
                    jb2::decode_djbz(raw, parent_dict, self.jb2_limits())
                        .map_err(Unresolved::Failed)?,
                )),
                None => parent_dict,
            };
            Ok((dict, height))
        })();
        path.pop();

        match computed {
            Err(Unresolved::TooDeep) => Err(Unresolved::TooDeep),
            Err(Unresolved::Failed(error)) => {
                self.keep_dict(sidx, Err(error)).map_err(Unresolved::Failed)
            }
            Ok(done) => self.keep_dict(sidx, Ok(done)).map_err(Unresolved::Failed),
        }
    }

    /// Appends the chunks of `form` whose ids are `wanted` to `out`, with those of the
    /// shared components it includes in place of their `INCL`s. Each component comes in
    /// once per page however often it is included (`done`), so a chain of repeated
    /// includes costs one visit per component; a cycle or a chain past
    /// [`Limits::max_incl_depth`] is an error. An include naming no component is skipped.
    fn collect_chunks<'b>(
        &'b self,
        form: &'b [u8],
        wanted: &dyn Fn(&[u8; 4]) -> bool,
        path: &mut Vec<usize>,
        done: &mut [bool],
        out: &mut Vec<([u8; 4], &'b [u8])>,
    ) -> Result<()> {
        for chunk_res in ChunkIter::new(form) {
            let chunk = chunk_res?;
            if &chunk.id == b"INCL" {
                if let Some(&sidx) = self.shared_by_id.get(parse_incl_id(chunk.data)) {
                    self.collect_shared_chunks(sidx, wanted, path, done, out)?;
                }
            } else if wanted(&chunk.id) {
                out.push((chunk.id, chunk.data));
            }
        }
        Ok(())
    }

    /// [`Self::collect_chunks`] for shared component `sidx`, included from `path`.
    fn collect_shared_chunks<'b>(
        &'b self,
        sidx: usize,
        wanted: &dyn Fn(&[u8; 4]) -> bool,
        path: &mut Vec<usize>,
        done: &mut [bool],
        out: &mut Vec<([u8; 4], &'b [u8])>,
    ) -> Result<()> {
        if path.contains(&sidx) {
            return Err(Error::InvalidInclude(format!(
                "cyclic INCL reference involving shared component {sidx}"
            )));
        }
        if path.len() >= self.limits.max_incl_depth {
            return Err(Error::LimitExceeded("INCL recursion depth"));
        }
        let Some(comp) = self.shared.get(sidx) else {
            return Ok(());
        };
        if std::mem::replace(&mut done[sidx], true) {
            return Ok(());
        }
        path.push(sidx);
        let res = self.collect_chunks(self.form(&comp.form_data), wanted, path, done, out);
        path.pop();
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

    /// Whether the page, or a component it includes, has a background or foreground
    /// image, in any codec.
    pub fn has_image(&self) -> Result<bool> {
        let images = |id: &[u8; 4]| {
            matches!(
                id,
                b"BG44" | b"FG44" | b"PM44" | b"BM44" | b"BGjp" | b"FGjp"
            )
        };
        Ok(!self.chunks_with(&images)?.is_empty())
    }

    /// The page's chunks whose ids are `wanted`, in order, with those of the components
    /// it includes in place (see [`Document::collect_chunks`]).
    fn chunks_with(&self, wanted: &dyn Fn(&[u8; 4]) -> bool) -> Result<Vec<([u8; 4], &'doc [u8])>> {
        let mut out = Vec::new();
        let mut done = vec![false; self.doc.shared.len()];
        self.doc.collect_chunks(
            self.form_data(),
            wanted,
            &mut Vec::new(),
            &mut done,
            &mut out,
        )?;
        Ok(out)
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
        // Dictionaries in the page itself, not shared with other pages.
        let mut own_dict_bytes = 0;
        let mut own_dict = false;

        for chunk_res in ChunkIter::new(self.form_data()) {
            let chunk = chunk_res?;
            match &chunk.id {
                b"INCL" => {
                    let inc_id = parse_incl_id(chunk.data);
                    let &sidx = self.doc.shared_by_id.get(inc_id).ok_or_else(|| {
                        Error::InvalidInclude(format!("missing INCL target {inc_id:?}"))
                    })?;
                    if let Some(d) = self.doc.shared_dict(sidx)? {
                        dict = Some(d);
                    }
                }
                b"Djbz" => {
                    // A page has at most one dictionary of its own.
                    if own_dict {
                        return Err(Error::InvalidJb2("more than one Djbz in a page".into()));
                    }
                    own_dict = true;
                    let local_d = jb2::decode_djbz(chunk.data, dict, self.doc.jb2_limits())?;
                    own_dict_bytes += local_d.own_bytes();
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

        let Some(raw) = sjbz_data else {
            return Ok(None);
        };
        let mut mask = jb2::decode_sjbz(raw, dict, self.doc.jb2_limits())?;
        mask.hold_dictionary(own_dict_bytes);
        // Drawing copies of a symbol visits every pixel they cover on the page's canvas,
        // where a newly decoded shape has already cost its area: hold the copies to a
        // generous multiple of the canvas.
        let info = self.info();
        let canvas = u64::from(info.width) * u64::from(info.height);
        if mask.copied_pixels(info.width, info.height)
            > canvas.max(1 << 20).saturating_mul(MAX_COPY_COVERAGE)
        {
            return Err(Error::LimitExceeded("JB2 copied symbol pixels"));
        }
        Ok(Some(mask))
    }

    /// Decodes the page's IW44 background layer (`BG44`, `PM44`, or `BM44`) as wavelet
    /// coefficients, within [`Limits::max_layer_bytes`].
    pub fn decode_background(&self) -> Result<Option<Iw44Image>> {
        self.background_within(&mut self.layer_budget())
    }

    fn layer_budget(&self) -> iw44::LayerBudget {
        iw44::LayerBudget::new(self.doc.limits.max_layer_bytes)
    }

    fn background_within(&self, budget: &mut iw44::LayerBudget) -> Result<Option<Iw44Image>> {
        let mut bg_chunks: Vec<&[u8]> = Vec::new();
        for (id, data) in
            self.chunks_with(&|id| matches!(id, b"BG44" | b"PM44" | b"BM44" | b"BGjp"))?
        {
            if &id == b"BGjp" {
                return Err(Error::UnsupportedFormat(
                    "BGjp (JPEG) background chunks are not supported".into(),
                ));
            }
            bg_chunks.push(data);
        }
        if bg_chunks.is_empty() {
            Ok(None)
        } else {
            Ok(Some(iw44::decode_iw44_chunks(
                &bg_chunks,
                self.doc.limits.max_page_pixels,
                budget,
            )?))
        }
    }

    /// Decodes the page's foreground color layer (`FG44`, `FGbz`, or [`FgLayer::SolidBlack`]),
    /// within [`Limits::max_layer_bytes`].
    pub fn decode_foreground(&self) -> Result<FgLayer> {
        self.foreground_within(&mut self.layer_budget())
    }

    fn foreground_within(&self, budget: &mut iw44::LayerBudget) -> Result<FgLayer> {
        let mut fg44_chunks: Vec<&[u8]> = Vec::new();
        let mut fgbz_data: Option<&[u8]> = None;

        for (id, data) in self.chunks_with(&|id| matches!(id, b"FG44" | b"FGbz" | b"FGjp"))? {
            match &id {
                b"FG44" => fg44_chunks.push(data),
                b"FGbz" => fgbz_data = Some(data),
                _ => {
                    return Err(Error::UnsupportedFormat(
                        "FGjp (JPEG) foreground chunks are not supported".into(),
                    ));
                }
            }
        }

        if let Some(raw) = fgbz_data {
            let pal = fgbz::parse_fgbz(raw, self.doc.limits.max_bzz_output)?;
            return Ok(FgLayer::Palette(pal));
        }
        if !fg44_chunks.is_empty() {
            let iw =
                iw44::decode_iw44_chunks(&fg44_chunks, self.doc.limits.max_page_pixels, budget)?;
            return Ok(FgLayer::Iw44(iw));
        }
        Ok(FgLayer::SolidBlack)
    }

    /// Decodes all visual layers of this page into a cacheable [`PageLayers`] bundle, its
    /// wavelet images sharing one [`Limits::max_layer_bytes`]. A foreground image is
    /// decoded only for a page with a mask, the only place it shows. A layer in a codec
    /// this crate lacks (`Smmr`, `BGjp`, `FGjp`) is left out: without the mask or
    /// background the page shows what remains on white, and without foreground colours
    /// the mask draws in black.
    pub fn decode_layers(&self) -> Result<PageLayers> {
        fn unless_unsupported<T>(layer: Result<T>, absent: T) -> Result<T> {
            match layer {
                Err(Error::UnsupportedFormat(_)) => Ok(absent),
                layer => layer,
            }
        }
        let mut budget = self.layer_budget();
        let mask = unless_unsupported(self.decode_mask(), None)?;
        let background = unless_unsupported(self.background_within(&mut budget), None)?;
        let foreground = if mask.is_some() {
            unless_unsupported(self.foreground_within(&mut budget), FgLayer::SolidBlack)?
        } else {
            FgLayer::SolidBlack
        };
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
        let wanted = |id: &[u8; 4]| matches!(id, b"ANTa" | b"ANTz");
        let mut found = Vec::new();
        let mut done = vec![false; self.doc.shared.len()];
        for &sidx in &self.doc.shared_anno_indices {
            self.doc.collect_shared_chunks(
                sidx,
                &wanted,
                &mut Vec::new(),
                &mut done,
                &mut found,
            )?;
        }
        self.doc.collect_chunks(
            self.form_data(),
            &wanted,
            &mut Vec::new(),
            &mut done,
            &mut found,
        )?;
        let chunks: Vec<(&[u8], bool)> = found
            .into_iter()
            .map(|(id, data)| (data, &id == b"ANTz"))
            .collect();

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
