import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import * as bindings from "./pkg/zpdf_wasm.js";
import {
  DEFAULT_TITLE,
  createFileOpener,
  exportPageSvg,
  extractPageText,
  renderPageView,
  resetView,
  showDocument,
} from "./demo-view.mjs";

await bindings.default({
  module_or_path: readFileSync(new URL("./pkg/zpdf_wasm_bg.wasm", import.meta.url)),
});

const CONTROLS = ["prev", "next", "zoom-in", "zoom-out", "btn-text", "btn-svg"];

class FakeImageData {
  constructor(data, width, height) {
    this.data = data;
    this.width = width;
    this.height = height;
  }
}

function pdfBytes(objects, extraTrailer = "") {
  let out = "%PDF-1.7\n";
  const offsets = [];
  for (const [i, body] of objects.entries()) {
    offsets.push(Buffer.byteLength(out));
    out += `${i + 1} 0 obj\n${body}\nendobj\n`;
  }
  const xref = Buffer.byteLength(out);
  out += `xref\n0 ${objects.length + 1}\n0000000000 65535 f \n`;
  for (const offset of offsets) out += `${String(offset).padStart(10, "0")} 00000 n \n`;
  out += `trailer\n<< /Size ${objects.length + 1} /Root 1 0 R${extraTrailer} >>\nstartxref\n${xref}\n%%EOF\n`;
  return Buffer.from(out);
}

function titledPdf(title, text = "GOOD", width = 120, height = 120) {
  const content = `0 0 1 rg 10 10 40 40 re f BT /F1 12 Tf 10 90 Td (${text}) Tj ET`;
  return pdfBytes(
    [
      "<< /Type /Catalog /Pages 2 0 R >>",
      "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
      `<< /Type /Page /Parent 2 0 R /MediaBox [0 0 ${width} ${height}] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>`,
      `<< /Length ${content.length} >>\nstream\n${content}\nendstream`,
      "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
      `<< /Title (${title}) >>`,
    ],
    " /Info 6 0 R",
  );
}

function toArrayBuffer(buf) {
  return buf.buffer.slice(buf.byteOffset, buf.byteOffset + buf.byteLength);
}

function deferred() {
  let resolve, reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function validPdf() {
  const content = "0 0 1 rg 10 10 40 40 re f BT /F1 12 Tf 10 90 Td (GOOD) Tj ET";
  return pdfBytes([
    "<< /Type /Catalog /Pages 2 0 R >>",
    "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 120 120] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>",
    `<< /Length ${content.length} >>\nstream\n${content}\nendstream`,
    "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
  ]);
}

function missingXObjectPdf() {
  const content = "/Missing Do";
  return pdfBytes([
    "<< /Type /Catalog /Pages 2 0 R >>",
    "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 120 120] /Contents 4 0 R >>",
    `<< /Length ${content.length} >>\nstream\n${content}\nendstream`,
  ]);
}

function twoPageSecondBrokenPdf() {
  const goodContent = "0 0 1 rg 10 10 40 40 re f BT /F1 12 Tf 10 90 Td (PAGE1) Tj ET";
  const badContent = "/Missing Do";
  return pdfBytes([
    "<< /Type /Catalog /Pages 2 0 R >>",
    "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>",
    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 120 120] /Contents 5 0 R /Resources << /Font << /F1 7 0 R >> >> >>",
    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 120 120] /Contents 6 0 R >>",
    `<< /Length ${goodContent.length} >>\nstream\n${goodContent}\nendstream`,
    `<< /Length ${badContent.length} >>\nstream\n${badContent}\nendstream`,
    "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
  ]);
}

