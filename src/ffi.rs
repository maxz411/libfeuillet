//! C entry points for native hosts. Handles and buffers must satisfy include/feuillet.h.
use crate::formats::FileKind;
use crate::{
    Action, Annotation, CancelToken, DecryptionError, Destination, Document, Edit, EditError,
    Format, HitTester, Kind, LayoutOptions, LoadPdfError, Location, Margins, ObjectIdentifier,
    OpenError, OpenOptions, OutlineEntry, PartKind, PixelFormat, RenderTarget, Renderer, Resources,
    Snapshot, SnapshotError, TextLine, Theme,
    kurbo::{Point, Rect, Size},
};
use std::{
    ffi::{c_int, c_void},
    mem::MaybeUninit,
    panic::{AssertUnwindSafe, catch_unwind},
    ptr::null_mut,
};

#[unsafe(no_mangle)]
unsafe extern "C" fn feuillet_open(bytes: *const u8, length: usize) -> *mut Document {
    // SAFETY: the same input buffer contract applies to both entry points.
    unsafe { feuillet_open_with_password(bytes, length, std::ptr::null(), 0) }.document
}

#[repr(C)]
#[derive(Default)]
struct FeuilletOpenResult {
    document: *mut Document,
    password_required: bool,
}

#[unsafe(no_mangle)]
unsafe extern "C" fn feuillet_open_with_password(
    bytes: *const u8,
    length: usize,
    password: *const u8,
    password_length: usize,
) -> FeuilletOpenResult {
    catch_unwind(|| {
        if bytes.is_null() || length > isize::MAX as usize {
            return FeuilletOpenResult::default();
        }
        let password = if password_length == 0 {
            ""
        } else {
            if password.is_null() || password_length > isize::MAX as usize {
                return FeuilletOpenResult::default();
            }
            // SAFETY: the caller supplies readable buffers for the duration of this call.
            let raw = unsafe { std::slice::from_raw_parts(password, password_length) };
            let Ok(password) = std::str::from_utf8(raw) else {
                return FeuilletOpenResult::default();
            };
            password
        };
        // SAFETY: as above, for the PDF data.
        let data = unsafe { std::slice::from_raw_parts(bytes, length) };
        match Document::new_with_password(data.to_vec(), password) {
            Ok(doc) => FeuilletOpenResult {
                document: Box::into_raw(Box::new(doc)),
                password_required: false,
            },
            Err(err) => FeuilletOpenResult {
                document: null_mut(),
                password_required: err
                    == LoadPdfError::Decryption(DecryptionError::PasswordProtected),
            },
        }
    })
    .unwrap_or_default()
}

type ReleaseFn = extern "C" fn(*mut c_void);

struct BorrowedRelease {
    release: Option<ReleaseFn>,
    context: *mut c_void,
}

// SAFETY: the C caller contract guarantees `release(context)` may run on any
// thread after the document and all derived handles have been released.
unsafe impl Send for BorrowedRelease {}
unsafe impl Sync for BorrowedRelease {}

