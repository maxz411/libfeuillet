//! Persistent caches and reusable CPU render contexts that outlive a single
//! frame or snapshot without changing the public API.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::build::{Drawing, Page as BuiltPage};
use crate::coverage::{Coverage, GlyphCache};
use hayro::vello_cpu::{RenderContext, RenderSettings, Resources as VelloResources};
use hayro_interpret::font::HintingCache;
use hayro_interpret::hayro_syntax::Pdf;
use hayro_interpret::hayro_syntax::page::Page;
use hayro_interpret::{InterpreterCache, RenderContent};
use rustc_hash::{FxHashMap, FxHashSet};

pub(crate) const MAX_SNAPSHOT_PAGES: usize = 24;
const MAX_RENDER_CACHE_CALLS: usize = 256;
const MAX_GLOBAL_IDLE_SOURCE_CACHES: usize = 4;

static NEXT_DOC_ID: AtomicU64 = AtomicU64::new(1);

fn next_doc_id() -> u64 {
    NEXT_DOC_ID.fetch_add(1, Ordering::Relaxed)
}

/// Quick byte check to avoid parsing a complex page into `build::Page` only to
/// discard it on an image, shading, pattern, or ExtGState operator.
fn stream_has_complex_ops(bytes: &[u8]) -> bool {
    bytes
        .windows(2)
        .any(|w| matches!(w, b"Do" | b"gs" | b"sh" | b"BI" | b"Tr"))
        || bytes.windows(3).any(|w| matches!(w, b"scn" | b"SCN"))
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
            pdf,
        }
    }

    /// Look up or parse the base page (`RenderContent::PAGE`) for snapshot
    /// rendering, returning `Ok(Some(...))` for a simple page, `Ok(None)` when
    /// the full renderer should handle it, or `Err(())` if cancelled before
    /// completion (leaving caches untouched).
    pub(crate) fn snapshot_drawing_cancellable(
        &mut self,
        index: usize,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<
        Option<(
            &mut BuiltPage,
            &mut crate::coverage::Rasterizer,
            &mut GlyphCache,
        )>,
        (),
    > {
        if !self.snapshot_pages.contains_key(&index) {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(());
            }
            // SAFETY: `self.pdf` is heap-stable behind `Arc` and dropped after
            // `self.interpreter` (and after any local `fresh` cache).
            let pdf: &'static Pdf = unsafe { &*Arc::as_ptr(&self.pdf) };
            let page = &pdf.pages()[index];
            if page.page_stream().is_some_and(stream_has_complex_ops) {
                return Ok(None);
            }
            let rotate_snapshots = self.snapshot_pages.len() >= MAX_SNAPSHOT_PAGES;
            let rotate_interpreter = rotate_snapshots
                || (!self.interpreted_pages.contains(&index)
                    && self.interpreted_pages.len() >= MAX_SNAPSHOT_PAGES);
            let (drawing, fresh_interpreter) = if rotate_interpreter {
                let fresh = InterpreterCache::new();
                let drawing = BuiltPage::read_content_cancellable(
                    pdf,
                    index,
                    &fresh,
                    RenderContent::PAGE,
                    cancel.cloned(),
                )?;
                (drawing, Some(fresh))
            } else {
                let drawing = BuiltPage::read_content_cancellable(
                    pdf,
                    index,
                    &self.interpreter,
                    RenderContent::PAGE,
                    cancel.cloned(),
                )?;
                (drawing, None)
            };
            if rotate_snapshots {
                self.snapshot_pages.clear();
                self.snapshot_glyphs.clear();
            }
            if let Some(fresh) = fresh_interpreter {
                self.interpreter = fresh;
                self.interpreted_pages.clear();
                self.hinting = HintingCache::new();
            }
            self.interpreted_pages.insert(index);
            self.snapshot_pages.insert(index, drawing);
        }
        Ok(match self.snapshot_pages.get_mut(&index).unwrap() {
            Drawing::Simple(pair) => {
                let (page, rasterizer) = &mut **pair;
                Some((page, rasterizer, &mut self.snapshot_glyphs))
            }
            Drawing::Full => None,
        })
    }

    /// Run `f` with a page from `self.pdf` and the persistent `RenderCache`.
    /// When rotation is needed, `f` runs against a fresh cache that replaces
    /// the warm one only if `f` returns `Ok`; a cancelled or failed call
    /// leaves the warm cache intact. The HRTB prevents any `'static` reference
    /// from escaping `f`.
    pub(crate) fn try_with_render<R, E>(
        &mut self,
        index: usize,
        f: impl for<'a> FnOnce(&'a Page<'a>, &hayro::RenderCache<'a>) -> Result<R, E>,
    ) -> Result<R, E> {
        let rotate = self.render_calls >= MAX_RENDER_CACHE_CALLS
            || (!self.rendered_pages.contains(&index)
                && self.rendered_pages.len() >= MAX_SNAPSHOT_PAGES);
        // SAFETY: `self.pdf` is behind an `Arc`, never moved or dropped while
        // `self` is alive, and both `self.render` and any local `fresh` are
        // dropped before `self.pdf`.
        let pdf: &'static Pdf = unsafe { &*Arc::as_ptr(&self.pdf) };
        let page: &'static Page<'static> = &pdf.pages()[index];
        if rotate {
            let fresh = hayro::RenderCache::new();
            let result = f(page, &fresh)?;
            self.render = fresh;
            self.rendered_pages.clear();
            self.rendered_pages.insert(index);
            self.render_calls = 1;
            Ok(result)
        } else {
            let result = f(page, &self.render)?;
            self.rendered_pages.insert(index);
            self.render_calls += 1;
            Ok(result)
        }
    }

    /// Run `f` with a page from `self.pdf` and the persistent `RenderCache`.
    /// The HRTB prevents any `'static` reference from escaping `f`.
    pub(crate) fn with_render<R>(
        &mut self,
        index: usize,
        f: impl for<'a> FnOnce(&'a Page<'a>, &hayro::RenderCache<'a>) -> R,
    ) -> R {
        let Ok(result) = self.try_with_render(index, |page, cache| {
            Ok::<R, std::convert::Infallible>(f(page, cache))
        });
        result
    }

    /// Run `f` with a page from `self.pdf` and the persistent `InterpreterCache`
    /// and `HintingCache`. When rotation is needed, `f` runs against fresh
    /// caches that replace the warm ones only if `f` returns `Ok`; a cancelled
    /// or failed call leaves the warm caches intact.
    pub(crate) fn try_with_interpreter<R, E>(
        &mut self,
        index: usize,
        f: impl for<'a> FnOnce(&'a Page<'a>, &InterpreterCache<'a>, &HintingCache) -> Result<R, E>,
    ) -> Result<R, E> {
        let miss = !self.interpreted_pages.contains(&index);
        let rotate = miss && self.interpreted_pages.len() >= MAX_SNAPSHOT_PAGES;
        // SAFETY: as in `try_with_render`.
        let pdf: &'static Pdf = unsafe { &*Arc::as_ptr(&self.pdf) };
        let page: &'static Page<'static> = &pdf.pages()[index];
        if rotate {
            let fresh_interpreter = InterpreterCache::new();
            let fresh_hinting = HintingCache::new();
            let result = f(page, &fresh_interpreter, &fresh_hinting)?;
            self.interpreter = fresh_interpreter;
            self.hinting = fresh_hinting;
            self.interpreted_pages.clear();
            self.interpreted_pages.insert(index);
            Ok(result)
        } else {
            let result = f(page, &self.interpreter, &self.hinting)?;
            if miss {
                self.interpreted_pages.insert(index);
            }
            Ok(result)
        }
    }

    /// Run `f` with a page from `self.pdf` and the persistent `InterpreterCache`
    /// and `HintingCache`.
    pub(crate) fn with_interpreter<R>(
        &mut self,
        index: usize,
        f: impl for<'a> FnOnce(&'a Page<'a>, &InterpreterCache<'a>, &HintingCache) -> R,
    ) -> R {
        let Ok(result) = self.try_with_interpreter(index, |page, icache, hinting| {
            Ok::<R, std::convert::Infallible>(f(page, icache, hinting))
        });
        result
    }
}