function createDom() {
  const sidebarClasses = new Set();
  let lastImageData = null;
  const elements = {
    "drop-hint": { hidden: false },
    "page-canvas": {
      width: 0,
      height: 0,
      hidden: true,
      style: { width: "", height: "" },
      getContext(kind) {
        assert.equal(kind, "2d");
        return {
          putImageData(image) {
            lastImageData = image;
          },
        };
      },
    },
    "page-label": { textContent: "–" },
    "zoom-label": { textContent: "100%" },
    "text-out": { textContent: "" },
    status: { textContent: "" },
    sidebar: {
      classList: {
        add(name) { sidebarClasses.add(name); },
        remove(name) { sidebarClasses.delete(name); },
        contains(name) { return sidebarClasses.has(name); },
      },
    },
  };
  for (const id of CONTROLS) elements[id] = { disabled: true };
  return {
    get: (id) => elements[id],
    getLastImageData: () => lastImageData,
  };
}

test("high-density zoom keeps enlarging the page after the raster reaches its cap", () => {
  const pdf = bindings.Pdf.open(titledPdf("Zoom", "GOOD", 200, 120));
  const dom = createDom();
  const canvas = dom.get("page-canvas");
  try {
    for (const [dpr, zoom] of [[2, 4], [2, 5], [2, 6], [3, 6], [1, 6], [2, 1]]) {
      const env = { devicePixelRatio: dpr, ImageData: FakeImageData };
      assert.equal(renderPageView(pdf, 0, zoom, dom.get, env), true);
      const scale = Math.min(8, zoom * dpr);
      assert.deepEqual([canvas.width, canvas.height], [200 * scale, 120 * scale]);
      assert.equal(dom.getLastImageData().data.length, canvas.width * canvas.height * 4);
      assert.equal(canvas.style.width, `${200 * zoom}px`);
      assert.equal(canvas.style.height, `${120 * zoom}px`);
      assert.equal(dom.get("zoom-label").textContent, `${100 * zoom}%`);
    }
  } finally { pdf.free(); }
});

test("high-density zoom uses the rotated crop box independently of rounded pixels", () => {
  const pdf = bindings.Pdf.open(pdfBytes([
    "<< /Type /Catalog /Pages 2 0 R >>",
    "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 150 90] /CropBox [5 10 106 71] /Rotate 90 >>",
  ]));
  const dom = createDom();
  try {
    const env = { devicePixelRatio: 1.5, ImageData: FakeImageData };
    assert.equal(renderPageView(pdf, 0, 1.25, dom.get, env), true);
    const canvas = dom.get("page-canvas");
    assert.deepEqual([canvas.width, canvas.height], [115, 190]);
    assert.deepEqual(canvas.style, { width: "76.25px", height: "126.25px" });
  } finally { pdf.free(); }
});

test("switching from a valid rendered PDF to one whose render_page throws clears canvas, label, text, and reports status", () => {
  const dom = createDom();
  const good = bindings.Pdf.open(validPdf());
  const bad = bindings.Pdf.open(missingXObjectPdf());
  const env = { devicePixelRatio: 1, ImageData: FakeImageData, now: () => 0 };
  try {
    // Render a valid 120x120 document and open extracted text sidebar.
    assert.equal(
      showDocument(good.page_count, dom.get, () => renderPageView(good, 0, 1.0, dom.get, env)),
      true,
    );
    assert.equal(dom.get("page-canvas").width, 120);
    assert.equal(dom.get("page-canvas").height, 120);
    assert.equal(dom.get("page-canvas").hidden, false);
    assert.equal(dom.get("page-canvas").style.width, "120px");
    assert.equal(dom.get("page-canvas").style.height, "120px");
    assert.equal(dom.get("page-label").textContent, "1 / 1");
    assert.match(dom.get("status").textContent, /^rendered 120×120px/);
    assert.equal(extractPageText(good, 0, dom.get, () => 0), true);
    assert.equal(dom.get("sidebar").classList.contains("open"), true);
    assert.match(dom.get("text-out").textContent, /GOOD/);

    // Switch to a damaged PDF whose render_page throws incomplete output.
    assert.equal(
      showDocument(bad.page_count, dom.get, () => renderPageView(bad, 0, 1.0, dom.get, env)),
      false,
    );
    assert.equal(dom.get("page-canvas").width, 0);
    assert.equal(dom.get("page-canvas").height, 0);
    assert.equal(dom.get("page-canvas").hidden, true);
    assert.equal(dom.get("page-canvas").style.width, "");
    assert.equal(dom.get("page-canvas").style.height, "");
    assert.equal(dom.get("page-label").textContent, "–");
    assert.equal(dom.get("text-out").textContent, "");
    assert.equal(dom.get("sidebar").classList.contains("open"), false);
    assert.match(dom.get("status").textContent, /^render failed:.*incomplete output.*missing_resources=1/);
    for (const id of CONTROLS) assert.equal(dom.get(id).disabled, false);
  } finally {
    bad.free();
    good.free();
  }
});

