use std::fmt;
use std::mem::ManuallyDrop;
use std::ops::Deref;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use hayro_interpret::hayro_syntax::PdfData;

struct Slab {
    /// Heap allocation originally owned by a `Vec<u8>` of capacity `cap`.
    /// Bytes `[0, base_len)` are initialized once and never mutated.
    /// Bytes `[base_len, cap)` are written only by the sole `AppendArena` owner
    /// into regions strictly past every live `ArenaView`'s prefix.
    ptr: NonNull<u8>,
    base_len: usize,
    cap: usize,
    /// Number of live `ArenaView`s whose prefix extends past `base_len`.
    /// Incremented when creating or cloning a tail view, decremented with
    /// `Ordering::Release` on drop, and checked with `Ordering::Acquire` before
    /// reusing `[base_len, cap)`.
    tail_views: AtomicUsize,
}

// SAFETY: `Slab` owns its allocation via `Arc`. Concurrent readers only access
// immutable prefixes `[0, view.len)` via shared slices. The sole writer
// (`AppendArena`) mutates only `[end, cap)`, which is disjoint from all live
// views; rewinding `end` back to `base_len` requires observing `tail_views == 0`
// with `Ordering::Acquire`, synchronizing with every prior tail view's
// `Ordering::Release` drop.
unsafe impl Send for Slab {}
unsafe impl Sync for Slab {}

impl Slab {
    fn from_base(mut base: Vec<u8>, tail_capacity: usize) -> Self {
        let base_len = base.len();
        base.reserve_exact(tail_capacity);
        let cap = base.capacity();
        let mut base = ManuallyDrop::new(base);
        // `Vec::as_mut_ptr` is always non-null and carries provenance over `[0, cap)`.
        let ptr = NonNull::new(base.as_mut_ptr()).expect("Vec pointer is non-null");
        Self {
            ptr,
            base_len,
            cap,
            tail_views: AtomicUsize::new(0),
        }
    }

    fn from_base_slice(base: &[u8], tail_capacity: usize) -> Self {
        let cap = base
            .len()
            .checked_add(tail_capacity)
            .expect("arena capacity overflow");
        let mut buf = Vec::with_capacity(cap);
        buf.extend_from_slice(base);
        Self::from_base(buf, 0)
    }

    fn base(&self) -> &[u8] {
        // SAFETY: `[0, self.base_len)` was initialized at construction and is
        // never mutated while this `Slab` is alive.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.base_len) }
    }
}

impl Drop for Slab {
    fn drop(&mut self) {
        // SAFETY: `Slab` is only dropped when the final `Arc<Slab>` drops, so no
        // `AppendArena` or `ArenaView` references this allocation. `ptr` and `cap`
        // came directly from `Vec<u8>`, and `u8` has no drop glue so `len = 0`
        // deallocates with the exact original layout.
        unsafe {
            drop(Vec::from_raw_parts(self.ptr.as_ptr(), 0, self.cap));
        }
    }
}

/// An immutable prefix view `[0, len)` into an [`AppendArena`].
///
/// Cheap to clone and pass to `hayro_syntax::Pdf::new` (via `Into<PdfData>`).
/// Stays valid and unchanged while later updates are appended to the arena,
/// including across threads.
pub struct ArenaView {
    slab: Arc<Slab>,
    len: usize,
}

impl ArenaView {
    /// Returns the view's contiguous byte slice `[0, len)`.
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: `self.len <= self.slab.cap`, every byte in `[0, self.len)` was
        // initialized before this view was constructed, and no write can touch
        // `[0, self.len)` while this view is alive: `[0, base_len)` is immutable
        // forever, and if `self.len > base_len`, `tail_views >= 1` prevents
        // `AppendArena` from rewinding into `[base_len, self.len)`.
        unsafe { std::slice::from_raw_parts(self.slab.ptr.as_ptr(), self.len) }
    }

    /// Length of this view in bytes.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether this view is empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl AsRef<[u8]> for ArenaView {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl Deref for ArenaView {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl Clone for ArenaView {
    fn clone(&self) -> Self {
        if self.len > self.slab.base_len {
            // `Relaxed` is sufficient: `self` already keeps `tail_views >= 1`,
            // so the writer cannot reclaim the tail concurrently.
            let prev = self.slab.tail_views.fetch_add(1, Ordering::Relaxed);
            if prev > isize::MAX as usize {
                std::process::abort();
            }
        }
        Self {
            slab: Arc::clone(&self.slab),
            len: self.len,
        }
    }
}

