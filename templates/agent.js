// "Copy for agent" in a stepcast report's top bar: puts the session's brief
// on the clipboard, a short markdown summary for a coding agent (the page,
// the steps, the console errors, the failed requests, the notes, and how to
// read the rest with `stepcast mcp`). The report writes the brief itself
// (src/report/brief.rs) as a JSON string in #agent-brief, from the same
// redacted recording the report shows; this only copies it.
(() => {
  // <agent-copy>
  /**
   * Puts `text` on the clipboard: with the clipboard API, or where a file://
   * page does not have it, the old way through a selected textarea.
   * Resolves to whether it worked.
   */
  async function copyText(text, doc, nav) {
    try {
      await nav.clipboard.writeText(text);
      return true;
    } catch {
      const area = doc.createElement('textarea');
      area.className = 'visually-hidden';
      area.value = text;
      doc.body.append(area);
      area.select();
      let ok = false;
      try {
        ok = doc.execCommand('copy');
      } catch {
        ok = false;
      }
      area.remove();
      return ok;
    }
  }
  // </agent-copy>

  const button = document.querySelector('.agent-copy');
  const data = document.getElementById('agent-brief');
  if (!button || !data) return;
  let brief;
  try {
    brief = JSON.parse(data.textContent);
  } catch {
    return;
  }
  if (typeof brief !== 'string' || brief === '') return;

  // The panels' toast (templates/panels.css), so every copy in the report
  // says so the same way.
  const status = document.createElement('div');
  status.className = 'dt-toast';
  status.setAttribute('role', 'status');
  status.setAttribute('aria-live', 'polite');
  let timer = null;
  function say(text) {
    if (!status.isConnected) document.body.append(status);
    status.textContent = text;
    status.classList.add('shown');
    clearTimeout(timer);
    timer = setTimeout(() => status.classList.remove('shown'), 4000);
  }

  button.addEventListener('click', async () => {
    const ok = await copyText(brief, document, navigator);
    say(ok ? 'Copied a summary of this session for an agent.' : 'Could not copy: the browser refused.');
  });
  button.hidden = false;
})();