test("showDocument catches a raw throwing renderPage callback and leaves view cleared", () => {
  const dom = createDom();
  dom.get("page-canvas").width = 120;
  dom.get("page-canvas").height = 120;
  dom.get("page-canvas").hidden = false;
  dom.get("page-label").textContent = "2 / 5";
  dom.get("status").textContent = "rendered 120×120px in 4 ms";
  dom.get("text-out").textContent = "stale text";
  dom.get("sidebar").classList.add("open");

  const ok = showDocument(1, dom.get, () => {
    throw new Error("incomplete output: missing_resources=1");
  });
  assert.equal(ok, false);
  assert.equal(dom.get("page-canvas").width, 0);
  assert.equal(dom.get("page-canvas").height, 0);
  assert.equal(dom.get("page-canvas").hidden, true);
  assert.equal(dom.get("page-label").textContent, "–");
  assert.equal(dom.get("text-out").textContent, "");
  assert.equal(dom.get("sidebar").classList.contains("open"), false);
  assert.equal(dom.get("status").textContent, "render failed: incomplete output: missing_resources=1");
});

test("navigating to a page that fails to render clears the previous page and reports status", () => {
  const dom = createDom();
  const doc = bindings.Pdf.open(twoPageSecondBrokenPdf());
  const env = { devicePixelRatio: 1, ImageData: FakeImageData, now: () => 0 };
  try {
    assert.equal(renderPageView(doc, 0, 1.0, dom.get, env), true);
    assert.equal(dom.get("page-canvas").width, 120);
    assert.equal(dom.get("page-canvas").hidden, false);
    assert.equal(dom.get("page-label").textContent, "1 / 2");

    assert.equal(renderPageView(doc, 1, 1.0, dom.get, env), false);
    assert.equal(dom.get("page-canvas").width, 0);
    assert.equal(dom.get("page-canvas").height, 0);
    assert.equal(dom.get("page-canvas").hidden, true);
    assert.equal(dom.get("page-label").textContent, "–");
    assert.match(dom.get("status").textContent, /^render failed:.*incomplete output.*missing_resources=1/);
  } finally {
    doc.free();
  }
});

test("extractPageText and exportPageSvg report errors via status without stale output or downloads", () => {
  const dom = createDom();
  const good = bindings.Pdf.open(validPdf());
  const bad = bindings.Pdf.open(missingXObjectPdf());
  try {
    // Seed sidebar with valid text first.
    assert.equal(extractPageText(good, 0, dom.get, () => 0), true);
    assert.equal(dom.get("sidebar").classList.contains("open"), true);
    assert.match(dom.get("text-out").textContent, /GOOD/);

    // page_text error clears stale text and sidebar, reporting through status.
    const failingTextPdf = {
      page_text() {
        throw new Error("incomplete output: decode_failures=1");
      },
    };
    assert.equal(extractPageText(failingTextPdf, 0, dom.get, () => 0), false);
    assert.equal(dom.get("text-out").textContent, "");
    assert.equal(dom.get("sidebar").classList.contains("open"), false);
    assert.equal(dom.get("status").textContent, "text extraction failed: incomplete output: decode_failures=1");

    // page_svg error skips download and reports through status.
    let downloaded = 0;
    assert.equal(
      exportPageSvg(bad, 0, dom.get, () => { downloaded++; }, () => 0),
      false,
    );
    assert.equal(downloaded, 0);
    assert.match(dom.get("status").textContent, /^SVG export failed:.*incomplete output.*missing_resources=1/);

    // Valid SVG export invokes download callback and reports status.
    let exportedName = "";
    let exportedSvg = "";
    assert.equal(
      exportPageSvg(good, 0, dom.get, (svg, name) => {
        downloaded++;
        exportedSvg = svg;
        exportedName = name;
      }, () => 0),
      true,
    );
    assert.equal(downloaded, 1);
    assert.equal(exportedName, "page-1.svg");
    assert.match(exportedSvg, /<svg/);
    assert.match(dom.get("status").textContent, /^exported SVG/);
  } finally {
    bad.free();
    good.free();
  }
});

