const CONTROLS = ["prev", "next", "zoom-in", "zoom-out", "btn-text", "btn-svg"];

export function errorMessage(error) {
  if (error instanceof Error && error.message) return error.message;
  return String(error);
}

export function clearCanvas(get) {
  const canvas = get("page-canvas");
  canvas.hidden = true;
  canvas.width = canvas.height = 0;
  if (canvas.style) {
    canvas.style.width = "";
    canvas.style.height = "";
  }
}

export function clearTextOutput(get) {
  get("text-out").textContent = "";
  get("sidebar").classList.remove("open");
}

export function resetView(get, statusMessage = "") {
  clearCanvas(get);
  clearTextOutput(get);
  get("page-label").textContent = "–";
  for (const id of CONTROLS) {
    get(id).disabled = true;
  }
  if (statusMessage !== null && statusMessage !== undefined) {
    get("status").textContent = statusMessage;
  }
}

export function runDemoAction(get, label, action) {
  try {
    return { ok: true, value: action() };
  } catch (error) {
    get("status").textContent = `${label}: ${errorMessage(error)}`;
    return { ok: false, error };
  }
}

// Switch documents before attempting to render the first page.
export function showDocument(pageCount, get, renderPage) {
  const empty = pageCount === 0;
  get("drop-hint").hidden = true;
  clearCanvas(get);
  clearTextOutput(get);
  for (const id of CONTROLS) {
    get(id).disabled = empty;
  }
  if (empty) {
    get("page-label").textContent = "0 / 0";
    get("status").textContent = "Empty document (0 pages)";
    return true;
  }
  get("page-label").textContent = "–";
  get("status").textContent = "";
  const result = runDemoAction(get, "render failed", renderPage);
  if (!result.ok) {
    clearCanvas(get);
    return false;
  }
  return result.value !== false;
}

export function renderPageView(pdf, pageIndex, zoom, get, env = {}) {
  if (!pdf) return false;
  const now = env.now ?? (() => performance.now());
  const dpr = env.devicePixelRatio ?? (globalThis.window?.devicePixelRatio || 1);
  const ImageDataCtor = env.ImageData ?? globalThis.ImageData;
  clearCanvas(get);
  get("page-label").textContent = "–";
  get("zoom-label").textContent = Math.round(zoom * 100) + "%";
  const result = runDemoAction(get, "render failed", () => {
    const t0 = now();
    // scale: CSS zoom × devicePixelRatio, relative to the PDF's 72 dpi space.
    let bitmap = pdf.render_page(pageIndex, zoom * dpr);
    let w, h, rgba;
    try {
      w = bitmap.width;
      h = bitmap.height;
      rgba = bitmap.into_rgba();
      bitmap = null;
    } finally {
      if (bitmap) bitmap.free();
    }
    const image = new ImageDataCtor(
      new Uint8ClampedArray(rgba.buffer, rgba.byteOffset, rgba.byteLength),
      w,
      h,
    );
    const canvas = get("page-canvas");
    canvas.width = w;
    canvas.height = h;
    if (canvas.style) {
      canvas.style.width = (w / dpr) + "px";
      canvas.style.height = (h / dpr) + "px";
    }
    canvas.getContext("2d").putImageData(image, 0, 0);
    canvas.hidden = false;
    const ms = (now() - t0).toFixed(0);
    get("page-label").textContent = `${pageIndex + 1} / ${pdf.page_count}`;
    get("status").textContent = `rendered ${w}×${h}px in ${ms} ms`;
  });
  if (!result.ok) {
    clearCanvas(get);
    return false;
  }
  return true;
}

export function extractPageText(pdf, pageIndex, get, now = () => performance.now()) {
  if (!pdf) return false;
  clearTextOutput(get);
  return runDemoAction(get, "text extraction failed", () => {
    const t0 = now();
    const text = pdf.page_text(pageIndex);
    get("sidebar").classList.add("open");
    get("text-out").textContent = text || "(no text on this page)";
    get("status").textContent = `extracted ${text.length} chars in ${(now() - t0).toFixed(0)} ms`;
  }).ok;
}

export function exportPageSvg(pdf, pageIndex, get, downloadSvg, now = () => performance.now()) {
  if (!pdf) return false;
  return runDemoAction(get, "SVG export failed", () => {
    const t0 = now();
    const svg = pdf.page_svg(pageIndex);
    downloadSvg(svg, `page-${pageIndex + 1}.svg`);
    get("status").textContent = `exported SVG (${(svg.length / 1024).toFixed(1)} KiB) in ${(now() - t0).toFixed(0)} ms`;
  }).ok;
}