impl Drop for ArenaView {
    fn drop(&mut self) {
        if self.len > self.slab.base_len {
            // `Release` publishes all prior reads from `[base_len, self.len)` so
            // the writer's `Acquire` load observing `0` happens-after them.
            self.slab.tail_views.fetch_sub(1, Ordering::Release);
        }
    }
}

impl fmt::Debug for ArenaView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArenaView").field("len", &self.len).finish()
    }
}

impl From<ArenaView> for PdfData {
    fn from(view: ArenaView) -> Self {
        Self::from(Arc::new(view))
    }
}

/// Append-only buffer holding one copy of an immutable base PDF plus a reusable
/// tail for incremental updates.
///
/// Each append writes after the current end and returns a cheap [`ArenaView`]
/// over `[0, new_end)` suitable for `hayro_syntax::Pdf::new`. Older views remain
/// valid and unchanged while later updates are appended. When no views past the
/// base are still alive, tail space is reused from `base_len` without copying
/// the base; a fresh buffer with a base copy is allocated only if live views
/// still pin a full tail (or an update exceeds the tail capacity).
pub struct AppendArena {
    slab: Arc<Slab>,
    end: usize,
    tail_capacity: usize,
}

impl AppendArena {
    /// Default reserved tail space past the immutable base bytes (4 MiB).
    pub const DEFAULT_TAIL_CAPACITY: usize = 4 * 1024 * 1024;

    /// Creates an arena from `base` with [`Self::DEFAULT_TAIL_CAPACITY`] bytes
    /// reserved for updates.
    pub fn new(base: Vec<u8>) -> Self {
        Self::with_tail_capacity(base, Self::DEFAULT_TAIL_CAPACITY)
    }

    /// Creates an arena from `base` with at least `tail_capacity` bytes reserved
    /// after `base`.
    pub fn with_tail_capacity(base: Vec<u8>, tail_capacity: usize) -> Self {
        let end = base.len();
        let slab = Arc::new(Slab::from_base(base, tail_capacity));
        Self {
            slab,
            end,
            tail_capacity,
        }
    }

    /// The immutable base bytes.
    pub fn base(&self) -> &[u8] {
        self.slab.base()
    }

    /// Length of the immutable base prefix in bytes.
    pub fn base_len(&self) -> usize {
        self.slab.base_len
    }

    /// Returns a cheap view of `[0, base_len)`.
    ///
    /// Base views do not pin the tail, so updates can still reuse tail space
    /// from `base_len` while a base view is alive.
    pub fn base_view(&self) -> ArenaView {
        ArenaView {
            slab: Arc::clone(&self.slab),
            len: self.slab.base_len,
        }
    }

    /// Current write offset in the active buffer.
    pub fn end(&self) -> usize {
        self.end
    }

    /// Total capacity of the active buffer in bytes (base + reserved tail).
    pub fn capacity(&self) -> usize {
        self.slab.cap
    }

    /// Reclaims tail space back to `base_len` if no views beyond the base are
    /// still alive, and ensures at least `needed` bytes fit after the returned
    /// offset.
    ///
    /// A fresh buffer with a base copy is allocated only when live tail views
    /// still pin a full tail or `needed` exceeds the slab's tail capacity. A
    /// subsequent [`append`](Self::append) of up to `needed` bytes is guaranteed
    /// to land at the returned offset.
    pub fn reserve(&mut self, needed: usize) -> usize {
        self.try_reclaim();
        if !self.fits(needed) {
            self.alloc_fresh(needed);
        }
        self.end
    }

    /// Appends `bytes` and returns a view of `[0, new_end)`.
    ///
    /// When `bytes` fits at [`end`](Self::end), it is written there without
    /// moving the offset (so a prior [`reserve`](Self::reserve) or [`end`](Self::end)
    /// offset stays valid even if an older view drops concurrently). When the
    /// remaining tail is too small, the arena reuses the buffer from `base_len`
    /// if no tail views are alive and `bytes` fits, otherwise allocates a fresh
    /// buffer with a copy of the base and writes `bytes` at `base_len`.
    pub fn append(&mut self, bytes: &[u8]) -> ArenaView {
        if !self.fits(bytes.len()) && !(self.try_reclaim() && self.fits(bytes.len())) {
            self.alloc_fresh(bytes.len());
        }
        self.write_in_place(bytes)
    }