test("resetView clears canvas, text, label, and disables controls on open failure", () => {
  const dom = createDom();
  dom.get("page-canvas").width = 120;
  dom.get("page-canvas").height = 120;
  dom.get("page-canvas").hidden = false;
  dom.get("page-label").textContent = "1 / 3";
  dom.get("text-out").textContent = "old text";
  dom.get("sidebar").classList.add("open");
  for (const id of CONTROLS) dom.get(id).disabled = false;

  resetView(dom.get, "open failed: invalid header");
  assert.equal(dom.get("page-canvas").width, 0);
  assert.equal(dom.get("page-canvas").height, 0);
  assert.equal(dom.get("page-canvas").hidden, true);
  assert.equal(dom.get("page-label").textContent, "–");
  assert.equal(dom.get("text-out").textContent, "");
  assert.equal(dom.get("sidebar").classList.contains("open"), false);
  assert.equal(dom.get("status").textContent, "open failed: invalid header");
  for (const id of CONTROLS) assert.equal(dom.get(id).disabled, true);
});

test("createFileOpener frees previous PDF and resets view and title when file.arrayBuffer() rejects", async () => {
  const dom = createDom();
  const env = { devicePixelRatio: 1, ImageData: FakeImageData, now: () => 0 };
  let pdf = null;
  let pageIndex = 0;
  let docTitle = DEFAULT_TITLE;
  const events = [];

  const openFile = createFileOpener({
    Pdf: bindings.Pdf,
    get: dom.get,
    getPdf: () => pdf,
    setPdf: (next) => {
      pdf = next;
      pageIndex = 0;
    },
    renderPage: () => renderPageView(pdf, pageIndex, 1.0, dom.get, env),
    setTitle: (title) => {
      docTitle = title;
      events.push(`title:${title}`);
    },
  });

  try {
    // Open a valid document and populate sidebar text.
    const ok = await openFile({
      arrayBuffer: () => Promise.resolve(toArrayBuffer(titledPdf("First Doc", "FIRST"))),
    });
    assert.equal(ok, true);
    assert.ok(pdf);
    assert.equal(docTitle, `First Doc — ${DEFAULT_TITLE}`);
    assert.equal(dom.get("page-canvas").width, 120);
    assert.equal(dom.get("page-canvas").hidden, false);
    assert.equal(dom.get("page-label").textContent, "1 / 1");
    assert.equal(extractPageText(pdf, 0, dom.get, () => 0), true);
    assert.equal(dom.get("sidebar").classList.contains("open"), true);
    assert.match(dom.get("text-out").textContent, /FIRST/);
    for (const id of CONTROLS) assert.equal(dom.get(id).disabled, false);

    // Spy on free() and observe title reset before status update.
    let freed = 0;
    const prev = pdf;
    const origFree = prev.free.bind(prev);
    prev.free = () => {
      freed++;
      events.push("free");
      origFree();
    };
    events.length = 0;
    pageIndex = 3;

    const failed = await openFile({
      arrayBuffer: () => Promise.reject(new Error("permission denied")),
    });
    assert.equal(failed, false);
    assert.equal(freed, 1);
    assert.equal(pdf, null);
    assert.equal(pageIndex, 0);
    assert.equal(docTitle, DEFAULT_TITLE);
    assert.deepEqual(events, ["free", `title:${DEFAULT_TITLE}`]);
    assert.equal(dom.get("page-canvas").width, 0);
    assert.equal(dom.get("page-canvas").height, 0);
    assert.equal(dom.get("page-canvas").hidden, true);
    assert.equal(dom.get("page-canvas").style.width, "");
    assert.equal(dom.get("page-canvas").style.height, "");
    assert.equal(dom.get("page-label").textContent, "–");
    assert.equal(dom.get("text-out").textContent, "");
    assert.equal(dom.get("sidebar").classList.contains("open"), false);
    assert.equal(dom.get("status").textContent, "open failed: permission denied");
    for (const id of CONTROLS) assert.equal(dom.get(id).disabled, true);
  } finally {
    if (pdf) pdf.free();
  }
});

