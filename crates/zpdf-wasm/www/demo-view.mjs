// Switch documents before attempting to render the first page.
export function showDocument(pageCount, get, renderPage) {
  const empty = pageCount === 0;
  get("drop-hint").hidden = true;
  get("text-out").textContent = "";
  get("sidebar").classList.remove("open");
  for (const id of ["prev", "next", "zoom-in", "zoom-out", "btn-text", "btn-svg"]) {
    get(id).disabled = empty;
  }
  if (empty) {
    const canvas = get("page-canvas");
    canvas.hidden = true;
    canvas.width = canvas.height = 0;
    get("page-label").textContent = "0 / 0";
    get("status").textContent = "Empty document (0 pages)";
    return;
  }
  renderPage();
}