impl BorrowedRelease {
    fn run(self) {
        if let Some(f) = self.release {
            f(self.context);
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn feuillet_open_borrowed(
    bytes: *const u8,
    length: usize,
    password: *const u8,
    password_length: usize,
    release: Option<ReleaseFn>,
    release_context: *mut c_void,
) -> FeuilletOpenResult {
    catch_unwind(|| {
        if (length > 0 && bytes.is_null()) || length > isize::MAX as usize {
            return FeuilletOpenResult::default();
        }
        let password = if password_length == 0 {
            ""
        } else {
            if password.is_null() || password_length > isize::MAX as usize {
                return FeuilletOpenResult::default();
            }
            // SAFETY: caller supplies readable UTF-8 password bytes for this call.
            let raw = unsafe { std::slice::from_raw_parts(password, password_length) };
            let Ok(password) = std::str::from_utf8(raw) else {
                return FeuilletOpenResult::default();
            };
            password
        };
        let cleanup = BorrowedRelease {
            release,
            context: release_context,
        };
        // SAFETY: caller guarantees `[bytes, bytes + length)` stays valid and
        // immutable until `release(release_context)` runs (on success) or until
        // this call returns (on failure).
        let opened = unsafe {
            Document::new_borrowed_with_password(bytes, length, password, move || cleanup.run())
        };
        match opened {
            Ok(doc) => FeuilletOpenResult {
                document: Box::into_raw(Box::new(doc)),
                password_required: false,
            },
            Err(err) => FeuilletOpenResult {
                document: null_mut(),
                password_required: err
                    == LoadPdfError::Decryption(DecryptionError::PasswordProtected),
            },
        }
    })
    .unwrap_or_default()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn feuillet_close(doc: *mut Document) {
    if !doc.is_null() {
        drop(unsafe { Box::from_raw(doc) });
    }
}

#[repr(C)]
#[derive(Default)]
struct FeuilletSource {
    bytes: *const u8,
    length: usize,
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_source(doc: Option<&Document>) -> FeuilletSource {
    let Some(doc) = doc else {
        return FeuilletSource::default();
    };
    // The PDF owns this immutable allocation for the document's lifetime.
    let source = doc.source();
    FeuilletSource {
        bytes: source.as_ptr(),
        length: source.len(),
    }
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_count(doc: Option<&Document>) -> usize {
    doc.map_or(0, Document::page_count)
}

#[repr(C)]
#[derive(Default)]
struct FeuilletSize {
    width: f64,
    height: f64,
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_page_size(doc: Option<&Document>, page: usize) -> FeuilletSize {
    catch_unwind(AssertUnwindSafe(|| {
        let doc = doc.filter(|doc| page < doc.page_count())?;
        let size = doc.page_size(page);
        (size.width.is_finite() && size.height.is_finite() && size.width > 0.0 && size.height > 0.0)
            .then_some(FeuilletSize {
                width: size.width,
                height: size.height,
            })
    }))
    .ok()
    .flatten()
    .unwrap_or_default()
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_snapshot(
    doc: Option<&Document>,
    page: usize,
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
    edge: u16,
) -> *mut Snapshot {
    catch_unwind(AssertUnwindSafe(|| {
        let doc = doc?;
        if page >= doc.page_count() {
            return None;
        }
        let size = doc.page_size(page);
        let region = Rect::new(
            left * size.width,
            top * size.height,
            right * size.width,
            bottom * size.height,
        );
        doc.snapshot(page, region, edge)
            .map(Box::new)
            .map(Box::into_raw)
    }))
    .ok()
    .flatten()
    .unwrap_or(null_mut())
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_width(image: Option<&Snapshot>) -> u16 {
    image.map_or(0, |image| image.width)
}
#[unsafe(no_mangle)]
extern "C" fn feuillet_height(image: Option<&Snapshot>) -> u16 {
    image.map_or(0, |image| image.height)
}
#[unsafe(no_mangle)]
extern "C" fn feuillet_rgba(image: Option<&Snapshot>) -> *const u8 {
    image.map_or(std::ptr::null(), |image| image.pixels.as_ptr())
}
#[unsafe(no_mangle)]
unsafe extern "C" fn feuillet_release(image: *mut Snapshot) {
    if !image.is_null() {
        drop(unsafe { Box::from_raw(image) });
    }
}

// The callback borrows each UTF-8 slice only until it returns.
type LineVisitor = extern "C" fn(*mut std::ffi::c_void, *const u8, usize, f64, f64, f64, f64);

#[unsafe(no_mangle)]
extern "C" fn feuillet_text_lines(
    doc: Option<&Document>,
    page: usize,
    context: *mut std::ffi::c_void,
    visit: Option<LineVisitor>,
) -> usize {
    feuillet_text_layer(doc, page, context, visit).lines
}

#[repr(C)]
#[derive(Default)]
struct FeuilletTextLayer {
    lines: usize,
    image_fraction: f64,
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_text_layer(
    doc: Option<&Document>,
    page: usize,
    context: *mut std::ffi::c_void,
    visit: Option<LineVisitor>,
) -> FeuilletTextLayer {
    let Some(visit) = visit else {
        return FeuilletTextLayer::default();
    };
    visit_lines(doc, page, |line, size| {
        let b = line.bounds;
        visit(
            context,
            line.text.as_ptr(),
            line.text.len(),
            b.x0 / size.width,
            b.y0 / size.height,
            b.x1 / size.width,
            b.y1 / size.height,
        );
    })
}

#[repr(C)]
struct FeuilletGlyph {
    start: usize,
    end: usize,
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
}

type LayoutVisitor =
    extern "C" fn(*mut std::ffi::c_void, *const u8, usize, *const FeuilletGlyph, usize);

#[unsafe(no_mangle)]
extern "C" fn feuillet_text_layout(
    doc: Option<&Document>,
    page: usize,
    context: *mut std::ffi::c_void,
    visit: Option<LayoutVisitor>,
) -> FeuilletTextLayer {
    let Some(visit) = visit else {
        return FeuilletTextLayer::default();
    };
    let mut glyphs = Vec::new();
    visit_lines(doc, page, |line, size| {
        glyphs.clear();
        glyphs.extend(line.glyphs.iter().map(|glyph| FeuilletGlyph {
            start: glyph.bytes.start,
            end: glyph.bytes.end,
            left: glyph.bounds.x0 / size.width,
            top: glyph.bounds.y0 / size.height,
            right: glyph.bounds.x1 / size.width,
            bottom: glyph.bounds.y1 / size.height,
        }));
        visit(
            context,
            line.text.as_ptr(),
            line.text.len(),
            glyphs.as_ptr(),
            glyphs.len(),
        );
    })
}

fn visit_lines(
    doc: Option<&Document>,
    page: usize,
    mut visit: impl FnMut(&TextLine, Size),
) -> FeuilletTextLayer {
    catch_unwind(AssertUnwindSafe(|| {
        let doc = doc.filter(|doc| page < doc.page_count())?;
        let size = doc.page_size(page);
        if !size.is_finite() || size.width <= 0. || size.height <= 0. {
            return None;
        }
        let layer = doc.text_layer(page);
        for line in &layer.lines {
            visit(line, size);
        }
        Some(FeuilletTextLayer {
            lines: layer.lines.len(),
            image_fraction: layer.image_fraction,
        })
    }))
    .ok()
    .flatten()
    .unwrap_or_default()
}

#[repr(C)]
struct FeuilletPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
struct FeuilletAnnotation {
    page: usize,
    kind: c_int,
    object: u32,
    generation: u16,
    color: u32,
    flags: u32,
    width: f64,
    note_left: f64,
    note_top: f64,
    note_right: f64,
    note_bottom: f64,
    points: *const FeuilletPoint,
    point_count: usize,
    stroke_lengths: *const usize,
    stroke_count: usize,
    contents: *const u8,
    contents_length: usize,
    name: *const u8,
    name_length: usize,
}

const KINDS: [Kind; 5] = [
    Kind::Highlight,
    Kind::Underline,
    Kind::StrikeOut,
    Kind::Ink,
    Kind::Text,
];

type AnnotationVisitor = extern "C" fn(*mut std::ffi::c_void, *const FeuilletAnnotation, bool);

#[unsafe(no_mangle)]
extern "C" fn feuillet_annotations(
    doc: Option<&Document>,
    page: usize,
    context: *mut std::ffi::c_void,
    visit: Option<AnnotationVisitor>,
) -> usize {
    catch_unwind(AssertUnwindSafe(|| {
        let (Some(doc), Some(visit)) = (doc, visit) else {
            return 0;
        };
        let found = doc.annotations(page);
        for f in &found {
            let a = &f.annotation;
            let points: Vec<FeuilletPoint> = a
                .quads
                .iter()
                .flatten()
                .chain(a.ink.iter().flatten())
                .map(|p| FeuilletPoint { x: p.x, y: p.y })
                .collect();
            let strokes: Vec<usize> = a.ink.iter().map(Vec::len).collect();
            let name = a.name.as_deref().unwrap_or("");
            let [r, g, b] = a.color.map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u32);
            let c = FeuilletAnnotation {
                page,
                kind: KINDS.iter().position(|k| *k == a.kind).unwrap_or(0) as c_int,
                object: f.object.obj_number,
                generation: f.object.gen_number as u16,
                color: r << 16 | g << 8 | b,
                flags: a.flags,
                width: f64::from(a.width),
                note_left: a.rect.x0,
                note_top: a.rect.y0,
                note_right: a.rect.x1,
                note_bottom: a.rect.y1,
                points: points.as_ptr(),
                point_count: points.len(),
                stroke_lengths: strokes.as_ptr(),
                stroke_count: strokes.len(),
                contents: a.contents.as_ptr(),
                contents_length: a.contents.len(),
                name: name.as_ptr(),
                name_length: name.len(),
            };
            visit(context, &c, f.has_appearance);
        }
        found.len()
    }))
    .unwrap_or(0)
}

/// A borrowed C array, empty when `length` is zero.
///
/// # Safety
/// A non-null `items` must point to `length` readable values for `'a`.
unsafe fn borrowed<'a, T>(items: *const T, length: usize) -> Option<&'a [T]> {
    if length == 0 {
        return Some(&[]);
    }
    if items.is_null() || length > isize::MAX as usize / size_of::<T>().max(1) {
        return None;
    }
    // SAFETY: the caller's contract above.
    Some(unsafe { std::slice::from_raw_parts(items, length) })
}

/// # Safety
/// Each buffer in `c` must satisfy [`borrowed`].
unsafe fn from_c(c: &FeuilletAnnotation) -> Option<Edit> {
    let kind = *KINDS.get(usize::try_from(c.kind).ok()?)?;
    // SAFETY: the caller's contract.
    let (points, strokes, contents, name) = unsafe {
        (
            borrowed(c.points, c.point_count)?,
            borrowed(c.stroke_lengths, c.stroke_count)?,
            borrowed(c.contents, c.contents_length)?,
            borrowed(c.name, c.name_length)?,
        )
    };
    let points: Vec<Point> = points.iter().map(|p| Point::new(p.x, p.y)).collect();
    let mut annotation = Annotation {
        flags: c.flags,
        width: c.width as f32,
        rect: Rect::new(c.note_left, c.note_top, c.note_right, c.note_bottom),
        contents: std::str::from_utf8(contents).ok()?.to_owned(),
        name: (!name.is_empty())
            .then(|| std::str::from_utf8(name).map(str::to_owned))
            .transpose()
            .ok()?,
        ..Annotation::new(
            kind,
            [16, 8, 0].map(|shift| ((c.color >> shift) & 0xff) as f32 / 255.0),
        )
    };
    if kind.is_markup() {
        let (quads, rest) = points.as_chunks::<4>();
        if !rest.is_empty() {
            return None;
        }
        annotation.quads = quads.to_vec();
    } else if kind == Kind::Ink {
        if strokes.iter().try_fold(0usize, |n, s| n.checked_add(*s)) != Some(points.len()) {
            return None;
        }
        let mut rest = points.as_slice();
        for &n in strokes {
            let (stroke, next) = rest.split_at(n);
            annotation.ink.push(stroke.to_vec());
            rest = next;
        }
    }
    Some(if c.object == 0 {
        Edit::Add {
            page: c.page,
            annotation,
        }
    } else {
        Edit::Replace {
            page: c.page,
            object: ObjectIdentifier::new(c.object, c.generation.into()),
            annotation,
        }
    })
}

type HitVisitor = extern "C" fn(*mut std::ffi::c_void, u32, u16, usize, c_int, f64, bool);

#[unsafe(no_mangle)]
extern "C" fn feuillet_hit_tester(doc: Option<&Document>) -> *mut HitTester {
    catch_unwind(AssertUnwindSafe(|| {
        doc.map_or(null_mut(), |doc| Box::into_raw(Box::new(doc.hit_tester())))
    }))
    .unwrap_or(null_mut())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn feuillet_hit_tester_release(tester: *mut HitTester) {
    if !tester.is_null() {
        // SAFETY: feuillet_hit_tester boxed it, and it is released once.
        drop(unsafe { Box::from_raw(tester) });
    }
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_hits(
    tester: Option<&HitTester>,
    page: usize,
    x: f64,
    y: f64,
    reach: f64,
    context: *mut std::ffi::c_void,
    visit: Option<HitVisitor>,
) -> usize {
    catch_unwind(AssertUnwindSafe(|| {
        let (Some(tester), Some(visit)) = (tester, visit) else {
            return 0;
        };
        let hits = tester.hits(page, Point::new(x, y), reach);
        for hit in &hits {
            let object = hit.object.unwrap_or(ObjectIdentifier::new(0, 0));
            visit(
                context,
                object.obj_number,
                object.gen_number as u16,
                hit.edit.unwrap_or(usize::MAX),
                KINDS.iter().position(|k| *k == hit.kind).unwrap_or(0) as c_int,
                hit.distance,
                hit.inside,
            );
        }
        hits.len()
    }))
    .unwrap_or(0)
}

#[repr(C)]
struct FeuilletRemoval {
    page: usize,
    object: u32,
    generation: u16,
}

/// The edits that put each annotation, then remove each listed object.
///
/// # Safety
/// Both arrays, and each annotation's buffers, must satisfy [`borrowed`].
unsafe fn edits(
    put: *const FeuilletAnnotation,
    put_count: usize,
    remove: *const FeuilletRemoval,
    remove_count: usize,
) -> Option<Vec<Edit>> {
    // SAFETY: the caller's contract.
    let (put, remove) = unsafe { (borrowed(put, put_count)?, borrowed(remove, remove_count)?) };
    let mut edits = Vec::with_capacity(put.len() + remove.len());
    for c in put {
        // SAFETY: as above, for each annotation's buffers.
        edits.push(unsafe { from_c(c) }?);
    }
    edits.extend(remove.iter().map(|r| Edit::Remove {
        page: r.page,
        object: ObjectIdentifier::new(r.object, r.generation.into()),
    }));
    Some(edits)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn feuillet_set_layer(
    doc: Option<&mut Document>,
    put: *const FeuilletAnnotation,
    put_count: usize,
    remove: *const FeuilletRemoval,
    remove_count: usize,
) -> bool {
    catch_unwind(AssertUnwindSafe(|| {
        let doc = doc?;
        // SAFETY: the caller supplies readable arrays for the duration of this call.
        let edits = unsafe { edits(put, put_count, remove, remove_count) }?;
        doc.set_layer(&edits).ok()
    }))
    .ok()
    .flatten()
    .is_some()
}

#[repr(C)]
struct FeuilletBytes {
    bytes: *mut u8,
    length: usize,
}

impl Default for FeuilletBytes {
    fn default() -> Self {
        Self {
            bytes: null_mut(),
            length: 0,
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn feuillet_save(
    doc: Option<&Document>,
    put: *const FeuilletAnnotation,
    put_count: usize,
    remove: *const FeuilletRemoval,
    remove_count: usize,
    modified: i64,
) -> FeuilletBytes {
    catch_unwind(AssertUnwindSafe(|| {
        let doc = doc?;
        // SAFETY: the caller supplies readable arrays for the duration of this call.
        let edits = unsafe { edits(put, put_count, remove, remove_count) }?;
        let bytes = doc.save(&edits, modified).ok()?.into_boxed_slice();
        let length = bytes.len();
        Some(FeuilletBytes {
            bytes: Box::into_raw(bytes).cast(),
            length,
        })
    }))
    .ok()
    .flatten()
    .unwrap_or_default()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn feuillet_free_bytes(bytes: FeuilletBytes) {
    if !bytes.bytes.is_null() {
        // SAFETY: feuillet_save allocated this boxed slice.
        drop(unsafe {
            Box::from_raw(std::ptr::slice_from_raw_parts_mut(
                bytes.bytes,
                bytes.length,
            ))
        });
    }
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_edit_status(doc: Option<&Document>) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let doc = doc?;
        Some(match doc.edit_error() {
            Some(EditError::Unsupported) => 4,
            Some(_) => 3,
            None if !doc.may_annotate() => 2,
            None => 1,
        })
    }))
    .ok()
    .flatten()
    .unwrap_or(0)
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_permissions(
    doc: Option<&Document>,
    permissions: Option<&mut u32>,
    owner: Option<&mut bool>,
) -> bool {
    catch_unwind(AssertUnwindSafe(|| {
        let encryption = doc?.encryption()?;
        if let Some(permissions) = permissions {
            *permissions = encryption.permissions();
        }
        if let Some(owner) = owner {
            *owner = encryption.owner();
        }
        Some(())
    }))
    .ok()
    .flatten()
    .is_some()
}

// Formats other than PDF: see include/feuillet.h.

#[repr(C)]
#[derive(Clone, Copy)]
struct FeuilletLayout {
    page_width: f64,
    page_height: f64,
    margin_top: f64,
    margin_right: f64,
    margin_bottom: f64,
    margin_left: f64,
    font_size: f64,
    continuous: bool,
    has_start: bool,
    start: FeuilletLocation,
}

impl FeuilletLayout {
    fn options(layout: Option<&Self>) -> LayoutOptions {
        layout
            .map_or_else(LayoutOptions::default, |layout| LayoutOptions {
                page: Size::new(layout.page_width, layout.page_height),
                margins: Margins {
                    top: layout.margin_top,
                    right: layout.margin_right,
                    bottom: layout.margin_bottom,
                    left: layout.margin_left,
                },
                font_size: layout.font_size,
                continuous: layout.continuous,
                start: layout.has_start.then(|| layout.start.into()),
            })
            .normalized()
    }
}

impl From<LayoutOptions> for FeuilletLayout {
    fn from(options: LayoutOptions) -> Self {
        Self {
            page_width: options.page.width,
            page_height: options.page.height,
            margin_top: options.margins.top,
            margin_right: options.margins.right,
            margin_bottom: options.margins.bottom,
            margin_left: options.margins.left,
            font_size: options.font_size,
            continuous: options.continuous,
            has_start: options.start.is_some(),
            start: options.start.unwrap_or_default().into(),
        }
    }
}

type ResourceSink = extern "C" fn(*mut std::ffi::c_void, *const u8, usize);
type ResourceReader = extern "C" fn(
    *mut std::ffi::c_void,
    *const u8,
    usize,
    *mut std::ffi::c_void,
    ResourceSink,
) -> bool;

/// The host's reader, called only inside `feuillet_open_with`.
struct HostResources {
    context: *mut std::ffi::c_void,
    read: ResourceReader,
}

impl Resources for HostResources {
    fn read(&self, path: &str) -> Option<Vec<u8>> {
        extern "C" fn write(sink: *mut std::ffi::c_void, bytes: *const u8, length: usize) {
            if sink.is_null() || bytes.is_null() || length > isize::MAX as usize {
                return;
            }
            // SAFETY: the sink is the vector below, alive for the reader's
            // call, and the host gives a readable buffer of this length.
            unsafe {
                (*sink.cast::<Vec<u8>>())
                    .extend_from_slice(std::slice::from_raw_parts(bytes, length));
            }
        }
        let mut file = Vec::new();
        let read = (self.read)(
            self.context,
            path.as_ptr(),
            path.len(),
            (&raw mut file).cast(),
            write,
        );
        read.then_some(file)
    }
}

#[repr(C)]
struct FeuilletOpenOptions {
    format: c_int,
    password: *const u8,
    password_length: usize,
    layout: *const FeuilletLayout,
    resource_context: *mut std::ffi::c_void,
    read_resource: Option<ResourceReader>,
}

const OPENED: c_int = 1;
const OPEN_PASSWORD: c_int = 2;
const OPEN_UNSUPPORTED: c_int = 3;
const OPEN_PROTECTED: c_int = 4;
const OPEN_FIXED_LAYOUT: c_int = 5;
const OPEN_DAMAGED: c_int = 6;

#[repr(C)]
struct FeuilletOpened {
    document: *mut Document,
    status: c_int,
}

fn format(number: c_int) -> Option<Option<Format>> {
    Some(match number {
        0 => None,
        1 => Some(Format::Pdf),
        2 => Some(Format::Djvu),
        3 => Some(Format::Epub),
        4 => Some(Format::Markdown),
        _ => return None,
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn feuillet_open_with(
    bytes: *const u8,
    length: usize,
    options: *const FeuilletOpenOptions,
) -> FeuilletOpened {
    let open = || {
        if bytes.is_null() || length > isize::MAX as usize {
            return Err(OpenError::Damaged("no bytes".into()));
        }
        // SAFETY: the caller supplies readable buffers for the duration of this call.
        let options = unsafe { options.as_ref() };
        let mut password = "";
        let mut resources = None;
        let mut layout = None;
        let mut named = None;
        if let Some(options) = options {
            named = format(options.format)
                .ok_or_else(|| OpenError::Unsupported("unknown format number".into()))?;
            if options.password_length != 0 {
                if options.password.is_null() || options.password_length > isize::MAX as usize {
                    return Err(OpenError::Password);
                }
                // SAFETY: as above.
                let raw = unsafe {
                    std::slice::from_raw_parts(options.password, options.password_length)
                };
                password = std::str::from_utf8(raw).map_err(|_| OpenError::Password)?;
            }
            // SAFETY: as above.
            layout = unsafe { options.layout.as_ref() };
            resources = options.read_resource.map(|read| HostResources {
                context: options.resource_context,
                read,
            });
        }
        // SAFETY: as above, for the file's data.
        let data = unsafe { std::slice::from_raw_parts(bytes, length) };
        let options = OpenOptions {
            format: named,
            password,
            layout: FeuilletLayout::options(layout),
            resources: resources.as_ref().map(|r| r as &dyn Resources),
            fonts: &[],
        };
        match FileKind::of(data, &options)? {
            FileKind::Pdf { detected } => Document::open_pdf(data.to_vec(), password, detected),
            FileKind::Laid(format) => Document::open_laid(format, data.into(), &options),
        }
    };
    let (document, status) = match catch_unwind(AssertUnwindSafe(open)) {
        Ok(Ok(document)) => (Box::into_raw(Box::new(document)), OPENED),
        Ok(Err(OpenError::Password)) => (null_mut(), OPEN_PASSWORD),
        Ok(Err(OpenError::Unsupported(_))) => (null_mut(), OPEN_UNSUPPORTED),
        Ok(Err(OpenError::Protected)) => (null_mut(), OPEN_PROTECTED),
        Ok(Err(OpenError::FixedLayout)) => (null_mut(), OPEN_FIXED_LAYOUT),
        Ok(Err(OpenError::Damaged(_))) | Err(_) => (null_mut(), OPEN_DAMAGED),
    };
    FeuilletOpened { document, status }
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_format(doc: Option<&Document>) -> c_int {
    doc.map_or(0, |doc| doc.format() as c_int)
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_layout(
    doc: Option<&Document>,
    layout: Option<&mut MaybeUninit<FeuilletLayout>>,
) -> bool {
    let Some(options) = doc.and_then(Document::layout) else {
        return false;
    };
    if let Some(layout) = layout {
        layout.write(options.into());
    }
    true
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FeuilletTheme {
    paper: u32,
    text: u32,
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_theme(
    doc: Option<&Document>,
    theme: Option<&mut MaybeUninit<FeuilletTheme>>,
) -> bool {
    let Some(shown) = doc.and_then(Document::theme) else {
        return false;
    };
    let rgb = |[r, g, b]: [u8; 3]| u32::from_be_bytes([0, r, g, b]);
    if let Some(theme) = theme {
        theme.write(FeuilletTheme {
            paper: rgb(shown.paper),
            text: rgb(shown.text),
        });
    }
    true
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_themed(
    doc: Option<&Document>,
    theme: Option<&FeuilletTheme>,
) -> *mut Document {
    let rgb = |color: u32| {
        let [_, r, g, b] = color.to_be_bytes();
        [r, g, b]
    };
    catch_unwind(AssertUnwindSafe(|| {
        doc?.themed(theme.map(|theme| Theme {
            paper: rgb(theme.paper),
            text: rgb(theme.text),
        }))
        .map(Box::new)
        .map(Box::into_raw)
    }))
    .ok()
    .flatten()
    .unwrap_or(null_mut())
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_relayout(
    doc: Option<&Document>,
    layout: Option<&FeuilletLayout>,
    cancel: Option<&CancelToken>,
) -> *mut Document {
    catch_unwind(AssertUnwindSafe(|| {
        let never = CancelToken::new();
        doc?.relaid_unless(
            &FeuilletLayout::options(layout),
            &cancel.unwrap_or(&never).0,
        )
        .map(Box::new)
        .map(Box::into_raw)
    }))
    .ok()
    .flatten()
    .unwrap_or(null_mut())
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_relayout_near(
    doc: Option<&Document>,
    layout: Option<&FeuilletLayout>,
    near: FeuilletLocation,
    above: f64,
    below: f64,
) -> *mut Document {
    catch_unwind(AssertUnwindSafe(|| {
        doc?.relaid_near(&FeuilletLayout::options(layout), near.into(), above, below)
            .map(Box::new)
            .map(Box::into_raw)
    }))
    .ok()
    .flatten()
    .unwrap_or(null_mut())
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FeuilletLocation {
    section: u32,
    offset: u32,
}

impl From<Location> for FeuilletLocation {
    fn from(location: Location) -> Self {
        Self {
            section: location.section,
            offset: location.offset,
        }
    }
}

impl From<FeuilletLocation> for Location {
    fn from(location: FeuilletLocation) -> Self {
        Self {
            section: location.section,
            offset: location.offset,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FeuilletDestination {
    page: usize,
    x: f64,
    y: f64,
    has_point: bool,
}

/// A destination with its point as fractions of its page.
fn destination(doc: &Document, to: Destination) -> FeuilletDestination {
    let point = to
        .point
        .filter(|_| to.page < doc.page_count())
        .map(|point| {
            let size = doc.page_size(to.page);
            (point.x / size.width, point.y / size.height)
        });
    match point {
        Some((x, y)) if x.is_finite() && y.is_finite() => FeuilletDestination {
            page: to.page,
            x: x.clamp(0., 1.),
            y: y.clamp(0., 1.),
            has_point: true,
        },
        _ => FeuilletDestination {
            page: to.page,
            ..Default::default()
        },
    }
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_locate(doc: Option<&Document>, page: usize, y: f64) -> FeuilletLocation {
    catch_unwind(AssertUnwindSafe(|| {
        let doc = doc.filter(|doc| page < doc.page_count())?;
        Some(doc.locate(page, y * doc.page_size(page).height).into())
    }))
    .ok()
    .flatten()
    .unwrap_or_default()
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_resolve(
    doc: Option<&Document>,
    location: FeuilletLocation,
) -> FeuilletDestination {
    catch_unwind(AssertUnwindSafe(|| {
        let doc = doc?;
        Some(destination(doc, doc.resolve(location.into())))
    }))
    .ok()
    .flatten()
    .unwrap_or_default()
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_carry(
    from: Option<&Document>,
    location: FeuilletLocation,
    to: Option<&Document>,
) -> FeuilletLocation {
    catch_unwind(AssertUnwindSafe(|| {
        Some(from?.carry(location.into(), to?).into())
    }))
    .ok()
    .flatten()
    .unwrap_or(location)
}

type OutlineVisitor =
    extern "C" fn(*mut std::ffi::c_void, usize, *const u8, usize, bool, FeuilletDestination);

#[unsafe(no_mangle)]
extern "C" fn feuillet_outline(
    doc: Option<&Document>,
    context: *mut std::ffi::c_void,
    visit: Option<OutlineVisitor>,
) -> usize {
    fn walk(
        doc: &Document,
        entries: &[OutlineEntry],
        depth: usize,
        visit: &mut impl FnMut(usize, &OutlineEntry, Option<FeuilletDestination>),
    ) -> usize {
        entries
            .iter()
            .map(|entry| {
                visit(
                    depth,
                    entry,
                    entry.destination.map(|to| destination(doc, to)),
                );
                1 + walk(doc, &entry.children, depth + 1, visit)
            })
            .sum()
    }
    catch_unwind(AssertUnwindSafe(|| {
        let (doc, visit) = (doc?, visit?);
        Some(walk(doc, &doc.outline(), 0, &mut |depth, entry, to| {
            visit(
                context,
                depth,
                entry.title.as_ptr(),
                entry.title.len(),
                to.is_some(),
                to.unwrap_or_default(),
            );
        }))
    }))
    .ok()
    .flatten()
    .unwrap_or(0)
}

type LinkVisitor =
    extern "C" fn(*mut std::ffi::c_void, f64, f64, f64, f64, *const u8, usize, FeuilletDestination);

#[unsafe(no_mangle)]
extern "C" fn feuillet_links(
    doc: Option<&Document>,
    page: usize,
    context: *mut std::ffi::c_void,
    visit: Option<LinkVisitor>,
) -> usize {
    catch_unwind(AssertUnwindSafe(|| {
        let (doc, visit) = (doc.filter(|doc| page < doc.page_count())?, visit?);
        let size = doc.page_size(page);
        let links = doc.links(page);
        for link in &links {
            let (url, to) = match &link.action {
                Action::GoTo(to) => (None, destination(doc, *to)),
                Action::Open(url) => (Some(url), FeuilletDestination::default()),
            };
            visit(
                context,
                link.rect.x0 / size.width,
                link.rect.y0 / size.height,
                link.rect.x1 / size.width,
                link.rect.y1 / size.height,
                url.map_or(std::ptr::null(), |url| url.as_ptr()),
                url.map_or(0, String::len),
                to,
            );
        }
        Some(links.len())
    }))
    .ok()
    .flatten()
    .unwrap_or(0)
}

// --- Concurrent renderer, direct target rendering, and cancellation ---

#[unsafe(no_mangle)]
extern "C" fn feuillet_renderer(doc: Option<&Document>) -> *mut Renderer {
    catch_unwind(AssertUnwindSafe(|| {
        doc.map_or(null_mut(), |doc| Box::into_raw(Box::new(doc.renderer())))
    }))
    .unwrap_or(null_mut())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn feuillet_renderer_release(renderer: *mut Renderer) {
    if !renderer.is_null() {
        // SAFETY: `feuillet_renderer` boxed it, and it is released once.
        drop(unsafe { Box::from_raw(renderer) });
    }
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_renderer_count(renderer: Option<&Renderer>) -> usize {
    renderer.map_or(0, Renderer::page_count)
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_renderer_page_size(
    renderer: Option<&Renderer>,
    page: usize,
) -> FeuilletSize {
    catch_unwind(AssertUnwindSafe(|| {
        let renderer = renderer.filter(|r| page < r.page_count())?;
        let size = renderer.page_size(page);
        (size.width.is_finite() && size.height.is_finite() && size.width > 0.0 && size.height > 0.0)
            .then_some(FeuilletSize {
                width: size.width,
                height: size.height,
            })
    }))
    .ok()
    .flatten()
    .unwrap_or_default()
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_cancel_token_new() -> *mut CancelToken {
    Box::into_raw(Box::new(CancelToken::new()))
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_cancel(token: Option<&CancelToken>) {
    if let Some(token) = token {
        token.cancel();
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn feuillet_cancel_token_release(token: *mut CancelToken) {
    if !token.is_null() {
        // SAFETY: `feuillet_cancel_token_new` boxed it, and it is released once.
        drop(unsafe { Box::from_raw(token) });
    }
}

const PIXEL_FORMAT_RGBA8: c_int = 0;
const PIXEL_FORMAT_BGRA8: c_int = 1;

const RENDER_OK: c_int = 0;
const RENDER_INVALID: c_int = 1;
const RENDER_CANCELLED: c_int = 2;

#[repr(C)]
#[derive(Default)]
struct FeuilletPixelSize {
    width: u16,
    height: u16,
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_snapshot_size(
    renderer: Option<&Renderer>,
    page: usize,
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
    edge: u16,
) -> FeuilletPixelSize {
    catch_unwind(AssertUnwindSafe(|| {
        let renderer = renderer?;
        if page >= renderer.page_count() {
            return None;
        }
        let size = renderer.page_size(page);
        let region = Rect::new(
            left * size.width,
            top * size.height,
            right * size.width,
            bottom * size.height,
        );
        let (width, height) = renderer.snapshot_dimensions(page, region, edge)?;
        Some(FeuilletPixelSize { width, height })
    }))
    .ok()
    .flatten()
    .unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
unsafe fn render_into(
    ink: bool,
    renderer: Option<&Renderer>,
    page: usize,
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
    edge: u16,
    pixels: *mut u8,
    length: usize,
    stride: usize,
    format: c_int,
    cancel: Option<&CancelToken>,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(renderer) = renderer else {
            return RENDER_INVALID;
        };
        if pixels.is_null() || length > isize::MAX as usize || page >= renderer.page_count() {
            return RENDER_INVALID;
        }
        let pixel_format = match format {
            PIXEL_FORMAT_RGBA8 => PixelFormat::Rgba8,
            PIXEL_FORMAT_BGRA8 => PixelFormat::Bgra8,
            _ => return RENDER_INVALID,
        };
        let size = renderer.page_size(page);
        let region = Rect::new(
            left * size.width,
            top * size.height,
            right * size.width,
            bottom * size.height,
        );
        // SAFETY: caller supplies a writable buffer of `length` bytes for this call.
        let buf = unsafe { std::slice::from_raw_parts_mut(pixels, length) };
        let mut target = RenderTarget {
            pixels: buf,
            stride,
            format: pixel_format,
        };
        let result = if ink {
            renderer.render_ink_into(page, region, edge, &mut target, cancel)
        } else {
            renderer.render_into(page, region, edge, &mut target, cancel)
        };
        match result {
            Ok(_) => RENDER_OK,
            Err(SnapshotError::Invalid) => RENDER_INVALID,
            Err(SnapshotError::Cancelled) => RENDER_CANCELLED,
        }
    }))
    .unwrap_or(RENDER_INVALID)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn feuillet_render_into(
    renderer: Option<&Renderer>,
    page: usize,
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
    edge: u16,
    pixels: *mut u8,
    length: usize,
    stride: usize,
    format: c_int,
    cancel: Option<&CancelToken>,
) -> c_int {
    // SAFETY: as the header asks of the caller.
    unsafe {
        render_into(
            false, renderer, page, left, top, right, bottom, edge, pixels, length, stride, format,
            cancel,
        )
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn feuillet_render_ink_into(
    renderer: Option<&Renderer>,
    page: usize,
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
    edge: u16,
    pixels: *mut u8,
    length: usize,
    stride: usize,
    format: c_int,
    cancel: Option<&CancelToken>,
) -> c_int {
    // SAFETY: as the header asks of the caller.
    unsafe {
        render_into(
            true, renderer, page, left, top, right, bottom, edge, pixels, length, stride, format,
            cancel,
        )
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FeuilletBorder {
    width: f64,
    color: [u8; 4],
}

#[repr(C)]
struct FeuilletPart {
    section: u32,
    place: u32,
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
    ink: bool,
    background: [u8; 4],
    borders: [FeuilletBorder; 4],
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_renderer_parts(
    renderer: Option<&Renderer>,
    page: usize,
    context: *mut c_void,
    visit: Option<extern "C" fn(*mut c_void, *const FeuilletPart, usize)>,
) -> usize {
    catch_unwind(AssertUnwindSafe(|| {
        let (renderer, visit) = (renderer.filter(|r| page < r.page_count())?, visit?);
        let size = renderer.page_size(page);
        let rgba = |color: vello::peniko::Color| color.to_rgba8().to_u8_array();
        let parts: Vec<FeuilletPart> = renderer
            .parts(page)
            .into_iter()
            .map(|part| {
                let (ink, background, borders) = match part.kind {
                    PartKind::Ink => (true, [0; 4], Default::default()),
                    PartKind::Box {
                        background,
                        borders,
                    } => (
                        false,
                        background.map_or([0; 4], rgba),
                        borders.map(|(width, color)| FeuilletBorder {
                            width,
                            color: rgba(color),
                        }),
                    ),
                };
                FeuilletPart {
                    section: part.key.section,
                    place: part.key.place,
                    left: part.bounds.x0 / size.width,
                    top: part.bounds.y0 / size.height,
                    right: part.bounds.x1 / size.width,
                    bottom: part.bounds.y1 / size.height,
                    ink,
                    background,
                    borders,
                }
            })
            .collect();
        visit(context, parts.as_ptr(), parts.len());
        Some(parts.len())
    }))
    .ok()
    .flatten()
    .unwrap_or(0)
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_renderer_snapshot(
    renderer: Option<&Renderer>,
    page: usize,
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
    edge: u16,
    cancel: Option<&CancelToken>,
) -> *mut Snapshot {
    catch_unwind(AssertUnwindSafe(|| {
        let renderer = renderer?;
        if page >= renderer.page_count() {
            return None;
        }
        let size = renderer.page_size(page);
        let region = Rect::new(
            left * size.width,
            top * size.height,
            right * size.width,
            bottom * size.height,
        );
        renderer
            .snapshot_cancellable(page, region, edge, cancel)
            .ok()
            .map(Box::new)
            .map(Box::into_raw)
    }))
    .ok()
    .flatten()
    .unwrap_or(null_mut())
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_renderer_text_layer(
    renderer: Option<&Renderer>,
    page: usize,
    context: *mut c_void,
    visit: Option<LineVisitor>,
    cancel: Option<&CancelToken>,
) -> FeuilletTextLayer {
    catch_unwind(AssertUnwindSafe(|| {
        let (renderer, visit) = (renderer.filter(|r| page < r.page_count())?, visit?);
        let size = renderer.page_size(page);
        if !(size.width > 0.0 && size.height > 0.0) {
            return None;
        }
        let layer = renderer.text_layer_cancellable(page, cancel).ok()?;
        let lines = layer.lines.len();
        for line in &layer.lines {
            visit(
                context,
                line.text.as_ptr(),
                line.text.len(),
                line.bounds.x0 / size.width,
                line.bounds.y0 / size.height,
                line.bounds.x1 / size.width,
                line.bounds.y1 / size.height,
            );
        }
        Some(FeuilletTextLayer {
            lines,
            image_fraction: layer.image_fraction,
        })
    }))
    .ok()
    .flatten()
    .unwrap_or_default()
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_renderer_text_layout(
    renderer: Option<&Renderer>,
    page: usize,
    context: *mut c_void,
    visit: Option<LayoutVisitor>,
    cancel: Option<&CancelToken>,
) -> FeuilletTextLayer {
    catch_unwind(AssertUnwindSafe(|| {
        let (renderer, visit) = (renderer.filter(|r| page < r.page_count())?, visit?);
        let size = renderer.page_size(page);
        if !(size.width > 0.0 && size.height > 0.0) {
            return None;
        }
        let layer = renderer.text_layer_cancellable(page, cancel).ok()?;
        let mut glyphs = Vec::new();
        for line in &layer.lines {
            glyphs.clear();
            glyphs.extend(line.glyphs.iter().map(|g| FeuilletGlyph {
                start: g.bytes.start,
                end: g.bytes.end,
                left: g.bounds.x0 / size.width,
                top: g.bounds.y0 / size.height,
                right: g.bounds.x1 / size.width,
                bottom: g.bounds.y1 / size.height,
            }));
            visit(
                context,
                line.text.as_ptr(),
                line.text.len(),
                glyphs.as_ptr(),
                glyphs.len(),
            );
        }
        Some(FeuilletTextLayer {
            lines: layer.lines.len(),
            image_fraction: layer.image_fraction,
        })
    }))
    .ok()
    .flatten()
    .unwrap_or_default()
}

fn renderer_destination(renderer: &Renderer, to: Destination) -> FeuilletDestination {
    let point = to
        .point
        .filter(|_| to.page < renderer.page_count())
        .map(|point| {
            let size = renderer.page_size(to.page);
            (point.x / size.width, point.y / size.height)
        });
    match point {
        Some((x, y)) if x.is_finite() && y.is_finite() => FeuilletDestination {
            page: to.page,
            x: x.clamp(0., 1.),
            y: y.clamp(0., 1.),
            has_point: true,
        },
        _ => FeuilletDestination {
            page: to.page,
            ..Default::default()
        },
    }
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_renderer_outline(
    renderer: Option<&Renderer>,
    context: *mut c_void,
    visit: Option<OutlineVisitor>,
) -> usize {
    fn walk(
        renderer: &Renderer,
        entries: &[OutlineEntry],
        depth: usize,
        visit: &mut impl FnMut(usize, &OutlineEntry, Option<FeuilletDestination>),
    ) -> usize {
        entries
            .iter()
            .map(|entry| {
                visit(
                    depth,
                    entry,
                    entry
                        .destination
                        .map(|to| renderer_destination(renderer, to)),
                );
                1 + walk(renderer, &entry.children, depth + 1, visit)
            })
            .sum()
    }
    catch_unwind(AssertUnwindSafe(|| {
        let (renderer, visit) = (renderer?, visit?);
        Some(walk(
            renderer,
            &renderer.outline(),
            0,
            &mut |depth, entry, to| {
                visit(
                    context,
                    depth,
                    entry.title.as_ptr(),
                    entry.title.len(),
                    to.is_some(),
                    to.unwrap_or_default(),
                );
            },
        ))
    }))
    .ok()
    .flatten()
    .unwrap_or(0)
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_renderer_links(
    renderer: Option<&Renderer>,
    page: usize,
    context: *mut c_void,
    visit: Option<LinkVisitor>,
) -> usize {
    catch_unwind(AssertUnwindSafe(|| {
        let (renderer, visit) = (renderer.filter(|r| page < r.page_count())?, visit?);
        let size = renderer.page_size(page);
        let links = renderer.links(page);
        for link in &links {
            let (url, to) = match &link.action {
                Action::GoTo(to) => (None, renderer_destination(renderer, *to)),
                Action::Open(url) => (Some(url), FeuilletDestination::default()),
            };
            visit(
                context,
                link.rect.x0 / size.width,
                link.rect.y0 / size.height,
                link.rect.x1 / size.width,
                link.rect.y1 / size.height,
                url.map_or(std::ptr::null(), |url| url.as_ptr()),
                url.map_or(0, String::len),
                to,
            );
        }
        Some(links.len())
    }))
    .ok()
    .flatten()
    .unwrap_or(0)
}
