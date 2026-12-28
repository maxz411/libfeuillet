# libfeuillet

libfeuillet draws a scrolling column of PDF pages into a wgpu texture or a CPU pixel buffer. The host app controls input, frame scheduling and presentation. Rust, JavaScript and TypeScript hosts can use the same viewport operations.

## Password-protected PDFs

Use `Document::new_with_password(bytes, password)` in Rust or `feuillet_open_with_password` in [C](include/feuillet.h). A missing or incorrect password returns `LoadPdfError::Decryption(DecryptionError::PasswordProtected)` in Rust and sets `password_required` in C. The usual open functions still work for files that open without a password.

Native hosts can read the original PDF from `feuillet_source` without keeping another copy or reopening a changing file. The read-only bytes belong to the document and remain valid until `feuillet_close`.

## Annotation layer

Highlights, underlines, strike-outs, ink and notes are edited in a layer over the opened PDF, whose bytes never change. `Document::set_layer(&edits)` replaces the displayed layer with a list of additions, replacements and removals, in displayed page points from the top left, and the viewers' `set_layer` also redraws. Pages render from the PDF with that layer applied as an incremental update, written into room kept after the opened bytes rather than a new copy of the file. Saving takes its own edits, so the displayed layer can hold what the host won't save, such as a stroke still being drawn: `Document::save(&edits, unix_time)` returns the opened bytes followed by one incremental update. `Document::annotations(page)` lists the opened file's annotations, and `Document::edit_error()` says why a damaged file can't be edited. An encrypted file takes edits like any other and saves encrypted with the same password; `Document::encryption()` gives its permission flags and whether it was opened with the owner password, and `Document::may_annotate()` whether they allow annotating, which is for the host to honour. `Document::hit_tester()` takes an immutable snapshot of what is displayed, which can be queried from another thread while the document renders: its `hits(page, point, reach)` finds the annotations near a point, topmost first, measured against what each draws, and says whether the point is inside the area each marks. The C equivalents are `feuillet_set_layer`, `feuillet_save`, `feuillet_annotations`, `feuillet_hit_tester` with `feuillet_hits`, `feuillet_edit_status` and `feuillet_permissions`.

## Forms

`Document::form()` lists the fields of a PDF's form where they are displayed, with their values and choices, and what the file's signatures let a reader change. `Edit::Fill` in the layer gives a field its new value and draws it as the field says, also where the file has no appearance for it. Letters that neither the field's font nor the standard ones have come from `faces`, or, where that is empty, from the system's fonts in a build with `system-fonts` and `markdown` or `epub`. `Document::may_fill()` says whether an encrypted file's permissions allow it. The form's scripts don't run, and `Form::xfa` says when a form is also, or only, written in XFA, which isn't read. There are no C functions for forms.

## Printing

`Document::to_print(&pages)` gives a PDF of those pages alone, with the displayed layer and without the annotations that are only for the screen. A PDF's pages stay as sharp as the file, encrypted or not; other formats' become 300 dpi pictures. For a printer that takes pixels, open that PDF and draw its pages with `Renderer::tiles(page, scale)`, at any size and part by part. `Document::may_print()` says whether the file's permissions allow printing. None of this is in the web build or the C library.

## JavaScript and TypeScript

[Build and use the web module](web/README.md) for WebGPU, Canvas 2D and workers. The generated ES module, Wasm file and type declarations live together in `web/pkg`.

```js
import init, { Viewer } from "./pkg/libfeuillet.js";

await init();
const canvas = document.querySelector("canvas");
const bytes = new Uint8Array(await (await fetch("/paper.pdf")).arrayBuffer());
const viewer = await Viewer.create(canvas, bytes);
viewer.resize(1280, 800);
viewer.fitWidth();
function frame() {
  if (!viewer.render()) requestAnimationFrame(frame);
}
frame();
// Call viewer.free() when removing the viewer.
```

For software rendering, construct `new CpuViewer(bytes)`, set the size in physical pixels and call `renderTo(context2d)`. Use an OffscreenCanvas in a worker to keep the main thread responsive.

## Rust

```toml
[dependencies]
libfeuillet = { git = "https://github.com/maxz411/libfeuillet" }
wgpu = "30"
```

The package provides the `feuillet` crate, which re-exports wgpu, kurbo and Vello. The native host chooses the wgpu backends. The GPU path needs compute support for complex pages. Software rendering runs without an adapter.

```rust
use feuillet::{CpuViewer, Document, Viewer, wgpu};
use feuillet::kurbo::{Point, Vec2};

fn draw(device: &wgpu::Device, queue: &wgpu::Queue, bytes: Vec<u8>)
    -> Result<(), Box<dyn std::error::Error>>
{
    let mut viewer = Viewer::new(device, Document::new(bytes)?)?;
    viewer.resize(1280, 800);
    viewer.fit_width();
    viewer.scroll_by(Vec2::new(0.0, 60.0));
    let zoom = viewer.zoom() * 1.25;
    viewer.zoom_to(zoom, Point::new(640.0, 400.0));
    let texture = viewer.render(device, queue)?;
    // Sample the Rgba8Unorm texture at 1:1. A resize can replace it.
    Ok(())
}

fn software(bytes: Vec<u8>) -> Result<(), Box<dyn std::error::Error>> {
    let mut viewer = CpuViewer::new(Document::new(bytes)?);
    viewer.resize(1280, 800);
    viewer.fit_width();
    let rgba = viewer.render()?; // opaque RGBA8, top row first
    Ok(())
}
```

