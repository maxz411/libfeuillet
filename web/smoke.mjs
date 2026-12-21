// Exercise the shipped module in a secure browser context. All requests stay local.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { chromium } from "playwright-core";

function pdf(mediaBox = "100 100") {
  // Two pages with different colors, a thin rule and text on a fractional baseline.
  const stream = (rgb) => {
    const body = rgb + " rg 0 0 100 100 re f 0 g 4 50 92 0.4 re f BT /F 10 Tf 4 70.3 Td (Page) Tj ET";
    return "<< /Length " + body.length + " >>\nstream\n" + body + "\nendstream";
  };
  const objects = [
    "<< /Type /Catalog /Pages 2 0 R >>",
    "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 " + mediaBox + "] /Resources << /Font << /F 7 0 R >> >> >>",
    "<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>",
    "<< /Type /Page /Parent 2 0 R /Contents 6 0 R >>",
    stream("1 0 0"),
    stream("0 0 1"),
    "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
  ];
  let data = "%PDF-1.7\n";
  let xref = "xref\n0 8\n0000000000 65535 f \n";
  objects.forEach((object, i) => {
    xref += String(data.length).padStart(10, "0") + " 00000 n \n";
    data += (i + 1) + " 0 obj\n" + object + "\nendobj\n";
  });
  return data + xref + "trailer\n<< /Size 8 /Root 1 0 R >>\nstartxref\n" + data.length + "\n%%EOF\n";
}

function linked() {
  // Two pages, an outline entry for the second, and on the first a link to it and a web link.
  const objects = [
    "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R >>",
    "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 200 300] >>",
    "<< /Type /Page /Parent 2 0 R /Annots [7 0 R 8 0 R] >>",
    "<< /Type /Page /Parent 2 0 R >>",
    "<< /Type /Outlines /First 6 0 R /Last 6 0 R >>",
    "<< /Title (Second) /Parent 5 0 R /Dest [4 0 R /XYZ 0 200 0] >>",
    "<< /Type /Annot /Subtype /Link /Rect [10 250 60 270] /Dest [4 0 R /Fit] >>",
    "<< /Type /Annot /Subtype /Link /Rect [10 200 60 220] /A << /S /URI /URI (https://example.com/) >> >>",
  ];
  let data = "%PDF-1.7\n";
  let xref = "xref\n0 9\n0000000000 65535 f \n";
  objects.forEach((object, i) => {
    xref += String(data.length).padStart(10, "0") + " 00000 n \n";
    data += (i + 1) + " 0 obj\n" + object + "\nendobj\n";
  });
  return data + xref + "trailer\n<< /Size 9 /Root 1 0 R >>\nstartxref\n" + data.length + "\n%%EOF\n";
}