/// Global list of at most [`MAX_GLOBAL_IDLE_SOURCE_CACHES`] idle
/// [`OwnedSourceCache`] entries across all open documents, most-recently-used
/// at the front. Never locked while holding another cache lock or rendering.
static IDLE_SOURCE_CACHES: Mutex<VecDeque<(u64, OwnedSourceCache)>> = Mutex::new(VecDeque::new());

/// Handle identifying a document's slots in [`IDLE_SOURCE_CACHES`]. Cheaply
/// cloneable so concurrent [`Renderer`](crate::Renderer) handles share warm
/// font/outline/page caches across threads without blocking each other.
#[derive(Clone)]
pub(crate) struct SourceCachePool(Arc<SourceCacheOwner>);

struct SourceCacheOwner {
    doc_id: u64,
    pdf: Arc<Pdf>,
}

impl Drop for SourceCacheOwner {
    fn drop(&mut self) {
        let evicted: Vec<OwnedSourceCache> = {
            let Ok(mut idle) = IDLE_SOURCE_CACHES.lock() else {
                return;
            };
            let mut removed = Vec::new();
            let mut i = 0;
            while i < idle.len() {
                if idle[i].0 == self.doc_id {
                    removed.push(idle.remove(i).unwrap().1);
                } else {
                    i += 1;
                }
            }
            removed
        };
        drop(evicted);
    }
}

