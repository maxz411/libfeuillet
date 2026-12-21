# libfeuillet for JavaScript

The same ES module exports a WebGPU canvas viewer and a CPU renderer. It includes TypeScript declarations and works in a window or a worker. Build it from the repository root with Node 24 and Rust installed.

```sh
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --locked --version 0.2.130
node web/build.mjs
```

Copy `web/pkg/` into your app. Keep `libfeuillet.js` and `libfeuillet_bg.wasm` together and serve the latter as `application/wasm`. The module uses WebAssembly SIMD. WebGPU requires a secure context such as HTTPS or localhost.

For a protected PDF, pass its password as the last argument to `Viewer.create(canvas, bytes, password)`, `new CpuViewer(bytes, password)` or `viewer.open(bytes, password)`. A missing or incorrect password throws an error and leaves any open file in place.

The module opens PDF alone unless built with other formats, for example `node web/build.mjs --features epub,markdown,math`. In place of a password, pass `{ format, password, layout, resources, fonts }`, typed as `OpenOptions` in the declarations. Markdown must be named with `format: "markdown"`; `resources(path)` returns the bytes of a file it refers to by relative path, such as an image, synchronously.

`relayout(layout)` lays an EPUB or Markdown document out again at a new page or text size and keeps the place. `outline()` and `links(page)` give destinations for `goToDestination(to)`, and `location()` is the place at the top of the view for `goToLocation(to)`. Files other than PDF take no annotations.

## WebGPU

Give the canvas a CSS size independent of its backing dimensions. The example uses a canvas that is 800 by 600 CSS pixels.

```js
import init, { Viewer } from "./pkg/libfeuillet.js";

await init();
const canvas = document.querySelector("canvas");
const pdf = new Uint8Array(await (await fetch("/paper.pdf")).arrayBuffer());
const viewer = await Viewer.create(canvas, pdf);
viewer.resize(Math.round(800 * devicePixelRatio), Math.round(600 * devicePixelRatio));
viewer.fitWidth();

let pending = 0;
function draw() {
  pending = 0;
  if (!viewer.render()) schedule();
}
function schedule() {
  if (!pending) pending = requestAnimationFrame(draw);
}
schedule();

function wheel(event) {
  event.preventDefault();
  const rect = canvas.getBoundingClientRect();
  const sx = canvas.width / rect.width;
  const sy = canvas.height / rect.height;
  const unit = [1, 16, rect.height][event.deltaMode];
  if (event.ctrlKey) {
    const zoom = viewer.zoom * Math.exp(-event.deltaY * unit / 400);
    viewer.zoomTo(zoom, (event.clientX - rect.left) * sx, (event.clientY - rect.top) * sy);
  } else {
    viewer.scrollBy(event.deltaX * unit * sx, event.deltaY * unit * sy);
  }
  schedule();
}
canvas.addEventListener("wheel", wheel, { passive: false });

function dispose() {
  cancelAnimationFrame(pending);
  canvas.removeEventListener("wheel", wheel);
  viewer.free();
}
```

Call `resize(width, height)` and schedule a frame when the display scale or layout changes. Use physical pixels throughout. `resize` updates both the WebGPU surface and the canvas backing dimensions. Avoid stretching a previous frame with CSS.

`Viewer.create` accepts an `HTMLCanvasElement` or an `OffscreenCanvas`. For large documents, transfer an unused canvas to a worker with `transferControlToOffscreen()` and initialize libfeuillet there. PDF interpretation and command encoding run on the calling thread. `render()` returns `true` when the frame has been submitted to WebGPU and `false` for a temporary surface failure. It throws on a lost surface. Recreate the viewer if the device is lost.

## CPU

Use `renderTo(context)` to draw directly to an HTML canvas or OffscreenCanvas without WebGPU. The host sets the canvas backing dimensions and passes the same size to the viewer. This path skips the intermediate copy of the entire frame into a JavaScript array.

```js
import init, { CpuViewer } from "./pkg/libfeuillet.js";

await init();
const viewer = new CpuViewer(pdf);
viewer.resize(canvas.width, canvas.height);
viewer.fitWidth();
const ctx = canvas.getContext("2d");
viewer.renderTo(ctx);
viewer.free();
```

For raw pixels, `render()` returns a new `Uint8ClampedArray` of packed RGBA rows. To reuse a destination, call `renderInto(buffer)` with a `Uint8ClampedArray` of exactly four bytes per pixel.

Both viewers accept a `Uint8Array` of a file's bytes. `open(bytes)` replaces the document and preserves zoom. `page` and `goTo(index)` use zero-based pages. `pageCount` gives their total. `zoom` is measured in pixels per point and `zoomTo(scale, x, y)` holds the selected canvas pixel fixed when scrolling allows it. After changing the view, render again. Call `free()` when the host removes the viewer.

## Browser test

With Chrome installed, run `npm ci --prefix web` and `npm test --prefix web` after building. The test loads the generated files with Playwright, renders a two-page PDF, checks pixels and compares the first zoomed frame against a fresh render, then checks open options, outline, links and locations. Chrome runs headlessly with software WebGPU enabled for CI.
