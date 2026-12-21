//! C entry points for native hosts. Handles and buffers must satisfy include/feuillet.h.
use crate::{
    DecryptionError, Document, LoadPdfError, Snapshot, TextLine,
    kurbo::{Rect, Size},
};
use std::{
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
    let source = doc.pdf.data().as_ref();
    FeuilletSource {
        bytes: source.as_ptr(),
        length: source.len(),
    }
}

#[repr(C)]
struct FeuilletObject {
    number: u32,
    generation: u16,
}

#[unsafe(no_mangle)]
unsafe extern "C" fn feuillet_hide_annotations(
    doc: Option<&mut Document>,
    objects: *const FeuilletObject,
    count: usize,
) {
    let Some(doc) = doc else { return };
    let objects = if count == 0 {
        &[]
    } else {
        if objects.is_null() || count > isize::MAX as usize / size_of::<FeuilletObject>() {
            return;
        }
        // SAFETY: the caller supplies `count` readable objects for the duration of this call.
        unsafe { std::slice::from_raw_parts(objects, count) }
    };
    doc.hide_annotations(
        objects
            .iter()
            .map(|object| (object.number, i32::from(object.generation))),
    );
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
