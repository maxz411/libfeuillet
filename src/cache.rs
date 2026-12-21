//! Persistent caches and reusable CPU render contexts that outlive a single
//! frame or snapshot without changing the public API.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::build::{Drawing, Page as BuiltPage};
use crate::coverage::{Coverage, GlyphCache};
use hayro::vello_cpu::{RenderContext, RenderSettings, Resources};
use hayro_interpret::font::HintingCache;
use hayro_interpret::hayro_syntax::Pdf;
use hayro_interpret::hayro_syntax::content::ops::TypedInstruction;
use hayro_interpret::hayro_syntax::page::Page;
use hayro_interpret::{InterpreterCache, RenderContent};
use rustc_hash::FxHashMap;

const MAX_SNAPSHOT_PAGES: usize = 24;

/// Quick byte check to avoid parsing a complex page into `build::Page` only to
/// discard it on an image, shading, pattern, or ExtGState operator.
fn stream_has_complex_ops(bytes: &[u8]) -> bool {
    bytes
        .windows(2)
        .any(|w| matches!(w, b"Do" | b"gs" | b"sh" | b"BI" | b"Tr"))
}

fn stream_has_stroked_text(page: &Page<'_>) -> bool {
    if let Some(bytes) = page.page_stream()
        && !bytes.windows(2).any(|w| w == b"Tr" || w == b"Do")
    {
        return false;
    }
    let resources = page.resources();
    let mut ops = page.typed_operations();
    while let Some(op) = ops.next() {
        match op {
            TypedInstruction::TextRenderingMode(r) if matches!(r.0.as_i64(), 1 | 2 | 5 | 6) => {
                return true;
            }
            TypedInstruction::XObject(x) => {
                if let Some(stream) = resources.get_x_object(x.0)
                    && stream
                        .dict()
                        .get::<hayro_interpret::hayro_syntax::object::Name<'_>>(
                            hayro_interpret::hayro_syntax::object::dict::keys::SUBTYPE,
                        )
                        .is_some_and(|n| {
                            n.as_ref() == hayro_interpret::hayro_syntax::object::dict::keys::FORM
                        })
                    && stream
                        .decoded()
                        .is_ok_and(|d| d.windows(2).any(|w| w == b"Tr"))
                {
                    return true;
                }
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
    interpreter: InterpreterCache<'static>,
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
            interpreter: InterpreterCache::new(),
            hinting: HintingCache::new(),
            snapshot_pages: FxHashMap::default(),
            snapshot_glyphs: GlyphCache::default(),
            snapshot_coverage: Coverage::default(),
            pdf,
        }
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
            }
            // SAFETY: `self.pdf` is heap-stable behind `Arc` and dropped after
            // `self.interpreter`.
            let pdf: &'static Pdf = unsafe { &*Arc::as_ptr(&self.pdf) };
            let page = &pdf.pages()[index];
            let drawing = if page.page_stream().is_some_and(stream_has_complex_ops) {
                Drawing::Full {
                    stroked_text: stream_has_stroked_text(page),
                }
            } else {
                BuiltPage::read_content(pdf, index, &self.interpreter, RenderContent::PAGE)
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
            && pool.len() < 4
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

    /// Reuses an already-faulted evicted pixel buffer when available, avoiding
    /// OS `vm_allocate` + page-fault overhead on consecutive cold snapshots.
    pub(crate) fn take_buffer(&self, len: usize) -> Vec<u8> {
        if let Ok(mut lru) = self.0.lock()
            && let Some(pos) = lru.recycled.iter().position(|b| b.capacity() >= len)
        {
            let mut buf = lru.recycled.swap_remove(pos);
            buf.resize(len, 0);
            return buf;
        }
        vec![0u8; len]
    }

    pub(crate) fn insert(&self, key: SnapshotKey, value: Arc<BaseSnapshot>) {
        let size = value.pixels.len();
        if size > MAX_SNAPSHOT_CACHE_BYTES {
            return;
        }
        let Ok(mut lru) = self.0.lock() else {
            return;
        };
        if let Some(pos) = lru.entries.iter().position(|(k, _)| *k == key)
            && let Some((_, old)) = lru.entries.remove(pos)
        {
            lru.bytes = lru.bytes.saturating_sub(old.pixels.len());
            recycle_buffer(&mut lru.recycled, old);
        }
        while (lru.bytes + size > MAX_SNAPSHOT_CACHE_BYTES
            || lru.entries.len() >= MAX_SNAPSHOT_CACHE_ENTRIES)
            && let Some((_, old)) = lru.entries.pop_front()
        {
            lru.bytes = lru.bytes.saturating_sub(old.pixels.len());
            recycle_buffer(&mut lru.recycled, old);
        }
        lru.bytes += size;
        lru.entries.push_back((key, value));
    }
}

fn recycle_buffer(recycled: &mut Vec<Vec<u8>>, old: Arc<BaseSnapshot>) {
    if recycled.len() < 2
        && let Ok(base) = Arc::try_unwrap(old)
        && base.pixels.capacity() <= 16 * 1024 * 1024
    {
        recycled.push(base.pixels);
    }
}

/// Reusable `vello_cpu::RenderContext` + `Resources` to avoid spawning worker
/// thread pools and reallocating internal buffers on every snapshot or frame.
pub(crate) struct ReusableContext {
    pub ctx: RenderContext,
    pub resources: Resources,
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
                    resources: Resources::new(),
                }
            });
        Self {
            pool,
            inner: Some(inner),
        }
    }

    pub(crate) fn parts(&mut self) -> (&mut RenderContext, &mut Resources) {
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
