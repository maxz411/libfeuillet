//! Zero-copy base byte storage (owned or caller-borrowed) and a reusable tail
//! arena for incremental PDF updates.

use std::mem::ManuallyDrop;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use hayro_interpret::hayro_syntax::PdfData;

/// Caller-owned immutable bytes (such as an `mmap`'d PDF file) kept alive
/// until every [`Document`](crate::Document), [`Renderer`](crate::Renderer),
/// and [`HitTester`](crate::HitTester) referencing them has dropped.
pub(crate) struct BorrowedBytes {
    ptr: NonNull<u8>,
    len: usize,
    armed: AtomicBool,
    release: Option<Box<dyn FnOnce() + Send + Sync>>,
}

// SAFETY: The caller guarantees `[ptr, ptr + len)` is immutable and readable
// from any thread until `release` is invoked once in `Drop`.
unsafe impl Send for BorrowedBytes {}
unsafe impl Sync for BorrowedBytes {}

impl BorrowedBytes {
    /// Wraps `[ptr, ptr + len)` with a `release` callback that only fires on
    /// drop once [`Self::arm`] has been called.
    ///
    /// # Safety
    /// `ptr` must point to `len` readable, immutable bytes valid until
    /// `release` is invoked (or until this value is dropped if never armed).
    pub(crate) unsafe fn new(
        ptr: NonNull<u8>,
        len: usize,
        release: Box<dyn FnOnce() + Send + Sync>,
    ) -> Self {
        Self {
            ptr,
            len,
            armed: AtomicBool::new(false),
            release: Some(release),
        }
    }

    /// Commits ownership transfer so `release` will run when the final `Arc`
    /// referencing this allocation drops.
    pub(crate) fn arm(&self) {
        self.armed.store(true, Ordering::Release);
    }
}

impl AsRef<[u8]> for BorrowedBytes {
    fn as_ref(&self) -> &[u8] {
        if self.len == 0 {
            &[]
        } else {
            // SAFETY: caller contract guarantees `[ptr, ptr + len)` is readable
            // and immutable while this `BorrowedBytes` is alive.
            unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
        }
    }
}

impl Drop for BorrowedBytes {
    fn drop(&mut self) {
        if self.armed.load(Ordering::Acquire)
            && let Some(release) = self.release.take()
        {
            release();
        }
    }
}

struct TailSlab {
    /// Heap allocation originally owned by a `Vec<u8>` of capacity `cap`.
    /// Bytes `[end, cap)` are written only by the sole `AppendArena` owner into
    /// regions strictly past every live `TailView`.
    ptr: NonNull<u8>,
    cap: usize,
    /// Number of live `TailView`s referencing slices in this slab.
    /// Incremented on view creation, decremented with `Ordering::Release` on
    /// drop, and checked with `Ordering::Acquire` before rewinding to 0.
    views: AtomicUsize,
}

// SAFETY: `TailSlab` owns its allocation via `Arc`. Concurrent readers only
// access disjoint immutable sub-slices `[start, start + len)` via `TailView`.
// The sole writer (`AppendArena`) writes only into `[end, cap)`, strictly past
// all live views; rewinding `end` to 0 requires observing `views == 0` with
// `Ordering::Acquire`, synchronizing with every prior `TailView::drop`.
unsafe impl Send for TailSlab {}
unsafe impl Sync for TailSlab {}

impl TailSlab {
    fn with_capacity(cap: usize) -> Self {
        let mut buf = ManuallyDrop::new(Vec::<u8>::with_capacity(cap));
        let cap = buf.capacity();
        let ptr = NonNull::new(buf.as_mut_ptr()).expect("Vec pointer is non-null");
        Self {
            ptr,
            cap,
            views: AtomicUsize::new(0),
        }
    }
}

impl Drop for TailSlab {
    fn drop(&mut self) {
        // SAFETY: `TailSlab` drops only when the final `Arc<TailSlab>` drops,
        // so no `AppendArena` or `TailView` references this allocation. `ptr`
        // and `cap` came directly from `Vec<u8>`, and `u8` has no drop glue.
        unsafe {
            drop(Vec::from_raw_parts(self.ptr.as_ptr(), 0, self.cap));
        }
    }
}

/// An immutable sub-slice `[start, start + len)` of a [`TailSlab`] holding one
/// incremental PDF revision.
///
/// Stays valid and unchanged while later updates are appended to the arena,
/// including across threads.
pub(crate) struct TailView {
    slab: Arc<TailSlab>,
    start: usize,
    len: usize,
}

