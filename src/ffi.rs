//! C entry points for native hosts. Handles and buffers must satisfy include/feuillet.h.
use crate::arena::AppendArena;
use crate::{
    Annotation, DecryptionError, Document, Edit, HitTester, Kind, LoadPdfError, ObjectIdentifier,
    Snapshot, TextLine,
    kurbo::{Point, Rect, Size},
};
use std::{
    ffi::c_int,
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
        // Room for the layer's update up front, so the document keeps this copy.
        let Some(capacity) = length.checked_add(AppendArena::TAIL_CAPACITY) else {
            return FeuilletOpenResult::default();
        };
        let mut copy = Vec::with_capacity(capacity);
        copy.extend_from_slice(data);
        match Document::new_with_password(copy, password) {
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
