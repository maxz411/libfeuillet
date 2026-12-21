//! Persistent caches and reusable CPU render contexts that outlive a single
//! frame or snapshot without changing the public API.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::build::{Drawing, Page as BuiltPage};
use crate::coverage::{Coverage, GlyphCache};
use hayro::vello_cpu::{RenderContext, RenderSettings, Resources as VelloResources};
use hayro_interpret::font::HintingCache;
use hayro_interpret::hayro_syntax::Pdf;
use hayro_interpret::hayro_syntax::content::ops::TypedInstruction;
use hayro_interpret::hayro_syntax::object::dict::keys::{IMAGE, PATTERN, SMASK, SUBTYPE, TYPE3};
use hayro_interpret::hayro_syntax::object::{Dict, Name, Object};
use hayro_interpret::hayro_syntax::page::Page;
use hayro_interpret::{InterpreterCache, RenderContent};
use rustc_hash::{FxHashMap, FxHashSet};

pub(crate) const MAX_SNAPSHOT_PAGES: usize = 24;
const MAX_RENDER_CACHE_CALLS: usize = 256;

/// Quick byte check to avoid parsing a complex page into `build::Page` only to
/// discard it on an image, shading, pattern, or ExtGState operator.
fn stream_has_complex_ops(bytes: &[u8]) -> bool {
    bytes
        .windows(2)
        .any(|w| matches!(w, b"Do" | b"gs" | b"sh" | b"BI" | b"Tr"))
        || bytes.windows(3).any(|w| matches!(w, b"scn" | b"SCN"))
}

fn color_space_is_pattern(obj: Object<'_>) -> bool {
    match obj {
        Object::Name(n) => n.as_ref() == PATTERN,
        Object::Array(arr) => arr
            .iter::<Object<'_>>()
            .next()
            .is_some_and(|o| matches!(o, Object::Name(n) if n.as_ref() == PATTERN)),
        _ => false,
    }
}

