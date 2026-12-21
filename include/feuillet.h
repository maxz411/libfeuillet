#pragma once
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
typedef struct FeuilletDocument FeuilletDocument;
typedef struct FeuilletSnapshot FeuilletSnapshot;
// Input is copied. Use each document serially. Release each returned handle once.
// Null handles return zero or null. Releasing a null handle is a no-op.
FeuilletDocument *feuillet_open(const uint8_t *bytes, size_t length);
// Pass UTF-8 bytes without a terminator, or NULL with length 0 for no password.
// The password is borrowed for this call. A null document with password_required
// set means a password is missing or incorrect. Other failures leave it clear.
typedef struct { FeuilletDocument *document; bool password_required; } FeuilletOpenResult;
FeuilletOpenResult feuillet_open_with_password(const uint8_t *bytes, size_t length,
    const uint8_t *password, size_t password_length);
void feuillet_close(FeuilletDocument *document);
// Original input bytes, still encrypted for a protected PDF. Borrowed and
// read-only until feuillet_close. Do not modify or free this buffer.
typedef struct { const uint8_t *bytes; size_t length; } FeuilletSource;
FeuilletSource feuillet_source(const FeuilletDocument *document);
// Leaves the annotations with these object numbers and generations out of what the
// document draws, for a host that draws them itself. Replaces the earlier set; pass
// NULL with count 0 to draw them all again. The array is borrowed for this call.
typedef struct { uint32_t number; uint16_t generation; } FeuilletObject;
void feuillet_hide_annotations(FeuilletDocument *document, const FeuilletObject *objects,
    size_t count);
size_t feuillet_count(const FeuilletDocument *document);
// Displayed size in PDF points after rotation. Invalid page or handle returns {0,0}.
typedef struct { double width, height; } FeuilletSize;
FeuilletSize feuillet_page_size(const FeuilletDocument *document, size_t page);
// Zero-based page, top-left origin. Coordinates are fractions in [0,1].
// The pixels remain valid until the snapshot is released, even after close.
FeuilletSnapshot *feuillet_snapshot(const FeuilletDocument *document, size_t page,
    double left, double top, double right, double bottom, uint16_t longest_edge);
uint16_t feuillet_width(const FeuilletSnapshot *image);
uint16_t feuillet_height(const FeuilletSnapshot *image);
const uint8_t *feuillet_rgba(const FeuilletSnapshot *image);
void feuillet_release(FeuilletSnapshot *image);
// Text layer in drawing order, including invisible OCR. Synchronous, zero-based
// page and normalized bounds as above. Copy bytes before returning from visit.
// Do not close or reenter the document in visit. The UTF-8 text is not NUL-terminated.
// The result counts visited lines and estimates the image fraction of the page
// (sum of image bounding boxes, capped at 1). Invalid arguments return {0,0}.
typedef struct { size_t lines; double image_fraction; } FeuilletTextLayer;
typedef void (*FeuilletLineVisitor)(void *context, const uint8_t *utf8, size_t length,
    double left, double top, double right, double bottom);
// Returns the line count, zero if unavailable.
size_t feuillet_text_lines(const FeuilletDocument *document, size_t page,
    void *context, FeuilletLineVisitor visit);
// Returns the line count and the estimated image fraction in one pass.
FeuilletTextLayer feuillet_text_layer(const FeuilletDocument *document, size_t page,
    void *context, FeuilletLineVisitor visit);
// Text layout visits each line with its selectable glyphs. Both buffers are
// borrowed for this callback only. Each [start, end) is a UTF-8 byte range in
// the line, possibly covering several characters. Interword spaces have no box.
// Bounds and return value follow feuillet_text_layer.
typedef struct {
    size_t start, end;
    double left, top, right, bottom;
} FeuilletGlyph;
typedef void (*FeuilletLayoutVisitor)(void *context, const uint8_t *utf8, size_t length,
    const FeuilletGlyph *glyphs, size_t count);
FeuilletTextLayer feuillet_text_layout(const FeuilletDocument *document, size_t page,
    void *context, FeuilletLayoutVisitor visit);
