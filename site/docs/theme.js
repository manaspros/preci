// Runs before the first paint, so a chosen theme never flashes.
(() => {
  let theme;
  try { theme = localStorage.getItem('theme'); } catch { /* storage is off */ }
  if (theme === 'light' || theme === 'dark') document.documentElement.dataset.theme = theme;
})();
