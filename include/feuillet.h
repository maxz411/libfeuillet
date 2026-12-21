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
// Annotation layer: edits drawn over the opened PDF, which is never modified.
// Snapshots and text read the PDF with the layer applied; feuillet_source and
// feuillet_annotations read the file as opened. Geometry is in displayed page
// points from the page's top left, unlike the fractions above.
typedef enum {
    FEUILLET_HIGHLIGHT, FEUILLET_UNDERLINE, FEUILLET_STRIKEOUT, FEUILLET_INK, FEUILLET_NOTE
} FeuilletAnnotationKind;
typedef struct { double x, y; } FeuilletPoint;
// object 0 is a new annotation; otherwise the file's object it stands for.
// color is 0xRRGGBB. width is the ink stroke width in points. The note
// rectangle places a note. Markup takes four points per quad: top-left,
// top-right, bottom-left, bottom-right in reading direction. Ink takes every
// stroke's points in order, with stroke_lengths counting each stroke's points.
// contents and name (/NM, empty for none) are UTF-8 without a terminator.
// All buffers are borrowed.
typedef struct {
    size_t page;
    FeuilletAnnotationKind kind;
    uint32_t object;
    uint16_t generation;
    uint32_t color, flags;
    double width;
    double note_left, note_top, note_right, note_bottom;
    const FeuilletPoint *points;
    size_t point_count;
    const size_t *stroke_lengths;
    size_t stroke_count;
    const uint8_t *contents;
    size_t contents_length;
    const uint8_t *name;
    size_t name_length;
} FeuilletAnnotation;
// Visits the highlight, underline, strike-out, ink and note annotations the
// opened file has on a page, except one more than one page lists, which
// can't be edited and only draws. The annotation and its buffers are borrowed for
// this callback only; do not close or reenter the document in visit. Returns
// the count, zero for an invalid page or handle.
typedef void (*FeuilletAnnotationVisitor)(void *context,
    const FeuilletAnnotation *annotation, bool has_appearance);
size_t feuillet_annotations(const FeuilletDocument *document, size_t page,
    void *context, FeuilletAnnotationVisitor visit);
// Replaces the displayed layer: puts each annotation (new, or over its
// object), then removes each listed object. Empty arrays show the opened PDF
// again. Arrays are borrowed for this call. The displayed layer is never
// saved, so it can show what the host won't save, such as a stroke still being
// drawn. Returns false and keeps the previous layer if the file can't be
// edited or an edit doesn't apply.
typedef struct { size_t page; uint32_t object; uint16_t generation; } FeuilletRemoval;
bool feuillet_set_layer(FeuilletDocument *document,
    const FeuilletAnnotation *put, size_t put_count,
    const FeuilletRemoval *remove, size_t remove_count);
// What the document displays now, for hit-testing: the opened file's
// annotations of the kinds above as the layer leaves them, then the layer's
// additions, skipping those flagged hidden. It is immutable and independent
// of the document: use it from any thread, even while the document renders,
// and release it once, before or after feuillet_close. Make a new one after
// each successful feuillet_set_layer. A null document returns null.
typedef struct FeuilletHitTester FeuilletHitTester;
FeuilletHitTester *feuillet_hit_tester(const FeuilletDocument *document);
void feuillet_hit_tester_release(FeuilletHitTester *tester);
// Visits every annotation the tester shows within reach of (x, y) on a page,
// topmost first, both in displayed page points. object is 0 for an added one.
// put is the index into the put array of the feuillet_set_layer the tester
// was made after that shows it, SIZE_MAX for an untouched file annotation.
// distance is how far the point is from what it draws, zero on it. inside
// says whether the point is in the area it marks: markup's quads, a note's
// rectangle, never ink. Returns the count, zero for an invalid page or handle.
typedef void (*FeuilletHitVisitor)(void *context, uint32_t object,
    uint16_t generation, size_t put, FeuilletAnnotationKind kind, double distance,
    bool inside);
size_t feuillet_hits(const FeuilletHitTester *tester, size_t page,
    double x, double y, double reach, void *context, FeuilletHitVisitor visit);
// The file to save: the opened bytes followed by one incremental update with
// these edits, given as for feuillet_set_layer, each written annotation dated
// modified (Unix seconds). Empty arrays give the opened bytes. The displayed
// layer is neither read nor changed. Returns {NULL,0} on failure. Free the
// bytes once with feuillet_free_bytes.
typedef struct { uint8_t *bytes; size_t length; } FeuilletBytes;
FeuilletBytes feuillet_save(const FeuilletDocument *document,
    const FeuilletAnnotation *put, size_t put_count,
    const FeuilletRemoval *remove, size_t remove_count, int64_t modified);
void feuillet_free_bytes(FeuilletBytes bytes);
// Whether the file takes edits. NOT_PERMITTED: an encrypted file opened
// without its owner password whose permissions don't grant adding or changing
// annotations (bit 6); edits still apply, honouring it is up to the host.
// DAMAGED: feuillet_set_layer and feuillet_save fail. A null handle returns 0.
typedef enum { FEUILLET_EDITABLE = 1, FEUILLET_NOT_PERMITTED, FEUILLET_DAMAGED } FeuilletEditStatus;
FeuilletEditStatus feuillet_edit_status(const FeuilletDocument *document);
// Whether the file is encrypted. If it is, sets *permissions to its /P flags
// and *owner to whether it was opened with the owner password. Either pointer
// may be null.
bool feuillet_permissions(const FeuilletDocument *document, uint32_t *permissions,
    bool *owner);