/// Conservative check for whether a complex page's base content may draw
/// stroked text. Returns `true` (disabling `glyph_caching`) on any stroked
/// `Tr` mode or any construct that can execute nested content streams we do
/// not inspect (Form XObjects, patterns, Type 3 fonts, soft masks, or unknown
/// fallback operators).
fn page_may_have_stroked_text(page: &Page<'_>) -> bool {
    let resources = page.resources();
    let mut ops = page.typed_operations();
    while let Some(op) = ops.next() {
        match op {
            TypedInstruction::TextRenderingMode(r) if matches!(r.0.as_i64(), 1 | 2 | 5 | 6) => {
                return true;
            }
            TypedInstruction::XObject(x) => {
                let is_image = resources
                    .get_x_object(x.0)
                    .and_then(|s| s.dict().get::<Name<'_>>(SUBTYPE))
                    .is_some_and(|n| n.as_ref() == IMAGE);
                if !is_image {
                    return true;
                }
            }
            TypedInstruction::SetGraphicsState(gs) => {
                let Some(dict) = resources.get_ext_g_state(gs.0) else {
                    return true;
                };
                if dict.get::<Dict<'_>>(SMASK).is_some() {
                    return true;
                }
            }
            TypedInstruction::TextFont(tf) => {
                let is_non_type3 = resources
                    .get_font(tf.0)
                    .and_then(|f| f.get::<Name<'_>>(SUBTYPE))
                    .is_some_and(|n| n.as_ref() != TYPE3);
                if !is_non_type3 {
                    return true;
                }
            }
            TypedInstruction::StrokeColorNamed(_)
            | TypedInstruction::NonStrokeColorNamed(_)
            | TypedInstruction::Fallback(_) => {
                return true;
            }
            TypedInstruction::ColorSpaceStroke(cs)
                if cs.0.as_ref() == PATTERN
                    || resources
                        .get_color_space(cs.0)
                        .is_some_and(color_space_is_pattern) =>
            {
                return true;
            }
            TypedInstruction::ColorSpaceNonStroke(cs)
                if cs.0.as_ref() == PATTERN
                    || resources
                        .get_color_space(cs.0)
                        .is_some_and(color_space_is_pattern) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// A `hayro::RenderCache`, `InterpreterCache`, and parsed simple-page cache
/// bound to an immutable `Arc<Pdf>` (always `Document::source`).
///
/// Field drop order is load-bearing: caches that borrow from `pdf` are declared
/// before `pdf` and dropped first.
pub(crate) struct OwnedSourceCache {
    render: hayro::RenderCache<'static>,
    rendered_pages: FxHashSet<usize>,
    render_calls: usize,
    interpreter: InterpreterCache<'static>,
    interpreted_pages: FxHashSet<usize>,
    hinting: HintingCache,
    snapshot_pages: FxHashMap<usize, Drawing>,
    snapshot_glyphs: GlyphCache,
    snapshot_coverage: Coverage,
    pdf: Arc<Pdf>,
}

// SAFETY: `hayro::RenderCache` and `InterpreterCache` contain `Rc<RefCell<...>>`
// with no thread-local state. An `OwnedSourceCache` is owned exclusively inside
// a `Mutex` pool: at most one thread accesses it at a time, and every temporary
// `Rc` clone made during `render_into` or `interpret_page` is dropped before
// the checkout is returned to the pool.
unsafe impl Send for OwnedSourceCache {}

impl OwnedSourceCache {
    pub(crate) fn new(pdf: Arc<Pdf>) -> Self {
        Self {
            render: hayro::RenderCache::new(),
            rendered_pages: FxHashSet::default(),
            render_calls: 0,
            interpreter: InterpreterCache::new(),
            interpreted_pages: FxHashSet::default(),
            hinting: HintingCache::new(),
            snapshot_pages: FxHashMap::default(),
            snapshot_glyphs: GlyphCache::default(),
            snapshot_coverage: Coverage::default(),
            pdf,
        }
    }

    fn rotate_interpreter(&mut self) {
        self.interpreter = InterpreterCache::new();
        self.interpreted_pages.clear();
        self.hinting = HintingCache::new();
    }

    /// Look up or parse the base page (`RenderContent::PAGE`) for snapshot
    /// rendering, returning either a simple page + shared glyph/coverage cache
    /// or the complex page's `stroked_text` flag.
    pub(crate) fn snapshot_drawing(
        &mut self,
        index: usize,
    ) -> Result<
        (
            &mut BuiltPage,
            &mut crate::coverage::Rasterizer,
            &mut GlyphCache,
            &mut Coverage,
        ),
        bool,
    > {
        if !self.snapshot_pages.contains_key(&index) {
            if self.snapshot_pages.len() >= MAX_SNAPSHOT_PAGES {
                self.snapshot_pages.clear();
                self.snapshot_glyphs.clear();
                self.snapshot_coverage = Coverage::default();
                self.rotate_interpreter();
            }
            // SAFETY: `self.pdf` is heap-stable behind `Arc` and dropped after
            // `self.interpreter`.
            let pdf: &'static Pdf = unsafe { &*Arc::as_ptr(&self.pdf) };
            let page = &pdf.pages()[index];
            let drawing = if page.page_stream().is_some_and(stream_has_complex_ops) {
                Drawing::Full {
                    stroked_text: page_may_have_stroked_text(page),
                }
            } else {
                self.interpreted_pages.insert(index);
                match BuiltPage::read_content(pdf, index, &self.interpreter, RenderContent::PAGE) {
                    Drawing::Full { stroked_text } => Drawing::Full {
                        stroked_text: stroked_text || page_may_have_stroked_text(page),
                    },
                    simple => simple,
                }
            };
            self.snapshot_pages.insert(index, drawing);
        }
        match self.snapshot_pages.get_mut(&index).unwrap() {
            Drawing::Simple(pair) => {
                let (page, rasterizer) = &mut **pair;
                Ok((
                    page,
                    rasterizer,
                    &mut self.snapshot_glyphs,
                    &mut self.snapshot_coverage,
                ))
            }
            Drawing::Full { stroked_text } => Err(*stroked_text),
        }
    }

    /// Run `f` with a page from `self.pdf` and the persistent `RenderCache`.
    /// The HRTB prevents any `'static` reference from escaping `f`.
    pub(crate) fn with_render<R>(
        &mut self,
        index: usize,
        f: impl for<'a> FnOnce(&'a Page<'a>, &hayro::RenderCache<'a>) -> R,
    ) -> R {
        if self.render_calls >= MAX_RENDER_CACHE_CALLS
            || (!self.rendered_pages.contains(&index)
                && self.rendered_pages.len() >= MAX_SNAPSHOT_PAGES)
        {
            self.render = hayro::RenderCache::new();
            self.rendered_pages.clear();
            self.render_calls = 0;
        }
        self.rendered_pages.insert(index);
        self.render_calls += 1;
        // SAFETY: `self.pdf` is behind an `Arc`, never moved or dropped while
        // `self` is alive, and `self.render` is dropped before `self.pdf`.
        let pdf: &'static Pdf = unsafe { &*Arc::as_ptr(&self.pdf) };
        let page: &'static Page<'static> = &pdf.pages()[index];
        f(page, &self.render)
    }

    /// Run `f` with a page from `self.pdf` and the persistent `InterpreterCache`
    /// and `HintingCache`.
    pub(crate) fn with_interpreter<R>(
        &mut self,
        index: usize,
        f: impl for<'a> FnOnce(&'a Page<'a>, &InterpreterCache<'a>, &HintingCache) -> R,
    ) -> R {
        if !self.interpreted_pages.contains(&index) {
            if self.interpreted_pages.len() >= MAX_SNAPSHOT_PAGES {
                self.rotate_interpreter();
            }
            self.interpreted_pages.insert(index);
        }
        // SAFETY: as in `with_render`.
        let pdf: &'static Pdf = unsafe { &*Arc::as_ptr(&self.pdf) };
        let page: &'static Page<'static> = &pdf.pages()[index];
        f(page, &self.interpreter, &self.hinting)
    }
}

/// Pool of [`OwnedSourceCache`]s for one `Document::source`.
/// Under serial use, a single cache is checked out and returned with no
/// contention; concurrent callers each get their own cache.
pub(crate) struct SourceCachePool {
    pdf: Arc<Pdf>,
    pool: Mutex<Vec<OwnedSourceCache>>,
}

impl SourceCachePool {
    pub(crate) fn new(pdf: Arc<Pdf>) -> Self {
        Self {
            pdf,
            pool: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn checkout(&self) -> SourceCacheGuard<'_> {
        let cache = self
            .pool
            .lock()
            .ok()
            .and_then(|mut pool| pool.pop())
            .unwrap_or_else(|| OwnedSourceCache::new(Arc::clone(&self.pdf)));
        SourceCacheGuard {
            pool: self,
            cache: Some(cache),
        }
    }
}

pub(crate) struct SourceCacheGuard<'a> {
    pool: &'a SourceCachePool,
    cache: Option<OwnedSourceCache>,
}

impl std::ops::Deref for SourceCacheGuard<'_> {
    type Target = OwnedSourceCache;
    fn deref(&self) -> &Self::Target {
        self.cache.as_ref().unwrap()
    }
}

impl std::ops::DerefMut for SourceCacheGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.cache.as_mut().unwrap()
    }
}