impl AsRef<[u8]> for TailView {
    fn as_ref(&self) -> &[u8] {
        if self.len == 0 {
            &[]
        } else {
            // SAFETY: `self.start + self.len <= self.slab.cap`, every byte in
            // `[start, start + len)` was initialized before construction, and
            // `views >= 1` prevents `AppendArena` from rewinding over it.
            unsafe { std::slice::from_raw_parts(self.slab.ptr.as_ptr().add(self.start), self.len) }
        }
    }
}

impl Drop for TailView {
    fn drop(&mut self) {
        // `Release` publishes all prior reads from `[start, start + len)` so
        // the writer's `Acquire` load observing `0` happens-after them.
        self.slab.views.fetch_sub(1, Ordering::Release);
    }
}

impl From<TailView> for PdfData {
    fn from(view: TailView) -> Self {
        Self::from(Arc::new(view))
    }
}

/// Reusable append-only tail arena for incremental PDF updates placed at
/// virtual offsets `>= base_len`.
///
/// The base PDF bytes live separately (owned `Vec<u8>` or caller-borrowed
/// `mmap`) and are never copied on open or when rotating tail slabs while older
/// [`Renderer`](crate::Renderer) handles are alive.
pub(crate) struct AppendArena {
    base_len: usize,
    slab: Option<Arc<TailSlab>>,
    end: usize,
    tail_capacity: usize,
}

impl AppendArena {
    /// Default tail slab size (4 MiB), allocated lazily on the first update.
    pub(crate) const TAIL_CAPACITY: usize = 4 * 1024 * 1024;

    /// Creates a lazy tail arena anchored at `base_len` (no allocation until
    /// the first update is written).
    pub(crate) fn new(base_len: usize) -> Self {
        Self::with_tail_capacity(base_len, Self::TAIL_CAPACITY)
    }

    fn with_tail_capacity(base_len: usize, tail_capacity: usize) -> Self {
        Self {
            base_len,
            slab: None,
            end: 0,
            tail_capacity,
        }
    }

