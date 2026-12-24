#pragma once
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
typedef struct FeuilletCancelToken FeuilletCancelToken;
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
// Opens a PDF directly from caller-owned memory (such as an mmap'd file)
// without copying it. On success (document != NULL), release(release_context)
// is called once on an arbitrary thread after feuillet_close and after every
// FeuilletRenderer and FeuilletHitTester derived from it have been released.
// On failure, release is not called and the caller retains ownership.
// release may be NULL if the memory outlives the process.
typedef void (*FeuilletReleaseCallback)(void *context);
FeuilletOpenResult feuillet_open_borrowed(const uint8_t *bytes, size_t length,
    const uint8_t *password, size_t password_length,
    FeuilletReleaseCallback release, void *release_context);
void feuillet_close(FeuilletDocument *document);
// Original input bytes of a file of any format, still encrypted for a
// protected PDF. Borrowed and read-only until feuillet_close. Do not modify or
// free this buffer.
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
// additions, skipping those flagged hidden. Making one is a document call like
// the others and borrows the document for this call only. The tester then
// holds its own copy of what it shows and borrows nothing: it stays valid and
// unchanged until feuillet_hit_tester_release, whatever the document does
// meanwhile (render, feuillet_set_layer, feuillet_close). Use it from any
// thread, from several at once, and release it once. A later successful
// feuillet_set_layer doesn't change it: it still shows the layer it captured,
// and its put indices still point into the put array of the feuillet_set_layer
// that made that layer, even if the later call cleared the layer with empty
// arrays. Make a new one to see the new layer. A null document returns null.
typedef struct FeuilletHitTester FeuilletHitTester;
FeuilletHitTester *feuillet_hit_tester(const FeuilletDocument *document);
void feuillet_hit_tester_release(FeuilletHitTester *tester);
// Visits every annotation the tester shows within reach of (x, y) on a page,
// topmost first, both in displayed page points. object is 0 for an added one.
// put is the index into the put array of the feuillet_set_layer the tester
// was made after that shows it, SIZE_MAX for an untouched file annotation.
// distance is how far the point is from what it draws, zero on it. inside
// says whether the point is in the area it marks: markup's quads, a note's
// rectangle, never ink. The tester is borrowed for this call: do not release
// it in visit. Returns the count, zero for an invalid page or handle.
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
// DAMAGED: feuillet_set_layer and feuillet_save fail. UNSUPPORTED: the file
// isn't a PDF, which is the only format that takes annotations: they fail too
// (except a feuillet_set_layer with nothing in it, which succeeds),
// feuillet_annotations visits nothing, feuillet_hits finds nothing and
// feuillet_permissions is false. A null handle returns 0.
typedef enum {
    FEUILLET_EDITABLE = 1, FEUILLET_NOT_PERMITTED, FEUILLET_DAMAGED, FEUILLET_UNSUPPORTED
} FeuilletEditStatus;
FeuilletEditStatus feuillet_edit_status(const FeuilletDocument *document);
// Whether the file is encrypted. If it is, sets *permissions to its /P flags
// and *owner to whether it was opened with the owner password. Either pointer
// may be null.
bool feuillet_permissions(const FeuilletDocument *document, uint32_t *permissions,
    bool *owner);

// Formats other than PDF. Everything above works on a document of any format:
// pages, snapshots and text are the same calls. PDF is always built in; DjVu,
// EPUB and Markdown each need libfeuillet built with their cargo feature
// (djvu, epub, markdown), and fail to open as unsupported without it. The C
// API passes no fonts of its own, so EPUB and Markdown also need the
// system-fonts feature, unless a book embeds its fonts: a file left with no
// font to set its text in fails to open as unsupported.
typedef enum {
    FEUILLET_FORMAT_DETECT, FEUILLET_FORMAT_PDF, FEUILLET_FORMAT_DJVU, FEUILLET_FORMAT_EPUB,
    FEUILLET_FORMAT_MARKDOWN
} FeuilletFormat;
// The pages an EPUB or Markdown file is laid out into, in points: the page,
// the empty border inside each of its edges, and the size of the document's
// normal text, with which everything in it scales. The default is a 612 by
// 792 page with margins of 72 at the top and bottom and 90 at the sides, and
// 12 point text. A page side or text size that is zero, negative or not a
// number takes its default, and so does a margin that is negative or not a
// number; a margin of zero is no margin. Sides are kept within 144 to 14400,
// the text within 6 to 48, and each margin within a third of its side. Pass
// the system's paper size for the page. continuous lays each section out as
// one unbroken column, cut into pages of about the page's height that are
// each exactly as tall as their share of it, with the top margin only on a
// section's first page and the bottom margin only on its last: stacked with
// no gap they read as one column. Forced page breaks don't cut it, and pages
// differ in height. It is off by default. With has_start, a page begins with
// the line or block holding the location start, wherever the pages before it
// end, so a new layout can keep what is at the top of a page there; a
// continuous layout ignores it.
typedef struct { uint32_t section, offset; } FeuilletLocation;
typedef struct {
    double page_width, page_height;
    double margin_top, margin_right, margin_bottom, margin_left;
    double font_size;
    bool continuous;
    bool has_start;
    FeuilletLocation start;
} FeuilletLayout;
// Reads a file a Markdown document refers to: an image beside it. path is
// UTF-8 without a terminator, as the document wrote it after percent-decoding,
// relative to the document: "images/plot.png", "../logo.png". It never has a
// scheme, a leading slash or backslash, or a drive. Hand the file's bytes to
// write(sink, bytes, length), in one call or several, before returning true;
// return false if there is no such file or it may not be read. Call write
// serially, on the thread the reader was called on, and only before the
// reader returns. Called only inside feuillet_open_with, on its thread, once
// for each distinct path.
typedef void (*FeuilletResourceSink)(void *sink, const uint8_t *bytes, size_t length);
typedef bool (*FeuilletResourceReader)(void *context, const uint8_t *path, size_t path_length,
    void *sink, FeuilletResourceSink write);
