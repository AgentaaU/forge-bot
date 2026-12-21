// Meta refresh reloads the document. The browser restores the viewport, but
// each horizontally scrollable table has a separate offset.
(() => {
  const tables = document.querySelectorAll('.table-scroll');
  const key = 'forge-bot:table-scroll:' + location.pathname;
  // Browsers classify same-URL meta refreshes differently. The pathname in
  // the storage key and the saved query identify the view to restore.
  try {
    const saved = JSON.parse(sessionStorage.getItem(key));
    if (saved?.search === location.search) {
      for (const table of tables) table.scrollLeft = saved.offsets[table.id] ?? 0;
    }
  } catch {
    // Storage may be unavailable in restricted browsing contexts.
  }

  // The table's own scrollbar would scroll away with the first row.
  const bar = document.getElementById('status-scrollbar');
  if (bar && 'ResizeObserver' in window) {
    const threads = document.getElementById('status-threads');
    let spacerWidth;
    const mirrored = new Map();
    function mirror(source, target) {
      if (target.scrollLeft === source.scrollLeft) return;
      target.scrollLeft = source.scrollLeft;
      mirrored.set(target, target.scrollLeft);
    }

    function onScroll({ target }) {
      // A mirrored event can arrive after the original animation has advanced.
      const expected = mirrored.get(target);
      mirrored.delete(target);
      if (target.scrollLeft === expected) return;

      // Resizing can clamp the bar against its old spacer before ResizeObserver runs.
      // Firefox can round the bar's scrollWidth differently from the assigned width.
      if (bar.hidden || spacerWidth !== threads.scrollWidth) return;
      mirror(target, target === bar ? threads : bar);
    }

    const resize = new ResizeObserver(() => {
      bar.hidden = threads.scrollWidth <= threads.clientWidth;
      // Showing the bar removes the fallback transforms and can change scrollWidth.
      spacerWidth = threads.scrollWidth;
      bar.firstElementChild.style.width = spacerWidth + 'px';
      mirror(threads, bar);
    });
    resize.observe(threads);
    resize.observe(threads.querySelector('table'));
    threads.addEventListener('scroll', onScroll);
    bar.addEventListener('scroll', onScroll);
  }

  window.addEventListener('pagehide', () => {
    const offsets = Object.fromEntries(Array.from(tables, table => [table.id, table.scrollLeft]));
    try {
      sessionStorage.setItem(key, JSON.stringify({ search: location.search, offsets }));
    } catch {
      // Automatic refresh still works without storage.
    }
  });
})();