    /// Reclaims tail space if free, invokes `build(offset)` with the exact byte
    /// offset where the update will be written, and returns a view of `[0, new_end)`.
    ///
    /// If the generated bytes exceed the remaining tail, the arena resets to
    /// `base_len` (reusing the active buffer if free, otherwise allocating a
    /// fresh buffer with a base copy) and calls `build(base_len)` once more so
    /// offsets inside the update always match its final placement.
    pub fn append_with(&mut self, mut build: impl FnMut(usize) -> Vec<u8>) -> ArenaView {
        self.try_reclaim();
        let offset = self.end;
        let bytes = build(offset);
        if self.fits(bytes.len()) {
            return self.write_in_place(&bytes);
        }

        if offset == self.slab.base_len {
            // Already built for `base_len`; growing keeps the exact same offset.
            self.alloc_fresh(bytes.len());
            return self.write_in_place(&bytes);
        }

        if !(self.try_reclaim() && self.fits(bytes.len())) {
            self.alloc_fresh(bytes.len());
        }
        let bytes = build(self.end);
        if !self.fits(bytes.len()) {
            // `self.end` is `base_len`, so growing preserves the rebuilt offset.
            self.alloc_fresh(bytes.len());
        }
        self.write_in_place(&bytes)
    }

    fn try_reclaim(&mut self) -> bool {
        // `Acquire` synchronizes with `ArenaView::drop`'s `Release` decrement,
        // ensuring all prior reads of `[base_len, cap)` happen-before any write
        // after rewinding `self.end` to `base_len`.
        if self.slab.tail_views.load(Ordering::Acquire) == 0 {
            self.end = self.slab.base_len;
            true
        } else {
            false
        }
    }

    fn alloc_fresh(&mut self, min_tail: usize) {
        let tail = if min_tail <= self.tail_capacity {
            self.tail_capacity
        } else {
            min_tail
                .checked_add(self.tail_capacity)
                .expect("arena capacity overflow")
        };
        let slab = Arc::new(Slab::from_base_slice(self.slab.base(), tail));
        self.end = slab.base_len;
        self.slab = slab;
    }

    fn fits(&self, len: usize) -> bool {
        self.end
            .checked_add(len)
            .is_some_and(|new_end| new_end <= self.slab.cap)
    }

    fn write_in_place(&mut self, bytes: &[u8]) -> ArenaView {
        debug_assert!(self.fits(bytes.len()));
        let new_end = self.end + bytes.len();
        if !bytes.is_empty() {
            // SAFETY:
            // - `self.fits(bytes.len())` guarantees `[self.end, new_end)` is
            //   within `[0, self.slab.cap)`.
            // - `&mut self` serializes all writes to the active slab.
            // - Every live `ArenaView` on this slab covers `[0, view.len)` with
            //   `view.len <= self.end` (`self.end` only moves forward while any
            //   tail view is alive, and only rewinds to `base_len` after
            //   `try_reclaim` observes `tail_views == 0` with `Acquire`).
            //   Therefore `[self.end, new_end)` does not alias any live slice
            //   (including `bytes` even if `bytes` came from a live `ArenaView`).
            unsafe {
                ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    self.slab.ptr.as_ptr().add(self.end),
                    bytes.len(),
                );
            }
        }
        self.end = new_end;
        if new_end > self.slab.base_len {
            // `Relaxed` is sufficient: `&mut self` is the sole writer that can
            // move `tail_views` off 0 or observe 0, and transferring the returned
            // view across threads supplies its own synchronization.
            let prev = self.slab.tail_views.fetch_add(1, Ordering::Relaxed);
            if prev > isize::MAX as usize {
                std::process::abort();
            }
        }
        ArenaView {
            slab: Arc::clone(&self.slab),
            len: new_end,
        }
    }
}

impl fmt::Debug for AppendArena {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppendArena")
            .field("base_len", &self.base_len())
            .field("end", &self.end)
            .field("capacity", &self.capacity())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hayro_interpret::hayro_syntax::Pdf;