    /// Capacity of the active tail slab in bytes (`0` before the first update).
    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.slab.as_ref().map_or(0, |s| s.cap)
    }

    /// Active tail slab pointer, for tests asserting reuse without reallocation.
    #[cfg(test)]
    pub(crate) fn slab_ptr(&self) -> Option<*const u8> {
        self.slab.as_ref().map(|s| s.ptr.as_ptr() as *const u8)
    }

    /// Reclaims tail space if free, invokes `build(virtual_offset)` with the
    /// exact virtual byte offset where the update will sit, and returns the
    /// [`TailView`] together with that virtual offset.
    ///
    /// If the generated bytes exceed the remaining tail, the arena rewinds to
    /// `base_len` (reusing the active slab if free, otherwise allocating a
    /// fresh tail slab without touching the base) and calls `build(base_len)`
    /// once more so offsets inside the update match its final placement.
    pub(crate) fn append_with(
        &mut self,
        mut build: impl FnMut(usize) -> Vec<u8>,
    ) -> (TailView, usize) {
        self.try_reclaim();
        let offset = self.base_len + self.end;
        let bytes = build(offset);
        if self.slab.is_some() && self.fits(bytes.len()) {
            return self.write_in_place(&bytes);
        }

        if self.end == 0 {
            // Already built for `base_len`; allocating/growing preserves offset.
            self.alloc_fresh(bytes.len());
            return self.write_in_place(&bytes);
        }

        if !(self.try_reclaim() && self.fits(bytes.len())) {
            self.alloc_fresh(bytes.len());
        }
        let bytes = build(self.base_len);
        if !self.fits(bytes.len()) {
            // `self.end` is 0 (`base_len`), so growing preserves the rebuilt offset.
            self.alloc_fresh(bytes.len());
        }
        self.write_in_place(&bytes)
    }

    /// The virtual offset the next [`Self::append_with`] writes at if
    /// `releasing` live tail views are dropped first and nothing else changes.
    pub(crate) fn next_offset(&self, releasing: usize) -> usize {
        match &self.slab {
            None => self.base_len,
            Some(slab) if slab.views.load(Ordering::Acquire) <= releasing => self.base_len,
            Some(_) => self.base_len + self.end,
        }
    }

    fn try_reclaim(&mut self) -> bool {
        // `Acquire` synchronizes with `TailView::drop`'s `Release` decrement,
        // ensuring all prior reads happen-before any write after rewinding `end`.
        if let Some(slab) = &self.slab
            && slab.views.load(Ordering::Acquire) == 0
        {
            self.end = 0;
            return true;
        }
        false
    }

    fn alloc_fresh(&mut self, min_tail: usize) {
        let tail = if min_tail <= self.tail_capacity {
            self.tail_capacity
        } else {
            min_tail
                .checked_add(self.tail_capacity)
                .expect("arena capacity overflow")
        };
        self.slab = Some(Arc::new(TailSlab::with_capacity(tail)));
        self.end = 0;
    }

    fn fits(&self, len: usize) -> bool {
        let Some(slab) = &self.slab else {
            return false;
        };
        self.end
            .checked_add(len)
            .is_some_and(|new_end| new_end <= slab.cap)
    }

    fn write_in_place(&mut self, bytes: &[u8]) -> (TailView, usize) {
        debug_assert!(self.fits(bytes.len()));
        let slab = self.slab.as_ref().expect("slab allocated before write");
        let start = self.end;
        let new_end = start + bytes.len();
        if !bytes.is_empty() {
            // SAFETY:
            // - `self.fits(bytes.len())` guarantees `[start, new_end)` is
            //   within `[0, slab.cap)`.
            // - `&mut self` serializes all writes to the active slab.
            // - Every live `TailView` on this slab covers `[v.start, v.end)`
            //   with `v.end <= start` (`self.end` only moves forward while any
            //   view is alive, and only rewinds to 0 after `try_reclaim`
            //   observes `views == 0` with `Acquire`).
            unsafe {
                ptr::copy_nonoverlapping(bytes.as_ptr(), slab.ptr.as_ptr().add(start), bytes.len());
            }
        }
        self.end = new_end;
        let prev = slab.views.fetch_add(1, Ordering::Relaxed);
        if prev > isize::MAX as usize {
            std::process::abort();
        }
        let view = TailView {
            slab: Arc::clone(slab),
            start,
            len: bytes.len(),
        };
        (view, self.base_len + start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn bytes(b: &[u8]) -> impl FnMut(usize) -> Vec<u8> + '_ {
        |_| b.to_vec()
    }

    #[test]
    fn views_stay_intact_across_appends_and_fallback() {
        let base_len = 16;
        let mut arena = AppendArena::with_tail_capacity(base_len, 16);
        // Lazy: no slab allocated until first append.
        assert!(arena.slab_ptr().is_none());

        let (v1, off1) = arena.append_with(bytes(b"11111111"));
        assert_eq!(off1, 16);
        assert_eq!(v1.as_ref(), b"11111111");
        let slab1 = arena.slab_ptr().unwrap();

        let (v2, off2) = arena.append_with(bytes(b"22222222"));
        assert_eq!(off2, 24);
        assert_eq!(v1.as_ref(), b"11111111");
        assert_eq!(v2.as_ref(), b"22222222");
        assert_eq!(arena.slab_ptr().unwrap(), slab1);

        // Tail is full while v1 and v2 are still alive -> fresh tail slab at base_len.
        let (v3, off3) = arena.append_with(bytes(b"33333333"));
        assert_eq!(off3, 16);
        assert_ne!(arena.slab_ptr().unwrap(), slab1);
        assert_eq!(v3.as_ref(), b"33333333");

        // Earlier views remain intact on the old slab.
        assert_eq!(v1.as_ref(), b"11111111");
        assert_eq!(v2.as_ref(), b"22222222");

        // Appending bytes borrowed from an older live view on the same slab is safe.
        let (v4, off4) = arena.append_with(bytes(v3.as_ref()));
        assert_eq!(off4, 24);
        assert_eq!(v4.as_ref(), b"33333333");
        assert_eq!(v3.as_ref(), b"33333333");
    }

    #[test]
    fn reuses_tail_without_realloc_when_views_drop() {
        let base_len = 12;
        let mut arena = AppendArena::with_tail_capacity(base_len, 16);
        let mut initial_ptr = None;

        for i in 0..20u8 {
            let mut seen_offset = 0;
            let (view, off) = arena.append_with(|o| {
                seen_offset = o;
                vec![b'a' + (i % 26); 12]
            });
            let ptr = arena.slab_ptr().unwrap();
            let expected_ptr = *initial_ptr.get_or_insert(ptr);
            assert_eq!(seen_offset, base_len);
            assert_eq!(off, base_len);
            assert_eq!(ptr, expected_ptr);
            assert_eq!(view.as_ref(), vec![b'a' + (i % 26); 12].as_slice());
        }
    }

    #[test]
    fn append_with_rebuilds_with_exact_offset_on_wrap_and_overflow() {
        let base_len = 10;
        let mut arena = AppendArena::with_tail_capacity(base_len, 16);

        // Fill 10 of 16 bytes and keep v1 alive.
        let (v1, off1) = arena.append_with(bytes(b"AAAAAAAAAA"));
        assert_eq!(off1, 10);
        let slab1 = arena.slab_ptr().unwrap();

        // Next update needs 10 bytes (> 6 remaining) while v1 is alive:
        // sees 20 first, then allocates fresh tail slab and rebuilds for base_len (10).
        let mut offsets = Vec::new();
        let (v2, off2) = arena.append_with(|off| {
            offsets.push(off);
            format!("OFF={off:06}").into_bytes()
        });
        assert_eq!(offsets, vec![20, 10]);
        assert_eq!(off2, 10);
        assert_ne!(arena.slab_ptr().unwrap(), slab1);
        assert_eq!(v2.as_ref(), b"OFF=000010");
        assert_eq!(v1.as_ref(), b"AAAAAAAAAA");

        // Oversized update when already at base_len builds only once.
        drop(v2);
        let mut big_offsets = Vec::new();
        let (v3, off3) = arena.append_with(|off| {
            big_offsets.push(off);
            vec![b'X'; 40]
        });
        assert_eq!(big_offsets, vec![10]);
        assert_eq!(off3, 10);
        assert_eq!(v3.as_ref(), &[b'X'; 40]);
    }

    #[test]
    fn empty_base_and_zero_tail_and_empty_append() {
        let mut arena = AppendArena::with_tail_capacity(0, 0);

        let (v0, off0) = arena.append_with(bytes(b""));
        assert_eq!(off0, 0);
        assert!(v0.as_ref().is_empty());

        let (v1, off1) = arena.append_with(bytes(b"hello"));
        assert_eq!(off1, 0);
        assert_eq!(v1.as_ref(), b"hello");

        let (v2, off2) = arena.append_with(bytes(b"world"));
        assert_eq!(off2, 0);
        assert_eq!(v1.as_ref(), b"hello");
        assert_eq!(v2.as_ref(), b"world");
    }

    #[test]
    fn borrowed_bytes_release_respects_armed_and_arc_lifetime() {
        struct SendBacking(*mut [u8; 4]);
        unsafe impl Send for SendBacking {}
        unsafe impl Sync for SendBacking {}

        let backing = Box::into_raw(Box::new([1u8, 2, 3, 4]));
        let releases = Arc::new(AtomicUsize::new(0));

        // Unarmed drop does not call release.
        {
            let r = Arc::clone(&releases);
            let b = unsafe {
                BorrowedBytes::new(
                    NonNull::new(backing.cast::<u8>()).unwrap(),
                    4,
                    Box::new(move || {
                        r.fetch_add(1, Ordering::SeqCst);
                    }),
                )
            };
            assert_eq!(b.as_ref(), &[1, 2, 3, 4]);
        }
        assert_eq!(releases.load(Ordering::SeqCst), 0);

        // Armed drop calls release exactly once, only after the last Arc clone drops.
        let r = Arc::clone(&releases);
        let send_backing = SendBacking(backing);
        let release: Box<dyn FnOnce() + Send + Sync> = Box::new(move || {
            let owned = send_backing;
            // Reclaim backing allocation inside release callback.
            unsafe {
                drop(Box::from_raw(owned.0));
            }
            r.fetch_add(1, Ordering::SeqCst);
        });
        let b = Arc::new(unsafe {
            BorrowedBytes::new(NonNull::new(backing.cast::<u8>()).unwrap(), 4, release)
        });
        b.arm();
        let b2 = Arc::clone(&b);
        drop(b);
        assert_eq!(releases.load(Ordering::SeqCst), 0);
        assert_eq!((*b2).as_ref(), &[1, 2, 3, 4]);
        drop(b2);
        assert_eq!(releases.load(Ordering::SeqCst), 1);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn concurrent_readers_across_appends_reuse_and_fallback() {
        use std::sync::mpsc;
        use std::thread;

        let base_len = 64;
        let mut arena = AppendArena::with_tail_capacity(base_len, 48);

        let (tx, rx) = mpsc::channel::<(TailView, usize, u8)>();

        let reader = thread::spawn(move || {
            for (view, expected_offset, marker) in rx {
                assert!(expected_offset >= base_len);
                let slice = view.as_ref();
                assert_eq!(slice.len(), 16);
                assert!(slice.iter().all(|&b| b == marker));
                thread::yield_now();
                assert!(slice.iter().all(|&b| b == marker));
                drop(view);
            }
        });

        for round in 0..4u8 {
            for step in 0..6u8 {
                let marker = round * 10 + step;
                let (view, offset) = arena.append_with(|_| vec![marker; 16]);
                tx.send((view, offset, marker)).unwrap();
            }
        }
        drop(tx);
        reader.join().unwrap();

        let ptr_before = arena.slab_ptr().unwrap();
        let (final_view, reused_offset) = arena.append_with(|_| vec![0xAB; 16]);
        assert_eq!(reused_offset, base_len);
        assert_eq!(arena.slab_ptr().unwrap(), ptr_before);
        assert_eq!(final_view.as_ref(), &[0xAB; 16]);
    }
}