// format: DETECT tells PDF, DjVu and EPUB apart by their first bytes, and
// tries anything else as a PDF. Markdown has no signature: name it, from the
// file's extension. password is as for feuillet_open_with_password, and only
// a PDF uses it. layout is only used by EPUB and Markdown, and null is the
// default layout. read_resource may be null, and then Markdown images show
// their alternative text.
typedef struct {
    FeuilletFormat format;
    const uint8_t *password;
    size_t password_length;
    const FeuilletLayout *layout;
    void *resource_context;
    FeuilletResourceReader read_resource;
} FeuilletOpenOptions;
// PASSWORD: a PDF's password is missing or incorrect. UNSUPPORTED: the format
// isn't recognised or isn't built in, or an EPUB or Markdown file has no font
// to set its text in. PROTECTED: an EPUB with DRM, which is
// never decrypted. FIXED_LAYOUT: a fixed-layout EPUB whose pages aren't
// single images. DAMAGED: anything else, including null bytes.
typedef enum {
    FEUILLET_OPENED = 1, FEUILLET_OPEN_PASSWORD, FEUILLET_OPEN_UNSUPPORTED,
    FEUILLET_OPEN_PROTECTED, FEUILLET_OPEN_FIXED_LAYOUT, FEUILLET_OPEN_DAMAGED
} FeuilletOpenStatus;
// document is null unless status is FEUILLET_OPENED.
typedef struct { FeuilletDocument *document; FeuilletOpenStatus status; } FeuilletOpened;
// Opens a file of any format. Input is copied; options is borrowed for the
// call, and null means every field zero.
FeuilletOpened feuillet_open_with(const uint8_t *bytes, size_t length,
    const FeuilletOpenOptions *options);
// The format a document was opened as. A null handle returns DETECT.
FeuilletFormat feuillet_format(const FeuilletDocument *document);
// Whether the document's pages come from a layout (EPUB, Markdown, but not a
// fixed-layout EPUB), and if so, sets *layout to it with every default and
// limit applied. layout may be null.
bool feuillet_layout(const FeuilletDocument *document, FeuilletLayout *layout);
// The colors, 0xRRGGBB, that take the place of black text on white paper in a
// document feuillet_layout is true for. The document's own colors keep their
// hue and their place between text and paper, as do those of pictures drawn on
// white, such as diagrams. Photos keep theirs, and stand on white where they
// are transparent if the paper is the darker.
typedef struct { uint32_t paper, text; } FeuilletTheme;
// The same document drawn in a theme, or as it is for null, on the same pages
// without a new layout: a new handle to release with feuillet_close,
// independent of the first, which stays valid and unchanged. Documents laid
// out again from it have its theme. Null if feuillet_layout is false for the
// document.
FeuilletDocument *feuillet_themed(const FeuilletDocument *document,
    const FeuilletTheme *theme);
// Whether the document has a theme, and if so, sets *theme to it. theme may be
// null.
bool feuillet_theme(const FeuilletDocument *document, FeuilletTheme *theme);
// The same document laid out again, sharing what was parsed: a new handle to
// release with feuillet_close, independent of the first, which stays valid and
// unchanged. Its page count, page sizes, text and destinations are its own;
// find your place in it with feuillet_resolve. Null if feuillet_layout is
// false for the document. A null layout is the default layout. cancel may be
// null; once it is cancelled the call soon returns null.
FeuilletDocument *feuillet_relayout(const FeuilletDocument *document,
    const FeuilletLayout *layout, const FeuilletCancelToken *cancel);