    #[test]
    fn views_stay_intact_across_appends_and_fallback() {
        let base = b"BASE-PDF-CONTENT".to_vec();
        let mut arena = AppendArena::with_tail_capacity(base.clone(), 16);
        let base_view = arena.base_view();
        let base_ptr = arena.base().as_ptr();

        let v1 = arena.append(b"11111111");
        assert_eq!(arena.end(), base.len() + 8);
        assert_eq!(v1.as_ref(), b"BASE-PDF-CONTENT11111111");
        // No base copy on in-place append.
        assert_eq!(v1.as_ptr(), base_ptr);

        let v2 = arena.append(b"22222222");
        assert_eq!(arena.end(), base.len() + 16);
        assert_eq!(v1.as_ref(), b"BASE-PDF-CONTENT11111111");
        assert_eq!(v2.as_ref(), b"BASE-PDF-CONTENT1111111122222222");
        assert_eq!(v2.as_ptr(), base_ptr);

        // Tail is full while v1 and v2 are still alive -> fallback allocates a fresh slab.
        let v3 = arena.append(b"33333333");
        assert_ne!(v3.as_ptr(), base_ptr);
        assert_eq!(v3.as_ref(), b"BASE-PDF-CONTENT33333333");

        // Earlier views and base view remain intact on the old slab.
        assert_eq!(base_view.as_ref(), b"BASE-PDF-CONTENT");
        assert_eq!(v1.as_ref(), b"BASE-PDF-CONTENT11111111");
        assert_eq!(v2.as_ref(), b"BASE-PDF-CONTENT1111111122222222");

        // Appending a slice borrowed from an older live view on the same slab is safe.
        let v4 = arena.append(&v3[base.len()..]);
        assert_eq!(v4.as_ref(), b"BASE-PDF-CONTENT3333333333333333");
        assert_eq!(v3.as_ref(), b"BASE-PDF-CONTENT33333333");
    }

    #[test]
    fn reuses_tail_without_copy_when_tail_views_drop() {
        let base = b"HEADER-BYTES".to_vec();
        let mut arena = AppendArena::with_tail_capacity(base.clone(), 16);
        // Holding a base_view must not prevent tail reuse.
        let base_view = arena.base_view();
        let initial_ptr = arena.base().as_ptr();

        // Repeatedly append via `append_with` while dropping the previous view:
        // must immediately reuse from `base_len` without ever reallocating.
        for i in 0..20u8 {
            let mut seen_offset = 0;
            let view = arena.append_with(|off| {
                seen_offset = off;
                vec![b'a' + (i % 26); 12]
            });
            assert_eq!(seen_offset, base.len());
            assert_eq!(view.as_ptr(), initial_ptr);
            assert_eq!(view.len(), base.len() + 12);
            assert_eq!(&view[..base.len()], base.as_slice());
            assert_eq!(&view[base.len()..], vec![b'a' + (i % 26); 12].as_slice());
        }

        // Direct `append` also wraps and reuses without reallocation once tail fills
        // if no tail views are alive.
        for i in 0..10u8 {
            let payload = [i; 10];
            let view = arena.append(&payload);
            assert_eq!(view.as_ptr(), initial_ptr);
            assert_eq!(&view[view.len() - 10..], &payload);
            drop(view);
        }

        assert_eq!(base_view.as_ref(), base.as_slice());
        assert_eq!(base_view.as_ptr(), initial_ptr);
    }

    #[test]
    fn append_with_rebuilds_with_exact_offset_on_wrap_and_overflow() {
        let base = b"0123456789".to_vec();
        let mut arena = AppendArena::with_tail_capacity(base.clone(), 16);
        let initial_ptr = arena.base().as_ptr();

        // Fill 10 of 16 bytes and keep v1 alive.
        let v1 = arena.append(b"AAAAAAAAAA");
        assert_eq!(arena.end(), 20);

        // Next update needs 10 bytes (> 6 remaining) while v1 is alive:
        // must see 20 first, then allocate fresh slab and rebuild for base_len (10).
        let mut offsets = Vec::new();
        let v2 = arena.append_with(|off| {
            offsets.push(off);
            format!("OFF={off:06}").into_bytes()
        });
        assert_eq!(offsets, vec![20, 10]);
        assert_ne!(v2.as_ptr(), initial_ptr);
        assert_eq!(v2.as_ref(), b"0123456789OFF=000010");
        assert_eq!(v1.as_ref(), b"0123456789AAAAAAAAAA");

        // Oversized update when already at base_len builds only once.
        drop(v2);
        let mut big_offsets = Vec::new();
        let v3 = arena.append_with(|off| {
            big_offsets.push(off);
            vec![b'X'; 40]
        });
        assert_eq!(big_offsets, vec![10]);
        assert_eq!(v3.len(), 50);
        assert_eq!(&v3[..10], b"0123456789");
        assert_eq!(&v3[10..], &[b'X'; 40]);
    }