test("createFileOpener ignores a slow earlier file resolving after a newer file opens", async () => {
  const dom = createDom();
  const env = { devicePixelRatio: 1, ImageData: FakeImageData, now: () => 0 };
  let pdf = null;
  let pageIndex = 0;
  let docTitle = DEFAULT_TITLE;
  let openCalls = 0;
  const SpyPdf = {
    open(bytes) {
      openCalls++;
      return bindings.Pdf.open(bytes);
    },
    open_with_password(bytes, pw) {
      return bindings.Pdf.open_with_password(bytes, pw);
    },
  };

  const openFile = createFileOpener({
    Pdf: SpyPdf,
    get: dom.get,
    getPdf: () => pdf,
    setPdf: (next) => {
      pdf = next;
      pageIndex = 0;
    },
    renderPage: () => renderPageView(pdf, pageIndex, 1.0, dom.get, env),
    setTitle: (title) => { docTitle = title; },
  });

  try {
    // Seed with an already-open document to ensure it is freed exactly once by File 2.
    assert.equal(
      await openFile({ arrayBuffer: () => Promise.resolve(toArrayBuffer(titledPdf("Initial", "INIT", 100, 100))) }),
      true,
    );
    let initialFreed = 0;
    const initial = pdf;
    const origInitialFree = initial.free.bind(initial);
    initial.free = () => { initialFreed++; origInitialFree(); };

    const slow1 = deferred();
    const fast2 = deferred();
    const p1 = openFile({ arrayBuffer: () => slow1.promise });
    const p2 = openFile({ arrayBuffer: () => fast2.promise });

    fast2.resolve(toArrayBuffer(titledPdf("Fast Two", "FAST2", 120, 120)));
    assert.equal(await p2, true);
    assert.equal(initialFreed, 1);
    assert.equal(openCalls, 2);

    const doc2 = pdf;
    let doc2Freed = 0;
    const origDoc2Free = doc2.free.bind(doc2);
    doc2.free = () => { doc2Freed++; origDoc2Free(); };
    const statusAfterDoc2 = dom.get("status").textContent;
    assert.equal(docTitle, `Fast Two — ${DEFAULT_TITLE}`);
    assert.equal(dom.get("page-canvas").width, 120);
    assert.match(statusAfterDoc2, /^rendered 120×120px/);

    // File 1 now resolves late: must be ignored completely.
    slow1.resolve(toArrayBuffer(titledPdf("Slow One", "SLOW1", 200, 150)));
    assert.equal(await p1, false);

    assert.equal(openCalls, 2, "stale file must not be parsed");
    assert.equal(doc2Freed, 0, "active newer document must not be freed");
    assert.equal(pdf, doc2);
    assert.match(pdf.page_text(0), /FAST2/);
    assert.equal(docTitle, `Fast Two — ${DEFAULT_TITLE}`);
    assert.equal(dom.get("page-canvas").width, 120);
    assert.equal(dom.get("page-canvas").hidden, false);
    assert.equal(dom.get("page-label").textContent, "1 / 1");
    assert.equal(dom.get("status").textContent, statusAfterDoc2);
    for (const id of CONTROLS) assert.equal(dom.get(id).disabled, false);
  } finally {
    if (pdf) pdf.free();
  }
});