impl Drop for SourceCacheGuard<'_> {
    fn drop(&mut self) {
        if let Some(cache) = self.cache.take()
            && let Ok(mut pool) = self.pool.pool.lock()
            && pool.len() < 2
        {
            pool.push(cache);
        }
    }
}

/// Cached `RenderContent::PAGE` base image for `Document::snapshot`, invariant
/// across `Document::set_layer` calls.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct SnapshotKey {
    pub page: usize,
    pub region: [u64; 4],
    pub edge: u16,
}

pub(crate) struct BaseSnapshot {
    pub width: u16,
    pub height: u16,
    pub pixels: Vec<u8>,
}

const MAX_SNAPSHOT_CACHE_BYTES: usize = 64 * 1024 * 1024;
const MAX_SNAPSHOT_CACHE_ENTRIES: usize = 16;

#[derive(Default)]
struct SnapshotLru {
    entries: VecDeque<(SnapshotKey, Arc<BaseSnapshot>)>,
    recycled: Vec<Vec<u8>>,
    /// Total allocated `capacity()` across both `entries` and `recycled`.
    bytes: usize,
}

#[derive(Default)]
pub(crate) struct SnapshotCache(Mutex<SnapshotLru>);

impl SnapshotCache {
    pub(crate) fn get(&self, key: SnapshotKey) -> Option<Arc<BaseSnapshot>> {
        let mut lru = self.0.lock().ok()?;
        let pos = lru.entries.iter().position(|(k, _)| *k == key)?;
        let entry = lru.entries.remove(pos)?;
        let value = Arc::clone(&entry.1);
        lru.entries.push_back(entry);
        Some(value)
    }

