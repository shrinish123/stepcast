(() => {
  const root = document.documentElement;
  try {
    // The theme chosen in a report before; without one, the system's.
    const theme = localStorage.getItem('stepcast-theme');
    if (theme === 'light' || theme === 'dark') {
      root.dataset.theme = theme;
    }
    // The panel's width beside the player, as the reader left it.
    const width = Number(localStorage.getItem('stepcast-devtools-width'));
    if (width >= 400) {
      root.style.setProperty('--devtools-w', `${width}px`);
    }
  } catch {
    // No storage for this page: the system's theme, and the panel at half.
  }
  // Scripts run: the page is drawn as report.js will leave it from the first
  // paint (the tabs, the theme switch, one pane and one player), so nothing
  // moves when it takes over. The pane and the player in sight come from
  // the address as report.js reads them; it takes these attributes away
  // once it has shown them itself.
  root.classList.add('scripted');
  const query = new URLSearchParams(location.search);
  const panes = { request: 'network', console: 'console', info: 'info' };
  const linked = /^#(request|console|info)-/.exec(location.hash);
  root.dataset.pane = linked ? panes[linked[1]] : query.get('pane') || 'steps';
  // Only a player the page can have; without one, the first (the video
  // when there is one, report.css), as report.js falls back to.
  const media = location.hash === '#video' ? 'video' : query.get('media');
  root.dataset.media = ['replay', 'video', 'shots'].includes(media) ? media : 'first';
})();