// As feuillet_relayout, but only the text around near: at least above points
// of its section before it and below points from it on, into the next sections.
// The rest has no pages, and there is no table of contents. What it lays out
// is as in the whole document, fast enough to follow a changing text size.
FeuilletDocument *feuillet_relayout_near(const FeuilletDocument *document,
    const FeuilletLayout *layout, FeuilletLocation near, double above,
    double below);
// A FeuilletLocation is a position in the content that survives a new layout,
// a restart and, for Markdown, an edit of the file. Store both numbers; they
// are opaque.
// A place in this document as it is laid out now: a zero-based page and, if
// has_point, a point on it as fractions of its width and height from the top
// left. Without a point it is the top of the page.
typedef struct { size_t page; double x, y; bool has_point; } FeuilletDestination;
// The location of what is shown at y, a fraction of the page's height from
// its top: the first content at or below it. An invalid page or handle
// returns {0,0}.
FeuilletLocation feuillet_locate(const FeuilletDocument *document, size_t page, double y);
// Where a location is in this document, which may be the one it came from, a
// feuillet_relayout of it, or the same file opened again. Never fails: a
// location past the end is the end of the last page. A null handle returns
// page 0 without a point.
FeuilletDestination feuillet_resolve(const FeuilletDocument *document,
    FeuilletLocation location);
// Where a location in `from` is in `to`, a later version of the same file
// opened again: for Markdown it follows the edit between the two, so a file
// being written keeps its place when it is reloaded. For any other format,
// or a null handle, returns the location unchanged.
FeuilletLocation feuillet_carry(const FeuilletDocument *from, FeuilletLocation location,
    const FeuilletDocument *to);
// The table of contents, each entry before its children, which have a depth
// one greater; top-level entries have depth 0. title is UTF-8 without a
// terminator, borrowed for the callback, trimmed and never empty. An entry
// without a destination only groups its children. A PDF's is its outline as
// the opened file has it. Returns the number of entries, 0 for a null handle.
// Do not close or reenter the document in visit.
typedef void (*FeuilletOutlineVisitor)(void *context, size_t depth, const uint8_t *title,
    size_t title_length, bool has_destination, FeuilletDestination destination);
size_t feuillet_outline(const FeuilletDocument *document, void *context,
    FeuilletOutlineVisitor visit);
// The links on a page, back to front: where two overlap, the later one is on
// top. Bounds are fractions of the page from its top left. A link either
// jumps within the document (url is null, destination is where to) or leads
// outside it (url is UTF-8 without a terminator, borrowed for the callback,
// exactly as the document wrote it: a URL with a scheme, or a path relative
// to the document; destination is then zero). libfeuillet never fetches a
// url: the host decides what to open. A PDF's are its link annotations as the
// opened file has them. Returns the number of links, 0 for an invalid page or
// handle. Do not close or reenter the document in visit.
typedef void (*FeuilletLinkVisitor)(void *context, double left, double top, double right,
    double bottom, const uint8_t *url, size_t url_length, FeuilletDestination destination);
size_t feuillet_links(const FeuilletDocument *document, size_t page, void *context,
    FeuilletLinkVisitor visit);

// Immutable, thread-safe snapshot of what the document currently displays for
// concurrent page rendering, text extraction, links, and outline reads across
// threads. Many threads may call renderer entry points on the same
// FeuilletRenderer at once, even while the document changes its layer or after
// feuillet_close. Later feuillet_set_layer calls do not affect existing
// renderers; take a new handle after each layer change. Release each handle once.
typedef struct FeuilletRenderer FeuilletRenderer;
FeuilletRenderer *feuillet_renderer(const FeuilletDocument *document);
void feuillet_renderer_release(FeuilletRenderer *renderer);
size_t feuillet_renderer_count(const FeuilletRenderer *renderer);
FeuilletSize feuillet_renderer_page_size(const FeuilletRenderer *renderer, size_t page);
// Cancellation token shared across threads to abort an in-flight render, layout or
// text extraction. Safe to call feuillet_cancel from any thread. Keep token
// alive until every call that was passed it has returned, then release once.
FeuilletCancelToken *feuillet_cancel_token_new(void);
void feuillet_cancel(const FeuilletCancelToken *token);
void feuillet_cancel_token_release(FeuilletCancelToken *token);
typedef enum {
    FEUILLET_PIXEL_FORMAT_RGBA8 = 0,
    FEUILLET_PIXEL_FORMAT_BGRA8 = 1
} FeuilletPixelFormat;
typedef enum {
    FEUILLET_RENDER_OK = 0,
    FEUILLET_RENDER_INVALID = 1,
    FEUILLET_RENDER_CANCELLED = 2
} FeuilletRenderStatus;
typedef struct { uint16_t width, height; } FeuilletPixelSize;
// Exact pixel dimensions produced by feuillet_render_into or
// feuillet_renderer_snapshot for the given normalized region and longest_edge.
// Returns {0,0} on invalid arguments.
FeuilletPixelSize feuillet_snapshot_size(const FeuilletRenderer *renderer, size_t page,
    double left, double top, double right, double bottom, uint16_t longest_edge);