    /// Reuses an already-faulted evicted pixel buffer of comparable capacity,
    /// avoiding OS `vm_allocate` + page-fault overhead on consecutive cold
    /// snapshots without letting a small snapshot pin a much larger allocation.
    pub(crate) fn take_buffer(&self, len: usize) -> Vec<u8> {
        let max_cap = len.saturating_mul(2).max(256 * 1024);
        if let Ok(mut lru) = self.0.lock()
            && let Some(pos) = lru
                .recycled
                .iter()
                .position(|b| b.capacity() >= len && b.capacity() <= max_cap)
        {
            let mut buf = lru.recycled.swap_remove(pos);
            lru.bytes = lru.bytes.saturating_sub(buf.capacity());
            buf.resize(len, 0);
            return buf;
        }
        vec![0u8; len]
    }

    pub(crate) fn insert(&self, key: SnapshotKey, value: Arc<BaseSnapshot>) {
        let cap = value.pixels.capacity();
        if cap > MAX_SNAPSHOT_CACHE_BYTES {
            return;
        }
        let Ok(mut lru) = self.0.lock() else {
            return;
        };
        if let Some(pos) = lru.entries.iter().position(|(k, _)| *k == key)
            && let Some((_, old)) = lru.entries.remove(pos)
        {
            lru.bytes = lru.bytes.saturating_sub(old.pixels.capacity());
            recycle_buffer(&mut lru, old, cap);
        }
        while lru.bytes + cap > MAX_SNAPSHOT_CACHE_BYTES {
            if let Some(buf) = lru.recycled.pop() {
                lru.bytes = lru.bytes.saturating_sub(buf.capacity());
            } else if let Some((_, old)) = lru.entries.pop_front() {
                lru.bytes = lru.bytes.saturating_sub(old.pixels.capacity());
                recycle_buffer(&mut lru, old, cap);
            } else {
                break;
            }
        }
        while lru.entries.len() >= MAX_SNAPSHOT_CACHE_ENTRIES
            && let Some((_, old)) = lru.entries.pop_front()
        {
            lru.bytes = lru.bytes.saturating_sub(old.pixels.capacity());
            recycle_buffer(&mut lru, old, cap);
        }
        lru.bytes += cap;
        lru.entries.push_back((key, value));
    }
}

fn recycle_buffer(lru: &mut SnapshotLru, old: Arc<BaseSnapshot>, incoming_cap: usize) {
    if lru.recycled.len() < 2
        && let Ok(base) = Arc::try_unwrap(old)
    {
        let cap = base.pixels.capacity();
        if cap <= 16 * 1024 * 1024 && lru.bytes + incoming_cap + cap <= MAX_SNAPSHOT_CACHE_BYTES {
            lru.bytes += cap;
            lru.recycled.push(base.pixels);
        }
    }
}