impl SourceCachePool {
    pub(crate) fn new(pdf: Arc<Pdf>) -> Self {
        Self(Arc::new(SourceCacheOwner {
            doc_id: next_doc_id(),
            pdf,
        }))
    }

    pub(crate) fn checkout(&self) -> SourceCacheGuard<'_> {
        let existing = IDLE_SOURCE_CACHES.lock().ok().and_then(|mut idle| {
            let pos = idle.iter().position(|(id, _)| *id == self.0.doc_id)?;
            idle.remove(pos).map(|(_, cache)| cache)
        });
        let cache = existing.unwrap_or_else(|| OwnedSourceCache::new(Arc::clone(&self.0.pdf)));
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
        let Some(cache) = self.cache.take() else {
            return;
        };
        if std::thread::panicking() {
            return;
        }
        let evicted: Vec<OwnedSourceCache> = {
            let Ok(mut idle) = IDLE_SOURCE_CACHES.lock() else {
                return;
            };
            idle.push_front((self.pool.0.doc_id, cache));
            let mut dropped = Vec::new();
            while idle.len() > MAX_GLOBAL_IDLE_SOURCE_CACHES {
                if let Some((_, old)) = idle.pop_back() {
                    dropped.push(old);
                }
            }
            dropped
        };
        drop(evicted);
    }
}

/// Reusable scratch [`Coverage`] pooled globally across all documents rather
/// than retained per document, since standalone snapshots reset it on every call.
static COVERAGE_POOL: Mutex<Vec<Coverage>> = Mutex::new(Vec::new());

pub(crate) struct CoverageGuard {
    inner: Option<Coverage>,
}

impl CoverageGuard {
    pub(crate) fn checkout() -> Self {
        let inner = COVERAGE_POOL
            .lock()
            .ok()
            .and_then(|mut pool| pool.pop())
            .unwrap_or_default();
        Self { inner: Some(inner) }
    }
}

impl std::ops::Deref for CoverageGuard {
    type Target = Coverage;
    fn deref(&self) -> &Self::Target {
        self.inner.as_ref().unwrap()
    }
}

impl std::ops::DerefMut for CoverageGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.inner.as_mut().unwrap()
    }
}