// Renders directly into a caller-owned pixel buffer (for example a locked
// IOSurface) without allocating an intermediate full-page image on unannotated
// pages. stride is bytes per row (multiple of 4, at least width * 4), and
// length must be at least height * stride, all of it initialized memory.
// Preserves trailing padding bytes [width * 4, stride) on return (including on
// cancellation) and never writes past height * stride. The padding is copied
// aside while the page draws, so keep stride close to width * 4: a tile of a
// much wider canvas is cheaper drawn into its own buffer. cancel may be NULL.
// On FEUILLET_RENDER_CANCELLED, pixel contents within the first width * 4
// bytes per row are unspecified and internal caches remain consistent.
FeuilletRenderStatus feuillet_render_into(const FeuilletRenderer *renderer, size_t page,
    double left, double top, double right, double bottom, uint16_t longest_edge,
    uint8_t *pixels, size_t length, size_t stride, FeuilletPixelFormat format,
    const FeuilletCancelToken *cancel);
// As feuillet_render_into for a page of a layout, but only what is in front of
// its backgrounds and borders: words, pictures and rules, on transparent
// pixels with premultiplied color. INVALID for a PDF.
FeuilletRenderStatus feuillet_render_ink_into(const FeuilletRenderer *renderer, size_t page,
    double left, double top, double right, double bottom, uint16_t longest_edge,
    uint8_t *pixels, size_t length, size_t stride, FeuilletPixelFormat format,
    const FeuilletCancelToken *cancel);
// The parts of a page of a layout, back to front, to animate from one layout
// to the next: section and place are the same for the same content in every
// layout, and almost always unique. Bounds are fractions of the page. An ink
// part is a word, picture or list marker, to cut out of
// feuillet_render_ink_into's pixels. Any other is a box, with an RGBA
// background and, inside its bounds, its top, right, bottom and left borders,
// their widths in points. Calls visit once with them all, borrowed for the
// call, and returns their number, 0 for a page that isn't laid out here.
typedef struct { double width; uint8_t color[4]; } FeuilletBorder;
typedef struct {
    uint32_t section, place;
    double left, top, right, bottom;
    bool ink;
    uint8_t background[4];
    FeuilletBorder borders[4];
} FeuilletPart;
typedef void (*FeuilletPartVisitor)(void *context, const FeuilletPart *parts, size_t count);
size_t feuillet_renderer_parts(const FeuilletRenderer *renderer, size_t page, void *context,
    FeuilletPartVisitor visit);
// Thread-safe, cancellable owning snapshot (same semantics as feuillet_snapshot).
// cancel may be NULL. Returns NULL on invalid arguments or cancellation.
FeuilletSnapshot *feuillet_renderer_snapshot(const FeuilletRenderer *renderer, size_t page,
    double left, double top, double right, double bottom, uint16_t longest_edge,
    const FeuilletCancelToken *cancel);
// Thread-safe, cancellable text extraction from a FeuilletRenderer. cancel may
// be NULL. If cancelled, visits no lines and returns {0,0}.
FeuilletTextLayer feuillet_renderer_text_layer(const FeuilletRenderer *renderer, size_t page,
    void *context, FeuilletLineVisitor visit, const FeuilletCancelToken *cancel);
FeuilletTextLayer feuillet_renderer_text_layout(const FeuilletRenderer *renderer, size_t page,
    void *context, FeuilletLayoutVisitor visit, const FeuilletCancelToken *cancel);
// Thread-safe outline and link reads from a FeuilletRenderer (same semantics as
// feuillet_outline and feuillet_links).
size_t feuillet_renderer_outline(const FeuilletRenderer *renderer, void *context,
    FeuilletOutlineVisitor visit);
size_t feuillet_renderer_links(const FeuilletRenderer *renderer, size_t page, void *context,
    FeuilletLinkVisitor visit);