/// Reusable `vello_cpu::RenderContext` + `Resources` to avoid spawning worker
/// thread pools and reallocating internal buffers on every snapshot or frame.
pub(crate) struct ReusableContext {
    pub ctx: RenderContext,
    pub resources: VelloResources,
}

static MULTI_POOL: Mutex<Vec<ReusableContext>> = Mutex::new(Vec::new());
static SINGLE_POOL: Mutex<Vec<ReusableContext>> = Mutex::new(Vec::new());

/// Pixel threshold above which multi-threaded `vello_cpu` beats single-threaded
/// dispatch overhead.
#[cfg(not(target_arch = "wasm32"))]
const MULTI_THREAD_PIXELS: usize = 192 * 192;

pub(crate) struct ContextGuard {
    pool: &'static Mutex<Vec<ReusableContext>>,
    inner: Option<ReusableContext>,
}

impl ContextGuard {
    pub(crate) fn checkout(width: u16, height: u16) -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        let parallel = usize::from(width) * usize::from(height) >= MULTI_THREAD_PIXELS;
        #[cfg(target_arch = "wasm32")]
        let parallel = false;

        let pool = if parallel { &MULTI_POOL } else { &SINGLE_POOL };
        let inner = pool
            .lock()
            .ok()
            .and_then(|mut p| p.pop())
            .map(|mut rc| {
                rc.ctx.reset_and_resize(width, height);
                rc
            })
            .unwrap_or_else(|| {
                let settings = if parallel {
                    RenderSettings::default()
                } else {
                    RenderSettings {
                        num_threads: 0,
                        ..RenderSettings::default()
                    }
                };
                ReusableContext {
                    ctx: RenderContext::new_with(width, height, settings),
                    resources: VelloResources::new(),
                }
            });
        Self {
            pool,
            inner: Some(inner),
        }
    }

    pub(crate) fn parts(&mut self) -> (&mut RenderContext, &mut VelloResources) {
        let inner = self.inner.as_mut().unwrap();
        (&mut inner.ctx, &mut inner.resources)
    }
}

impl Drop for ContextGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        if let Some(inner) = self.inner.take()
            && let Ok(mut pool) = self.pool.lock()
            && pool.len() < 2
        {
            pool.push(inner);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(page: usize) -> SnapshotKey {
        SnapshotKey {
            page,
            region: [0; 4],
            edge: 1024,
        }
    }

    #[test]
    fn snapshot_cache_respects_capacity_budget_with_recycled_buffers() {
        let cache = SnapshotCache::default();
        let big_len = 10 * 1024 * 1024;
        for page in 0..8 {
            let pixels = cache.take_buffer(big_len);
            cache.insert(
                key(page),
                Arc::new(BaseSnapshot {
                    width: 1024,
                    height: 2560,
                    pixels,
                }),
            );
            let lru = cache.0.lock().unwrap();
            let actual: usize = lru
                .entries
                .iter()
                .map(|(_, v)| v.pixels.capacity())
                .chain(lru.recycled.iter().map(Vec::capacity))
                .sum();
            assert_eq!(lru.bytes, actual);
            assert!(actual <= MAX_SNAPSHOT_CACHE_BYTES);
        }

        // A small snapshot must not grab a 10 MiB recycled buffer and pin it.
        let small = cache.take_buffer(40 * 1024);
        assert!(small.capacity() <= 256 * 1024);

        // Even if someone inserts an oversized-capacity Vec, capacity is charged.
        let mut oversized = Vec::with_capacity(12 * 1024 * 1024);
        oversized.resize(40 * 1024, 0);
        cache.insert(
            key(99),
            Arc::new(BaseSnapshot {
                width: 100,
                height: 100,
                pixels: oversized,
            }),
        );
        let lru = cache.0.lock().unwrap();
        let actual: usize = lru
            .entries
            .iter()
            .map(|(_, v)| v.pixels.capacity())
            .chain(lru.recycled.iter().map(Vec::capacity))
            .sum();
        assert_eq!(lru.bytes, actual);
        assert!(actual <= MAX_SNAPSHOT_CACHE_BYTES);
    }
}