    #[test]
    fn reserve_preserves_offset_even_if_old_view_drops_before_append() {
        let base = b"BASE".to_vec();
        let mut arena = AppendArena::with_tail_capacity(base.clone(), 32);

        let v1 = arena.append(b"11111111");
        let off = arena.reserve(8);
        assert_eq!(off, base.len() + 8);

        // Simulate a background thread dropping v1 between `reserve` and `append`.
        drop(v1);

        let v2 = arena.append(b"22222222");
        // Must still land at `off`, never silently rewinding to `base_len`.
        assert_eq!(v2.len(), off + 8);
        assert_eq!(&v2[off..], b"22222222");

        // Next `reserve` after v2 drops reclaims immediately.
        drop(v2);
        assert_eq!(arena.reserve(8), base.len());
    }

    #[test]
    fn empty_base_and_zero_tail_and_empty_append() {
        let mut arena = AppendArena::with_tail_capacity(Vec::new(), 0);
        let bv = arena.base_view();
        assert!(bv.is_empty());

        let v0 = arena.append(b"");
        assert!(v0.is_empty());

        let v1 = arena.append(b"hello");
        assert_eq!(v1.as_ref(), b"hello");

        let v1_clone = v1.clone();
        drop(v1);
        // `v1_clone` still pins the tail, so a second append allocates a new slab.
        let v2 = arena.append(b"world");
        assert_eq!(v1_clone.as_ref(), b"hello");
        assert_eq!(v2.as_ref(), b"world");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn concurrent_readers_across_appends_reuse_and_fallback() {
        use std::sync::mpsc;
        use std::thread;

        let base: Vec<u8> = (0..64u8).collect();
        let mut arena = AppendArena::with_tail_capacity(base.clone(), 48);
        let base_view = arena.base_view();

        let (tx, rx) = mpsc::channel::<(ArenaView, usize, u8)>();

        let reader_base = base.clone();
        let reader_bv = base_view.clone();
        let reader = thread::spawn(move || {
            for (view, expected_offset, marker) in rx {
                assert_eq!(&view[..reader_base.len()], reader_base.as_slice());
                assert_eq!(reader_bv.as_ref(), reader_base.as_slice());
                let slice = view.as_slice();
                assert_eq!(slice.len(), expected_offset + 16);
                assert!(slice[expected_offset..].iter().all(|&b| b == marker));
                // Hold the view briefly while the writer continues appending.
                thread::yield_now();
                assert!(slice[expected_offset..].iter().all(|&b| b == marker));
                drop(view);
            }
        });

        // Mix overlapping concurrent views (triggering fallback copies) with
        // synchronized pauses (triggering in-place tail reuse after Acquire).
        for round in 0..4u8 {
            for step in 0..6u8 {
                let marker = round * 10 + step;
                let mut offset = 0;
                let view = arena.append_with(|off| {
                    offset = off;
                    vec![marker; 16]
                });
                tx.send((view, offset, marker)).unwrap();
            }
        }
        drop(tx);
        reader.join().unwrap();

        // After the reader finishes and drops all tail views, the writer must
        // observe `tail_views == 0` with `Acquire` and reuse in place cleanly.
        let ptr_before = arena.base().as_ptr();
        let mut reused_offset = 0;
        let final_view = arena.append_with(|off| {
            reused_offset = off;
            vec![0xAB; 16]
        });
        assert_eq!(reused_offset, base.len());
        assert_eq!(final_view.as_ptr(), ptr_before);
        assert_eq!(&final_view[..base.len()], base.as_slice());
        assert_eq!(&final_view[base.len()..], &[0xAB; 16]);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn concurrent_async_reclaim_across_multiple_readers() {
        use std::thread;

        let base: Vec<u8> = (0..32u8).collect();
        let mut arena = AppendArena::with_tail_capacity(base.clone(), 128);
        let initial_ptr = arena.base().as_ptr();

        // Spawn two reader threads that read and drop clones of tail views
        // without joining before the writer polls for in-place tail reuse.
        let v1 = arena.append(b"AAAAAAAAAAAAAAAA");
        let v2 = arena.append(b"BBBBBBBBBBBBBBBB");
        let v1_clone = v1.clone();

        let t1 = thread::spawn(move || {
            assert_eq!(&v1[32..], b"AAAAAAAAAAAAAAAA");
            thread::yield_now();
            assert_eq!(&v1[32..], b"AAAAAAAAAAAAAAAA");
            drop(v1);
        });
        let t2 = thread::spawn(move || {
            assert_eq!(&v1_clone[32..], b"AAAAAAAAAAAAAAAA");
            assert_eq!(&v2[48..], b"BBBBBBBBBBBBBBBB");
            thread::yield_now();
            drop(v1_clone);
            drop(v2);
        });

        // Poll until both threads have dropped all tail views and the writer
        // observes `tail_views == 0` via `Acquire` and reuses from `base_len`.
        let mut reclaimed = false;
        for _ in 0..10_000 {
            if arena.reserve(16) == base.len() {
                let fresh = arena.append(b"CCCCCCCCCCCCCCCC");
                assert_eq!(fresh.as_ptr(), initial_ptr);
                assert_eq!(&fresh[..32], base.as_slice());
                assert_eq!(&fresh[32..], b"CCCCCCCCCCCCCCCC");
                reclaimed = true;
                break;
            }
            thread::yield_now();
        }

        t1.join().unwrap();
        t2.join().unwrap();
        assert!(reclaimed, "writer should reclaim tail after readers drop");
    }

    #[test]
    fn incremental_pdf_updates_parse_with_hayro() {
        // Minimal valid 1-page PDF with classic xref table.
        let mut base = Vec::new();
        base.extend_from_slice(b"%PDF-1.4\n");
        let off1 = base.len();
        base.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        let off2 = base.len();
        base.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
        let off3 = base.len();
        base.extend_from_slice(
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R >>\nendobj\n",
        );
        let off4 = base.len();
        base.extend_from_slice(b"4 0 obj\n<< /Length 0 >>\nstream\n\nendstream\nendobj\n");
        let base_xref = base.len();
        base.extend_from_slice(
            format!(
                "xref\n0 5\n\
                 0000000000 65535 f \n\
                 {off1:010} 00000 n \n\
                 {off2:010} 00000 n \n\
                 {off3:010} 00000 n \n\
                 {off4:010} 00000 n \n\
                 trailer\n<< /Size 5 /Root 1 0 R >>\n\
                 startxref\n{base_xref}\n%%EOF\n"
            )
            .as_bytes(),
        );

        let mut arena = AppendArena::with_tail_capacity(base, 4096);
        let mut pdfs = Vec::new();

        for i in 1..=5u32 {
            let view = arena.append_with(|offset| {
                let page_obj = format!(
                    "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {} 200] /Contents 4 0 R >>\nendobj\n",
                    200 + i * 10
                );
                let xref_off = offset + page_obj.len();
                let mut out = page_obj.into_bytes();
                out.extend_from_slice(
                    format!(
                        "xref\n3 1\n{offset:010} 00000 n \n\
                         trailer\n<< /Size 5 /Root 1 0 R /Prev {base_xref} >>\n\
                         startxref\n{xref_off}\n%%EOF\n"
                    )
                    .as_bytes(),
                );
                out
            });
            let pdf = Pdf::new(view).expect("incremental update should parse");
            assert_eq!(pdf.pages().len(), 1);
            assert_eq!(pdf.pages()[0].render_dimensions().0, (200 + i * 10) as f32);
            pdfs.push(pdf);
        }

        // Every earlier Pdf still sees its own page width unchanged.
        for (idx, pdf) in pdfs.iter().enumerate() {
            let expected = (200 + (idx as u32 + 1) * 10) as f32;
            assert_eq!(pdf.pages()[0].render_dimensions().0, expected);
        }
    }
}