test("createFileOpener ignores a slow earlier file rejecting after a newer file opens", async () => {
  const dom = createDom();
  const env = { devicePixelRatio: 1, ImageData: FakeImageData, now: () => 0 };
  let pdf = null;
  let pageIndex = 0;
  let docTitle = DEFAULT_TITLE;

  const openFile = createFileOpener({
    Pdf: bindings.Pdf,
    get: dom.get,
    getPdf: () => pdf,
    setPdf: (next) => {
      pdf = next;
      pageIndex = 0;
    },
    renderPage: () => renderPageView(pdf, pageIndex, 1.0, dom.get, env),
    setTitle: (title) => { docTitle = title; },
  });

  try {
    const slow1 = deferred();
    const fast2 = deferred();
    const p1 = openFile({ arrayBuffer: () => slow1.promise });
    const p2 = openFile({ arrayBuffer: () => fast2.promise });

    fast2.resolve(toArrayBuffer(titledPdf("Fast Two", "FAST2", 120, 120)));
    assert.equal(await p2, true);

    const doc2 = pdf;
    let doc2Freed = 0;
    const origDoc2Free = doc2.free.bind(doc2);
    doc2.free = () => { doc2Freed++; origDoc2Free(); };
    const statusAfterDoc2 = dom.get("status").textContent;

    // File 1 now rejects late: must NOT free File 2 or clobber its view/status/title.
    slow1.reject(new Error("stale read failure"));
    assert.equal(await p1, false);

    assert.equal(doc2Freed, 0);
    assert.equal(pdf, doc2);
    assert.match(pdf.page_text(0), /FAST2/);
    assert.equal(docTitle, `Fast Two — ${DEFAULT_TITLE}`);
    assert.equal(dom.get("page-canvas").width, 120);
    assert.equal(dom.get("page-canvas").hidden, false);
    assert.equal(dom.get("page-label").textContent, "1 / 1");
    assert.equal(dom.get("status").textContent, statusAfterDoc2);
    for (const id of CONTROLS) assert.equal(dom.get(id).disabled, false);
  } finally {
    if (pdf) pdf.free();
  }
});

test("createFileOpener ignores a slow earlier file resolving after a newer file fails", async () => {
  const dom = createDom();
  const env = { devicePixelRatio: 1, ImageData: FakeImageData, now: () => 0 };
  let pdf = null;
  let pageIndex = 0;
  let docTitle = DEFAULT_TITLE;

  const openFile = createFileOpener({
    Pdf: bindings.Pdf,
    get: dom.get,
    getPdf: () => pdf,
    setPdf: (next) => {
      pdf = next;
      pageIndex = 0;
    },
    renderPage: () => renderPageView(pdf, pageIndex, 1.0, dom.get, env),
    setTitle: (title) => { docTitle = title; },
  });

  try {
    assert.equal(
      await openFile({ arrayBuffer: () => Promise.resolve(toArrayBuffer(titledPdf("Initial", "INIT"))) }),
      true,
    );
    const slow1 = deferred();
    const fast2 = deferred();
    const p1 = openFile({ arrayBuffer: () => slow1.promise });
    const p2 = openFile({ arrayBuffer: () => fast2.promise });

    fast2.reject(new Error("disk read error"));
    assert.equal(await p2, false);
    assert.equal(pdf, null);
    assert.equal(docTitle, DEFAULT_TITLE);
    assert.equal(dom.get("status").textContent, "open failed: disk read error");
    for (const id of CONTROLS) assert.equal(dom.get(id).disabled, true);

    slow1.resolve(toArrayBuffer(titledPdf("Slow One", "SLOW1")));
    assert.equal(await p1, false);
    assert.equal(pdf, null);
    assert.equal(docTitle, DEFAULT_TITLE);
    assert.equal(dom.get("page-canvas").hidden, true);
    assert.equal(dom.get("status").textContent, "open failed: disk read error");
    for (const id of CONTROLS) assert.equal(dom.get(id).disabled, true);
  } finally {
    if (pdf) pdf.free();
  }
});
