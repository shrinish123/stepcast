try {
  // The theme chosen in a report before; without one, the system's.
  const theme = localStorage.getItem('stepcast-theme');
  if (theme === 'light' || theme === 'dark') {
    document.documentElement.dataset.theme = theme;
  }
} catch {
  // No storage for this page: the system's theme.
}