Both viewers have `open(document)`, `go_to(index)`, `page()` and `page_count()`. Page indices start at zero. Use physical pixels for the viewport, scroll deltas and zoom anchor. Zoom is in pixels per PDF point. To draw a page independently, use `Document::page_size(index)` and `Document::page_scene(index, scale)` for a Vello scene measured in points.

## Frame fidelity

[Hayro](https://github.com/LaurenzV/hayro) interprets the PDF. libfeuillet keeps page instructions in points and fits supported upright glyphs to the requested pixel size on the first frame of every zoom. Baselines snap to whole rows. Horizontal positions retain their fractional values. Antialiasing uses grayscale coverage.

For solid paths and text, [Vello](https://github.com/linebender/vello) computes analytic edge coverage in horizontal bands. Native builds process the bands in parallel. The GPU composites runs of coverage in paint order, and the CPU can blend them directly into memory. Vertical scrolling reuses bands at matching document coordinates and pixel scale. Stationary frames reuse the completed output. A zoom invalidates every old band.

Pages with images, masks, pattern paints, stroked text or complex blending use the full Vello GPU renderer or Hayro's software renderer. In software, pages with stroked text use the original outlines for both the stroke and fill so their edges stay aligned. A successful call draws all visible pages. No page is left blank to hit a deadline. Native viewers read ahead on a worker. Cold pages and complex scenes can block a frame. Browser builds do the work on the calling thread.

## Examples and checks

```sh
cargo run --release --example view -- paper.pdf
cargo run --release --example png -- paper.pdf page.png 3 2
cargo run --release --example frames -- paper.pdf cpu 3 6
cargo run --release --example frames -- paper.pdf gpu 3 6
cargo test --release --test frames
cargo test --release --test frames -- --include-ignored  # needs a GPU
```

The window supports mouse wheel, arrow keys, Page Up and Page Down, Home and End. Zoom with the buttons, pinch, Ctrl and the wheel or + and -. Press 0 to fit the width. Tab moves focus between the page and zoom buttons. Enter or Space activates a focused button. The PNG example takes a one-based page number and pixels per point.

The frame benchmark takes a backend, a one-based starting page and pixels per point. It times complete 3840×2160 frames paced at 120 Hz. It reports startup separately and counts each moving frame over 8.33 ms. GPU timing includes a queue wait on the low-power adapter. Neither measurement includes the host's display pass or monitor refresh. Performance varies with page content, viewport, system load and hardware. The frame tests compare the first result after each gesture with a cold render reached through the same input sequence.

## Limits

- The viewers leave selection, search, link activation, form editing and password entry to the host.
- The entire PDF stays in memory. The layout is one centered column with fixed gaps, or none in a continuous layout. Zoom ranges from 0.05 to 64 pixels per point.
- Raster images have finite source detail. The full GPU renderer bounds decoded images and rasterized shadings to 4096 pixels per side. A tiling pattern requiring more than 20,000 copies is omitted.
- Some PDF transparency features, including knockout groups and transfer functions on soft masks, have limited support. With mixed blend modes inside a nonrectangular clip, the GPU can lose the backdrop near the edge of the clip. The CPU and GPU compositors can differ in edge rounding and complex effects.
- Page indices passed directly to `Document::page_size`, `Document::page_scene`, `Document::text_lines` and `Document::text_layer` must be in range.

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.

## Native snapshots

Use `document.snapshot(index, document.page_size(index).to_rect(), 2048)` for a full page or pass a rectangle in displayed page points for a detail. The longest edge must be 1–4096 pixels. The software renderer returns tightly packed, opaque RGBA8 on white.

For C or Swift, build with `cargo build --release --lib` and link the dynamic library using [feuillet.h](include/feuillet.h). Use `feuillet_page_size(document, index)` to lay out each zero-based page in displayed points before rendering. Divide page-local coordinates by the corresponding width and height for normalized snapshot bounds. An invalid size is zero. Check open and snapshot results for null, keep document calls serial, and release each handle once. A snapshot owns its pixels independently of the document.

## Page text

`document.text_layer(index)` returns the PDF’s Unicode text layer in drawing order, including invisible OCR text. Each line has approximate typographic bounds in displayed page points. The same pass estimates the fraction covered by images without decoding pixels. It adds image bounding boxes clipped to the page, capped at one, so overlaps, clipping paths and transparency can inflate the estimate. For C and Swift, `feuillet_text_layer` returns the line count and image fraction and visits the lines synchronously with top-left, normalized bounds matching `feuillet_snapshot`. Copy each length-delimited UTF-8 string inside the callback. For lines alone use `document.text_lines(index)` or `feuillet_text_lines`.

For selection, `TextLine.glyphs` and the C callback from `feuillet_text_layout` give the bounds of each non-space glyph and its UTF-8 byte range within the line. Copy both buffers before the callback returns. Keep each range intact when selecting a ligature. Taking the text from the first selected byte through the last glyph’s end preserves the spaces between words.

Line grouping and word spacing use positions on the baseline. Text can differ from the visible page. Scans without an OCR layer and fonts without Unicode mappings may yield no text. Hosts can fall back to OCR on the rendered page.