impl Drop for CoverageGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        if let Some(inner) = self.inner.take()
            && let Ok(mut pool) = COVERAGE_POOL.lock()
            && pool.len() < 2
        {
            pool.push(inner);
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

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct GlobalSnapshotKey {
    doc_id: u64,
    key: SnapshotKey,
}

pub(crate) struct BaseSnapshot {
    pub width: u16,
    pub height: u16,
    pub pixels: Vec<u8>,
}

const MAX_SNAPSHOT_CACHE_BYTES: usize = 64 * 1024 * 1024;
/// Bounds the list itself, which the byte budget doesn't count, and the scan a
/// lookup makes under the lock.
const MAX_SNAPSHOT_CACHE_ENTRIES: usize = 64;

struct GlobalSnapshotLru {
    entries: VecDeque<(GlobalSnapshotKey, Arc<BaseSnapshot>)>,
    recycled: Vec<Vec<u8>>,
    /// Total allocated `capacity()` across both `entries` and `recycled`.
    bytes: usize,
}

impl GlobalSnapshotLru {
    const fn new() -> Self {
        Self {
            entries: VecDeque::new(),
            recycled: Vec::new(),
            bytes: 0,
        }
    }
}

/// Single global LRU cache for base snapshots across all open documents.
/// Insert, byte accounting, and eviction happen atomically under this lock;
/// evicted allocations are dropped after releasing it.
static GLOBAL_SNAPSHOT_CACHE: Mutex<GlobalSnapshotLru> = Mutex::new(GlobalSnapshotLru::new());

struct SnapshotCacheOwner {
    doc_id: u64,
}

impl Drop for SnapshotCacheOwner {
    fn drop(&mut self) {
        let removed: Vec<Arc<BaseSnapshot>> = {
            let Ok(mut lru) = GLOBAL_SNAPSHOT_CACHE.lock() else {
                return;
            };
            let mut dropped = Vec::new();
            let mut i = 0;
            while i < lru.entries.len() {
                if lru.entries[i].0.doc_id == self.doc_id {
                    let (_, snap) = lru.entries.remove(i).unwrap();
                    lru.bytes = lru.bytes.saturating_sub(snap.pixels.capacity());
                    dropped.push(snap);
                } else {
                    i += 1;
                }
            }
            dropped
        };
        drop(removed);
    }
}

#[derive(Clone)]
pub(crate) struct SnapshotCache(Arc<SnapshotCacheOwner>);

impl Default for SnapshotCache {
    fn default() -> Self {
        Self(Arc::new(SnapshotCacheOwner {
            doc_id: next_doc_id(),
        }))
    }
}

impl SnapshotCache {
    pub(crate) fn get(&self, key: SnapshotKey) -> Option<Arc<BaseSnapshot>> {
        let full = GlobalSnapshotKey {
            doc_id: self.0.doc_id,
            key,
        };
        let mut lru = GLOBAL_SNAPSHOT_CACHE.lock().ok()?;
        let pos = lru.entries.iter().position(|(k, _)| *k == full)?;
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
        let taken = GLOBAL_SNAPSHOT_CACHE.lock().ok().and_then(|mut lru| {
            let pos = lru
                .recycled
                .iter()
                .position(|b| b.capacity() >= len && b.capacity() <= max_cap)?;
            let buf = lru.recycled.swap_remove(pos);
            lru.bytes = lru.bytes.saturating_sub(buf.capacity());
            Some(buf)
        });
        if let Some(mut buf) = taken {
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
        let full = GlobalSnapshotKey {
            doc_id: self.0.doc_id,
            key,
        };
        let mut dropped_snaps = Vec::new();
        let mut dropped_bufs = Vec::new();
        {
            let Ok(mut lru) = GLOBAL_SNAPSHOT_CACHE.lock() else {
                return;
            };
            if let Some(pos) = lru.entries.iter().position(|(k, _)| *k == full)
                && let Some((_, old)) = lru.entries.remove(pos)
            {
                lru.bytes = lru.bytes.saturating_sub(old.pixels.capacity());
                recycle_or_defer(&mut lru, old, cap, &mut dropped_snaps, &mut dropped_bufs);
            }
            while lru.entries.len() >= MAX_SNAPSHOT_CACHE_ENTRIES {
                let Some((_, old)) = lru.entries.pop_front() else {
                    break;
                };
                lru.bytes = lru.bytes.saturating_sub(old.pixels.capacity());
                recycle_or_defer(&mut lru, old, cap, &mut dropped_snaps, &mut dropped_bufs);
            }
            while lru.bytes + cap > MAX_SNAPSHOT_CACHE_BYTES {
                if let Some(buf) = lru.recycled.pop() {
                    lru.bytes = lru.bytes.saturating_sub(buf.capacity());
                    dropped_bufs.push(buf);
                } else if let Some((_, old)) = lru.entries.pop_front() {
                    lru.bytes = lru.bytes.saturating_sub(old.pixels.capacity());
                    recycle_or_defer(&mut lru, old, cap, &mut dropped_snaps, &mut dropped_bufs);
                } else {
                    break;
                }
            }
            lru.bytes += cap;
            lru.entries.push_back((full, value));
        }
        drop(dropped_snaps);
        drop(dropped_bufs);
    }
}

fn recycle_or_defer(
    lru: &mut GlobalSnapshotLru,
    old: Arc<BaseSnapshot>,
    incoming_cap: usize,
    dropped_snaps: &mut Vec<Arc<BaseSnapshot>>,
    dropped_bufs: &mut Vec<Vec<u8>>,
) {
    if lru.recycled.len() < 2 {
        match Arc::try_unwrap(old) {
            Ok(base) => {
                let cap = base.pixels.capacity();
                if cap <= 16 * 1024 * 1024
                    && lru.bytes + incoming_cap + cap <= MAX_SNAPSHOT_CACHE_BYTES
                {
                    lru.bytes += cap;
                    lru.recycled.push(base.pixels);
                } else {
                    dropped_bufs.push(base.pixels);
                }
            }
            Err(shared) => dropped_snaps.push(shared),
        }
    } else {
        dropped_snaps.push(old);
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

    /// Serialize unit tests that assert exact state of the process-wide caches.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn key(page: usize) -> SnapshotKey {
        SnapshotKey {
            page,
            region: [0; 4],
            edge: 1024,
        }
    }

    fn clear_global_caches() {
        if let Ok(mut lru) = GLOBAL_SNAPSHOT_CACHE.lock() {
            lru.entries.clear();
            lru.recycled.clear();
            lru.bytes = 0;
        }
        if let Ok(mut idle) = IDLE_SOURCE_CACHES.lock() {
            idle.clear();
        }
        if let Ok(mut cov) = COVERAGE_POOL.lock() {
            cov.clear();
        }
    }

    fn assert_snapshot_accounting() -> usize {
        let lru = GLOBAL_SNAPSHOT_CACHE.lock().unwrap();
        let actual: usize = lru
            .entries
            .iter()
            .map(|(_, v)| v.pixels.capacity())
            .chain(lru.recycled.iter().map(Vec::capacity))
            .sum();
        assert_eq!(
            lru.bytes, actual,
            "recorded bytes ({}) != actual retained bytes ({actual})",
            lru.bytes
        );
        assert!(
            actual <= MAX_SNAPSHOT_CACHE_BYTES,
            "retained bytes ({actual}) exceeded budget ({MAX_SNAPSHOT_CACHE_BYTES})"
        );
        actual
    }

    fn tiny_pdf() -> Arc<Pdf> {
        let content = "0 g BT /F 12 Tf 20 100 Td (Hello) Tj ET\n";
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 200] /Resources << /Font << /F 4 0 R >> >> >>".into(),
            "<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>".into(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ),
        ];
        let mut pdf = "%PDF-1.7\n".to_string();
        let mut xref = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
        for (i, object) in objects.iter().enumerate() {
            xref.push_str(&format!("{:010} 00000 n \n", pdf.len()));
            pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", i + 1));
        }
        pdf.push_str(&format!(
            "{xref}trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
            objects.len() + 1,
            pdf.len()
        ));
        Arc::new(Pdf::new(Arc::new(pdf.into_bytes())).unwrap())
    }

    #[test]
    fn snapshot_cache_respects_capacity_budget_with_recycled_buffers() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_global_caches();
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
            assert_snapshot_accounting();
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
        assert_snapshot_accounting();

        // Dropping the document removes its cached snapshots.
        let doc_id = cache.0.doc_id;
        drop(cache);
        let remaining = GLOBAL_SNAPSHOT_CACHE
            .lock()
            .unwrap()
            .entries
            .iter()
            .filter(|(key, _)| key.doc_id == doc_id)
            .count();
        assert_eq!(remaining, 0);
        assert_snapshot_accounting();
    }

    #[test]
    fn snapshot_cache_bounds_total_bytes_across_many_documents() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_global_caches();
        let caches: Vec<SnapshotCache> = (0..12).map(|_| SnapshotCache::default()).collect();
        let len = 10 * 1024 * 1024;
        for (i, cache) in caches.iter().enumerate() {
            cache.insert(
                key(i),
                Arc::new(BaseSnapshot {
                    width: 1024,
                    height: 2560,
                    pixels: vec![0u8; len],
                }),
            );
        }
        assert_snapshot_accounting();
        // Most recent document stayed cached; oldest document was evicted.
        assert!(caches.last().unwrap().get(key(11)).is_some());
        assert!(caches.first().unwrap().get(key(0)).is_none());
    }

    #[test]
    fn concurrent_inserts_into_one_document_keep_accounting_exact_and_bounded() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_global_caches();
        let cache = SnapshotCache::default();
        let len = 8 * 1024 * 1024;
        let threads: Vec<_> = (0..4)
            .map(|t| {
                let c = cache.clone();
                std::thread::spawn(move || {
                    for i in 0..16 {
                        let page = t * 100 + i;
                        let pixels = c.take_buffer(len);
                        c.insert(
                            key(page),
                            Arc::new(BaseSnapshot {
                                width: 1024,
                                height: 2048,
                                pixels,
                            }),
                        );
                        let _ = c.get(key(page));
                    }
                })
            })
            .collect();
        for h in threads {
            h.join().unwrap();
        }
        let retained = assert_snapshot_accounting();
        assert!(retained > 0 && retained <= MAX_SNAPSHOT_CACHE_BYTES);
    }

    #[test]
    fn just_hit_snapshot_survives_other_documents_insert() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_global_caches();
        let doc_a = SnapshotCache::default();
        let doc_b = SnapshotCache::default();
        let len = 16 * 1024 * 1024;
        // Fill the 64 MiB budget: A(0), B(0), B(1), B(2).
        doc_a.insert(
            key(0),
            Arc::new(BaseSnapshot {
                width: 2048,
                height: 2048,
                pixels: vec![0u8; len],
            }),
        );
        for page in 0..3 {
            doc_b.insert(
                key(page),
                Arc::new(BaseSnapshot {
                    width: 2048,
                    height: 2048,
                    pixels: vec![0u8; len],
                }),
            );
        }
        // Hit A(0), refreshing its global recency ahead of B(0..3).
        assert!(doc_a.get(key(0)).is_some());
        // B inserts a new 16 MiB page: must evict B(0), NOT the just-hit A(0).
        doc_b.insert(
            key(3),
            Arc::new(BaseSnapshot {
                width: 2048,
                height: 2048,
                pixels: vec![0u8; len],
            }),
        );
        assert_snapshot_accounting();
        assert!(
            doc_a.get(key(0)).is_some(),
            "just-hit snapshot in doc A was evicted by doc B's insert"
        );
        assert!(
            doc_b.get(key(0)).is_none(),
            "oldest snapshot in doc B should have been evicted first"
        );
    }

    #[test]
    fn source_cache_hits_across_ten_renders_and_two_documents() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_global_caches();
        let pool_a = SourceCachePool::new(tiny_pdf());
        let pool_b = SourceCachePool::new(tiny_pdf());

        // Single document rendered 10 times sequentially keeps reusing its warm cache.
        for i in 0..10 {
            let mut guard = pool_a.checkout();
            if i == 0 {
                assert_eq!(guard.render_calls, 0);
            } else {
                assert_eq!(
                    guard.render_calls, i,
                    "source cache missed on render {i} of single document"
                );
            }
            guard.with_render(0, |_page, _cache| {});
        }

        // Second document rendered 4 times must not evict doc A when only 2 docs are open.
        for j in 0..4 {
            let mut guard = pool_b.checkout();
            assert_eq!(guard.render_calls, j);
            guard.with_render(0, |_page, _cache| {});
        }
        {
            let guard = pool_a.checkout();
            assert_eq!(
                guard.render_calls, 10,
                "doc A's source cache was evicted by 4 renders of doc B"
            );
        }

        // Opening 6 distinct documents bounds global idle caches to MAX_GLOBAL_IDLE_SOURCE_CACHES.
        let extras: Vec<SourceCachePool> =
            (0..6).map(|_| SourceCachePool::new(tiny_pdf())).collect();
        for p in &extras {
            let mut g = p.checkout();
            g.with_render(0, |_, _| {});
        }
        assert!(IDLE_SOURCE_CACHES.lock().unwrap().len() <= MAX_GLOBAL_IDLE_SOURCE_CACHES);
    }

    #[test]
    fn alternating_tall_and_short_renders_keep_warm_coverage_bands() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_global_caches();
        let tall_h: u32 = 2048;
        let short_h: u32 = 128;
        let tall_bands = (tall_h as usize).div_ceil(crate::coverage::ROWS);
        assert!(tall_bands >= 16);

        // Warm all 16 bands with heap allocations.
        {
            let mut cov = CoverageGuard::checkout();
            cov.reset_snapshot(1024, tall_h);
            assert_eq!(cov.bands.len(), tall_bands);
            for band in &mut cov.bands {
                band.runs.push([0, 10, crate::coverage::SOLID, 0xFF0000FF]);
            }
        }
        // Short render (1 band) must not destroy the other 15 warmed bands.
        {
            let mut cov = CoverageGuard::checkout();
            cov.reset_snapshot(1024, short_h);
            assert_eq!(cov.bands.len(), 1);
        }
        // Subsequent tall render gets all 16 warmed bands back with capacity intact.
        {
            let mut cov = CoverageGuard::checkout();
            cov.reset_snapshot(1024, tall_h);
            assert_eq!(cov.bands.len(), tall_bands);
            for (i, band) in cov.bands.iter().enumerate() {
                assert!(
                    band.runs.capacity() > 0,
                    "tall band {i} lost its warmed allocation after a short render"
                );
            }
        }
    }

    fn many_simple_pages_with_heavy_tail_pdf(warm_pages: usize, tail_rects: usize) -> Arc<Pdf> {
        // Pages:
        // - 0..warm_pages: fast simple pages
        // - warm_pages: heavy simple page (for mid-build cancellation)
        // - warm_pages + 1: fast simple page (for non-cancelled rotation check)
        // - warm_pages + 2: complex page with ExtGState (`gs`)
        let total = warm_pages + 3;
        let mut objects: Vec<String> = Vec::with_capacity(3 + total * 2);
        let kids: String = (0..total)
            .map(|i| format!("{} 0 R", 4 + i * 2))
            .collect::<Vec<_>>()
            .join(" ");
        objects.push("<< /Type /Catalog /Pages 2 0 R >>".to_string());
        objects.push(format!(
            "<< /Type /Pages /Kids [{kids}] /Count {total} /MediaBox [0 0 200 200] \
             /Resources << /Font << /F 3 0 R >> /ExtGState << /GA << /ca 0.5 >> >> >> >>"
        ));
        objects.push("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string());

        let mut heavy = String::with_capacity(tail_rects * 22);
        heavy.push_str("0.2 0.4 0.6 rg\n");
        for i in 0..tail_rects {
            let x = (i * 7) % 190;
            let y = (i * 11) % 190;
            heavy.push_str(&format!("{x} {y} 4 4 re f\n"));
        }

        for i in 0..total {
            let page_obj = 4 + i * 2;
            let content_obj = page_obj + 1;
            objects.push(format!(
                "<< /Type /Page /Parent 2 0 R /Contents {content_obj} 0 R >>"
            ));
            let content = if i == warm_pages {
                heavy.clone()
            } else if i == warm_pages + 2 {
                "q /GA gs 0.9 0.2 0.1 rg 10 20 80 80 re f Q\n".to_string()
            } else {
                format!("0 g BT /F 12 Tf 20 100 Td (Page {i}) Tj ET\n20 20 40 40 re f\n")
            };
            objects.push(format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ));
        }

        let mut pdf = "%PDF-1.7\n".to_string();
        let mut xref = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
        for (i, object) in objects.iter().enumerate() {
            xref.push_str(&format!("{:010} 00000 n \n", pdf.len()));
            pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", i + 1));
        }
        pdf.push_str(&format!(
            "{xref}trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
            objects.len() + 1,
            pdf.len()
        ));
        Arc::new(Pdf::new(Arc::new(pdf.into_bytes())).unwrap())
    }

    #[test]
    fn cancelled_miss_preserves_warm_snapshot_cache() {
        use std::sync::Barrier;
        use std::time::{Duration, Instant};

        let pdf = many_simple_pages_with_heavy_tail_pdf(MAX_SNAPSHOT_PAGES, 120_000);
        let mut cache = OwnedSourceCache::new(pdf);

        // Warm all MAX_SNAPSHOT_PAGES entries and record each cached BuiltPage address.
        let mut warm_ptrs = Vec::with_capacity(MAX_SNAPSHOT_PAGES);
        for i in 0..MAX_SNAPSHOT_PAGES {
            let (page, _, _) = cache
                .snapshot_drawing_cancellable(i, None)
                .unwrap()
                .expect("warm page should be simple");
            warm_ptrs.push(page as *const BuiltPage as usize);
        }
        assert_eq!(cache.snapshot_pages.len(), MAX_SNAPSHOT_PAGES);
        assert_eq!(cache.interpreted_pages.len(), MAX_SNAPSHOT_PAGES);
        let glyph_gen_before = cache.snapshot_glyphs.generation();

        // Start a miss on page MAX_SNAPSHOT_PAGES and cancel it mid-build.
        let mut cancelled_mid_build = false;
        for delay_ms in [2_u64, 5, 10, 20, 40] {
            let cancel = Arc::new(AtomicBool::new(false));
            let barrier = Arc::new(Barrier::new(2));
            let cancel_bg = Arc::clone(&cancel);
            let barrier_bg = Arc::clone(&barrier);
            let handle = std::thread::spawn(move || {
                barrier_bg.wait();
                std::thread::sleep(Duration::from_millis(delay_ms));
                cancel_bg.store(true, Ordering::Relaxed);
            });
            barrier.wait();
            let started = Instant::now();
            let res = cache.snapshot_drawing_cancellable(MAX_SNAPSHOT_PAGES, Some(&cancel));
            handle.join().unwrap();
            if res.is_err() && started.elapsed() >= Duration::from_micros(500) {
                cancelled_mid_build = true;
                break;
            }
            if res.is_ok() {
                panic!("heavy tail page finished before {delay_ms}ms cancel fired");
            }
        }
        assert!(
            cancelled_mid_build,
            "failed to trigger a mid-build cancellation"
        );

        // A complex page that bypasses simple building must not wipe warm simple pages either.
        assert!(
            cache
                .snapshot_drawing_cancellable(MAX_SNAPSHOT_PAGES + 2, None)
                .unwrap()
                .is_none()
        );

        // All warm pages, glyphs, and interpreter state must remain intact and
        // be served from the exact same cached entries.
        assert_eq!(
            cache.snapshot_pages.len(),
            MAX_SNAPSHOT_PAGES,
            "cancelled miss wiped warm snapshot_pages"
        );
        assert_eq!(
            cache.interpreted_pages.len(),
            MAX_SNAPSHOT_PAGES,
            "cancelled miss wiped warm interpreted_pages"
        );
        assert_eq!(
            cache.snapshot_glyphs.generation(),
            glyph_gen_before,
            "cancelled miss cleared warm snapshot_glyphs"
        );
        for (i, &expected_ptr) in warm_ptrs.iter().enumerate() {
            assert!(
                cache.snapshot_pages.contains_key(&i),
                "warm page {i} was evicted by a cancelled miss"
            );
            let (page, _, _) = cache
                .snapshot_drawing_cancellable(i, None)
                .unwrap()
                .expect("warm page should still be simple");
            assert_eq!(
                page as *const BuiltPage as usize, expected_ptr,
                "warm page {i} was re-parsed instead of served from cache"
            );
        }

        // A non-cancelled miss on a simple page still rotates cleanly and enforces the cap.
        let fast_miss = MAX_SNAPSHOT_PAGES + 1;
        assert!(
            cache
                .snapshot_drawing_cancellable(fast_miss, None)
                .unwrap()
                .is_some()
        );
        assert_eq!(cache.snapshot_pages.len(), 1);
        assert!(cache.snapshot_pages.contains_key(&fast_miss));
        assert_ne!(cache.snapshot_glyphs.generation(), glyph_gen_before);
    }

    #[test]
    fn failed_render_and_interpreter_preserve_warm_caches() {
        let pdf = many_simple_pages_with_heavy_tail_pdf(MAX_SNAPSHOT_PAGES, 10);
        let mut cache = OwnedSourceCache::new(pdf);

        // Warm render cache to MAX_SNAPSHOT_PAGES.
        for i in 0..MAX_SNAPSHOT_PAGES {
            cache.with_render(i, |_page, _rc| {});
        }
        assert_eq!(cache.rendered_pages.len(), MAX_SNAPSHOT_PAGES);
        assert_eq!(cache.render_calls, MAX_SNAPSHOT_PAGES);

        // Failed miss on full render cache leaves warm state intact.
        let err = cache.try_with_render(MAX_SNAPSHOT_PAGES, |_page, _rc| Err::<(), ()>(()));
        assert!(err.is_err());
        assert_eq!(cache.rendered_pages.len(), MAX_SNAPSHOT_PAGES);
        assert_eq!(cache.render_calls, MAX_SNAPSHOT_PAGES);
        for i in 0..MAX_SNAPSHOT_PAGES {
            assert!(cache.rendered_pages.contains(&i));
        }

        // Reach MAX_RENDER_CACHE_CALLS on warm pages, then fail: must not reset.
        while cache.render_calls < MAX_RENDER_CACHE_CALLS {
            cache.with_render(0, |_page, _rc| {});
        }
        assert_eq!(cache.render_calls, MAX_RENDER_CACHE_CALLS);
        let err = cache.try_with_render(0, |_page, _rc| Err::<(), ()>(()));
        assert!(err.is_err());
        assert_eq!(cache.render_calls, MAX_RENDER_CACHE_CALLS);
        assert_eq!(cache.rendered_pages.len(), MAX_SNAPSHOT_PAGES);

        // Succeeding rotates cleanly to the new page.
        cache
            .try_with_render(MAX_SNAPSHOT_PAGES, |_page, _rc| Ok::<(), ()>(()))
            .unwrap();
        assert_eq!(cache.rendered_pages.len(), 1);
        assert!(cache.rendered_pages.contains(&MAX_SNAPSHOT_PAGES));
        assert_eq!(cache.render_calls, 1);

        // Warm interpreter cache to MAX_SNAPSHOT_PAGES.
        for i in 0..MAX_SNAPSHOT_PAGES {
            cache.with_interpreter(i, |_page, _ic, _h| {});
        }
        assert_eq!(cache.interpreted_pages.len(), MAX_SNAPSHOT_PAGES);

        // Failed miss on full interpreter cache leaves warm state intact.
        let err =
            cache.try_with_interpreter(MAX_SNAPSHOT_PAGES, |_page, _ic, _h| Err::<(), ()>(()));
        assert!(err.is_err());
        assert_eq!(cache.interpreted_pages.len(), MAX_SNAPSHOT_PAGES);
        for i in 0..MAX_SNAPSHOT_PAGES {
            assert!(cache.interpreted_pages.contains(&i));
        }

        // Succeeding rotates cleanly to the new page.
        cache
            .try_with_interpreter(MAX_SNAPSHOT_PAGES, |_page, _ic, _h| Ok::<(), ()>(()))
            .unwrap();
        assert_eq!(cache.interpreted_pages.len(), 1);
        assert!(cache.interpreted_pages.contains(&MAX_SNAPSHOT_PAGES));
    }
}