const browser = await chromium.launch({
  channel: "chrome",
  args: [
    "--enable-unsafe-webgpu", "--enable-unsafe-swiftshader", "--use-angle=swiftshader",
    // Use a single software Vulkan implementation in headless Linux CI.
    ...(process.platform === "linux" ? [
      "--enable-features=Vulkan", "--use-vulkan=swiftshader", "--disable-vulkan-surface",
    ] : []),
  ],
});
try {
  const page = await browser.newPage();
  const errors = [];
  page.on("pageerror", (err) => errors.push(err.message));
  page.on("console", (msg) => {
    if (msg.type() === "error") errors.push(msg.text());
    console.log(msg.text());
  });
  await page.route("**/*", async (route) => {
    const path = new URL(route.request().url()).pathname.slice(1);
    if (!path) return route.fulfill({ contentType: "text/html", body: "<canvas></canvas>" });
    if (path !== "libfeuillet.js" && path !== "libfeuillet_bg.wasm") return route.abort();
    await route.fulfill({ path: join(import.meta.dirname, "pkg", path) });
  });
  await page.goto("https://libfeuillet.test/");
  await page.evaluate(async ([pdf, fractional, protectedPDF, linked]) => {
    const { default: init, Viewer, CpuViewer } = await import("/libfeuillet.js");
    await init();
    const bytes = new TextEncoder().encode(pdf);
    const check = (ok, message) => {
      if (!ok) throw new Error(message);
    };
    for (const canvas of [null, document.querySelector("canvas"), new OffscreenCanvas(1, 1)]) {
      const view = canvas ? await Viewer.create(canvas, bytes) : new CpuViewer(bytes);
      view.resize(200, 200);
      view.fitWidth();
      if (canvas) check(canvas.width === 200 && canvas.height === 200, "resize");
      check(view.pageCount === 2 && view.page === 0 && view.zoom === 2, "document");
      const ctx = new OffscreenCanvas(200, 200).getContext("2d", { willReadFrequently: true });
      // Capture the actual frame before the browser can recycle its swapchain
      // texture. Read back with a queue fence, independent of the desktop compositor.
      const gpu = canvas?.getContext("webgpu");
      const config = gpu?.getConfiguration();
      if (gpu) {
        config.device.lost.then(({reason, message}) => console.log("Device lost", reason, message));
        config.device.addEventListener("uncapturederror", (event) => {
          throw new Error(event.error.message);
        });
        gpu.configure({ ...config, usage: config.usage | GPUTextureUsage.COPY_SRC });
      }
      const backend = canvas?.constructor.name ?? "CPU";
      console.log("Testing", backend, config?.format ?? "RGBA");
      async function frame() {
        const output = view.render();
        if (!canvas) {
          check(output instanceof Uint8ClampedArray && output.length === 160000, "RGBA");
          return output;
        }
        check(output, "canvas presentation");
        const { device } = config;
        const stride = Math.ceil(800 / 256) * 256;
        const buffer = device.createBuffer({
          size: stride * 200,
          usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ,
        });
        const encoder = device.createCommandEncoder();
        encoder.copyTextureToBuffer(
          { texture: gpu.getCurrentTexture() },
          { buffer, bytesPerRow: stride },
          [200, 200],
        );
        device.queue.submit([encoder.finish()]);
        await buffer.mapAsync(GPUMapMode.READ);
        const raw = new Uint8Array(buffer.getMappedRange());
        const rgba = new Uint8Array(200 * 800);
        for (let y = 0; y < 200; y++) {
          rgba.set(raw.subarray(y * stride, y * stride + 800), y * 800);
        }
        buffer.destroy();
        if (config.format === "bgra8unorm") {
          for (let i = 0; i < rgba.length; i += 4) {
            [rgba[i], rgba[i + 2]] = [rgba[i + 2], rgba[i]];
          }
        }
        return rgba;
      }
      const first = await frame();
      check(first[0] === 255 && first[2] === 0, backend + " first pixel " + first.slice(0, 4));
      check(first.some((v, i) => i % 4 === 0 && i < 80 * 800 && v < 128), "glyphs");
      const image = new ImageData(200, 200);
      if (!canvas) {
        view.renderInto(image.data);
        check(image.data.every((v, i) => v === first[i]), "first CPU frame");
        const element = document.createElement("canvas");
        element.width = element.height = 200;
        for (const target of [element.getContext("2d"), ctx]) {
          view.renderTo(target);
          const pixels = target.getImageData(0, 0, 200, 200).data;
          check(pixels.every((v, i) => v === first[i]), "direct Canvas 2D frame");
        }
        let failed = false;
        try { view.renderInto(image.data.subarray(4)); } catch { failed = true; }
        check(failed, "reject undersized buffer");
      }
      view.goTo(1);
      if (!canvas) view.renderInto(image.data);
      const next = await frame();
      check(view.page === 1 && next[0] === 0 && next[2] === 255, "page jump");
      if (!canvas) check(image.data.every((v, i) => v === next[i]), "reuse CPU buffer");
      view.scrollBy(0, -224);
      check(view.page === 0, "scroll");
      view.zoomTo(2.137, 0, 0);
      const moving = await frame();
      check(moving.some((v, i) => v !== first[i]), "zoom did not redraw");
      view.open(bytes);
      const fresh = await frame();
      check(moving.every((v, i) => v === fresh[i]), "zoom differs from fresh render");
      view.scrollBy(0, 31);
      const scrolled = await frame();
      view.open(bytes);
      view.scrollBy(0, 31);
      const jumped = await frame();
      check(scrolled.every((v, i) => v === jumped[i]), "scroll differs from fresh render");
      let failed = false;
      try { view.open(new Uint8Array()); } catch { failed = true; }
      check(failed && view.pageCount === 2, "invalid PDF must leave current document intact");
      failed = false;
      try { view.open(new Uint8Array(protectedPDF), "wrong"); } catch { failed = true; }
      check(failed && view.pageCount === 2, "wrong password changed the document");
      view.open(new Uint8Array(protectedPDF), "reader");
      check(view.pageCount === 1, "open with password");
      view.open(new Uint8Array(protectedPDF), { password: "reader", format: "pdf" });
      check(view.pageCount === 1 && view.format === "pdf", "open with options");
      failed = false;
      try { view.open(new TextEncoder().encode("# Notes"), { format: "markdown" }); } catch { failed = true; }
      check(failed && view.pageCount === 1, "a format not built in must leave the document intact");

      view.open(new TextEncoder().encode(linked));
      check(view.layout === undefined && !view.relayout({ fontSize: 16 }), "PDF has no layout");
      const [width, height] = view.pageSize(0);
      check(width === 200 && height === 300, "page size");
      const outline = view.outline();
      check(outline.length === 1 && outline[0].title === "Second" && outline[0].children.length === 0, "outline");
      check(outline[0].destination.page === 1 && outline[0].destination.y === 100, "outline destination");
      const links = view.links(0);
      check(links.length === 2 && view.links(1).length === 0, "links");
      check(links[0].left === 10 && links[0].top === 30 && links[0].right === 60 && links[0].bottom === 50, "link area");
      check(links[0].destination.page === 1 && links[0].url === undefined, "link destination");
      check(links[1].url === "https://example.com/" && links[1].destination === undefined, "web link");
      const start = view.location();
      view.goToDestination(outline[0].destination);
      check(view.page === 1, "go to destination");
      view.goToLocation(start);
      check(view.page === 0, "go to location");
      view.free();
    }
    const unlocked = new CpuViewer(new Uint8Array(protectedPDF), "reader");
    check(unlocked.pageCount === 1, "create with password");
    unlocked.free();
    const view = new CpuViewer(new TextEncoder().encode(fractional));
    view.resize(150, 200);
    view.scrollBy(0, 100);
    view.render();
    view.scrollBy(0, 20);
    const reused = view.render();
    view.open(new TextEncoder().encode(fractional));
    view.scrollBy(0, 120);
    const cold = view.render();
    check(cold.every((v, i) => reused[i] === v), "fractional margin on next page");
    view.free();
  }, [pdf(), pdf("100.5 300"), [...readFileSync(join(import.meta.dirname, "../tests/locked.pdf"))], linked()]);
  assert.deepEqual(errors, []);
  console.log("CPU, WebGPU canvas and OffscreenCanvas passed");
} finally {
  await browser.close();
}
