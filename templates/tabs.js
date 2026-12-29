// The tabs of a session that followed several (a popup, a link opened in a
// new tab), in a report: only in a report of such a session, after the
// other scripts. It reads `#tabs-data` (src/report/view.rs): the tabs, as
// `{n, label}`, and which tab was in front from when, as `{at, tab}` in ms
// after the recording started (a switch step moves it).
//
// - A tab filter in the Steps, Console and Network panes, one choice for
//   all three, kept in the address (?tab=2) as the panes keep theirs. Steps
//   rows carry data-tab; the Console and Network panes filter their own
//   rows (templates/panels.js reads ?tab= and the `stepcast:tab` event).
// - The players show the tab in front at each moment: the replay plays that
//   tab's own replay (#replay-events-tab<N>, one rrweb replayer each, made
//   when first needed) over the first tab's, and says so when the tab has
//   none then; the video, which only ever films the first tab, says which
//   tab the moment is in; the screenshots show that tab's.
(() => {
  const source = document.getElementById('tabs-data');
  if (!source) {
    return;
  }
  const { tabs = [], spans = [], heading = [], given = false } = JSON.parse(source.textContent);
  if (tabs.length < 2) {
    return;
  }
  const FIRST = tabs[0].n;
  // Its styles, here so a report of one tab is as it was.
  const style = document.createElement('style');
  style.textContent = [
    '.tab-stage { position: absolute; inset: 0; z-index: 1; overflow: hidden; background: var(--color-surface-container-high); }',
    '.tab-stage[hidden], .tab-note[hidden] { display: none; }',
    '.tab-note { position: absolute; inset: auto 0 0; z-index: 2; margin: 0; padding: 6px 12px; font-size: 13px; color: var(--color-on-surface-variant); background: color-mix(in srgb, var(--color-surface-container-high) 94%, transparent); text-align: center; }',
    '.video-panel, .shots-stage { position: relative; }',
    // One line, cut short with an ellipsis: a tab's title can be long.
    '.tab-filter { margin: 0 0 0 auto; max-width: min(16em, 45%); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font: inherit; font-size: 13px; color: var(--color-on-surface); background: var(--color-surface-container-low); border: 1px solid var(--color-outline-variant); border-radius: var(--radius-sm, 4px); padding: 2px 6px; }',
    // A Steps row the filter hides: the timeline lays its rows out as a grid, which [hidden] alone does not undo.
    '.timeline li[hidden] { display: none; }',
  ].join('\n');
  document.head.append(style);

  const labelOf = (n) => tabs.find((tab) => tab.n === n)?.label ?? `Tab ${n}`;

  /** The tab in front at `at`: the last span that began at or before it. */
  const frontAt = (at) => {
    let tab = FIRST;
    for (const span of spans) {
      if (span.at > at + 0.5) {
        break;
      }
      tab = span.tab;
    }
    return tab;
  };

  // ── The filter ──

  /** The tab the address filters by, or null for every tab. */
  const chosen = () => {
    const n = Number(new URLSearchParams(location.search).get('tab'));
    return tabs.some((tab) => tab.n === n) ? n : null;
  };
  const selects = [];
  const filterSteps = (only) => {
    for (const row of document.querySelectorAll('#steps .timeline > li[data-tab]')) {
      row.hidden = only !== null && Number(row.dataset.tab) !== only;
    }
  };
  const choose = (only) => {
    const query = new URLSearchParams(location.search);
    if (only === null) query.delete('tab');
    else query.set('tab', String(only));
    const search = query.toString();
    try {
      history.replaceState(history.state, '', `${location.pathname}${search ? `?${search}` : ''}${location.hash}`);
    } catch {
      // A page that may not change its address: the choice lasts until it is closed.
    }
    for (const select of selects) select.value = only === null ? '' : String(only);
    filterSteps(only);
    document.dispatchEvent(new CustomEvent('stepcast:tab', { detail: { tab: only } }));
  };
  for (const id of ['steps', 'console', 'network']) {
    const header = document.querySelector(`#${id} > .panel-header`);
    if (!header) continue;
    const select = document.createElement('select');
    select.className = 'tab-filter';
    select.setAttribute('aria-label', 'Show the rows of');
    select.append(new Option('All tabs', ''));
    for (const tab of tabs) select.append(new Option(tab.label, String(tab.n)));
    select.addEventListener('change', () => choose(select.value === '' ? null : Number(select.value)));
    header.append(select);
    selects.push(select);
  }
  const initial = chosen();
  for (const select of selects) select.value = initial === null ? '' : String(initial);
  filterSteps(initial);
  window.addEventListener('popstate', () => choose(chosen()));

  // ── The players ──

  /** A line over `stage`, shown with `say(text)` and hidden with `say(null)`. */
  const banner = (stage) => {
    const line = document.createElement('p');
    line.className = 'tab-note meta';
    line.setAttribute('role', 'status');
    line.hidden = true;
    stage.append(line);
    return (text) => {
      line.hidden = text === null;
      if (text !== null && line.textContent !== text) line.textContent = text;
    };
  };

  const replayPanel = document.getElementById('replay');
  const replayStage = replayPanel?.querySelector('.replay-stage');
  const kit = window.stepcastReplayKit;
  const recordingStart = Number(replayPanel?.dataset.start) || 0;
  /** Each other tab's replay: its packed events until it is made, then its replayer. */
  const replays = new Map();
  for (const block of document.querySelectorAll('script[id^="replay-events-tab"][data-tab]')) {
    replays.set(Number(block.dataset.tab), { block, made: null, playing: false, paused: null, speed: 1 });
  }
  const replayNote = replayStage ? banner(replayStage) : () => {};

  /** Makes tab `n`'s replayer, in a layer over the first tab's. */
  const make = (entry) => {
    entry.made ??= (async () => {
      const events = kit.prepare(await kit.unpack(entry.block.textContent));
      entry.block.textContent = '';
      const layer = document.createElement('div');
      layer.className = 'tab-stage';
      layer.hidden = true;
      replayStage.append(layer);
      const replayer = new rrwebReplay.Replayer(events, {
        root: layer,
        showWarning: false,
        triggerFocus: false,
        pauseAnimation: true,
        mouseTail: false,
      });
      const fit = (size) => {
        if (!size?.width) return;
        const scale = Math.min(1, layer.clientWidth / size.width, layer.clientHeight / size.height);
        const x = Math.max(0, (layer.clientWidth - size.width * scale) / 2);
        const y = Math.max(0, (layer.clientHeight - size.height * scale) / 2);
        replayer.wrapper.style.transform = `translate(${Math.round(x)}px, ${Math.round(y)}px) scale(${scale})`;
      };
      let size = null;
      replayer.on('resize', (next) => {
        size = next;
        fit(size);
      });
      new ResizeObserver(() => fit(size)).observe(layer);
      const { startTime, totalTime } = replayer.getMetaData();
      return { layer, replayer, startTime, totalTime };
    })();
    return entry.made;
  };

  let front = FIRST;
  /** Shows tab `tab`'s replay at `at`, playing or not, and hides the others'. */
  const showReplay = async (tab, at, playing) => {
    for (const [n, entry] of replays) {
      if (n === tab || !entry.made) continue;
      const other = await entry.made;
      other.layer.hidden = true;
      if (entry.playing) other.replayer.pause();
      entry.playing = false;
    }
    if (tab === FIRST) {
      replayNote(null);
      return;
    }
    const entry = replays.get(tab);
    if (!entry || !kit || typeof rrwebReplay === 'undefined') {
      replayNote(`${labelOf(tab)} has no replay`);
      return;
    }
    let made;
    try {
      made = await make(entry);
    } catch {
      replayNote(`${labelOf(tab)}: its replay could not be played`);
      return;
    }
    // Another moment came meanwhile.
    if (front !== tab) return;
    const offset = at + recordingStart - made.startTime;
    if (offset < 0) {
      made.layer.hidden = true;
      replayNote(`${labelOf(tab)} has no replay at this moment`);
      return;
    }
    replayNote(null);
    made.layer.hidden = false;
    const clamped = Math.min(offset, made.totalTime);
    const speed = Number(replayPanel.querySelector('.replay-speed')?.value) || 1;
    if (speed !== entry.speed) {
      entry.speed = speed;
      made.replayer.setConfig({ speed });
    }
    if (playing && clamped < made.totalTime) {
      // Started once, then left to play; put back only when it drifts.
      if (!entry.playing || Math.abs(made.replayer.getCurrentTime() - clamped) > 1000) {
        made.replayer.play(clamped);
        entry.playing = true;
      }
    } else if (entry.playing || entry.paused === null || Math.abs(entry.paused - clamped) > 50) {
      made.replayer.pause(clamped);
      entry.playing = false;
      entry.paused = clamped;
    }
  };

  const videoPanel = document.getElementById('video');
  const videoNote = videoPanel ? banner(videoPanel) : () => {};

  const shotsStage = document.querySelector('#shots .shots-stage');
  const shots = shotsStage
    ? Array.from(shotsStage.querySelectorAll('img[data-times]'), (img) => ({
        img,
        tab: Number(img.dataset.tab) || FIRST,
        times: img.dataset.times.split(' ').map(Number).filter(Number.isFinite),
      }))
    : [];
  const shotsNote = shotsStage ? banner(shotsStage) : () => {};
  /** Shows the screenshot of tab `tab` for `at`: its first at or after it, else its last before it. */
  const showShot = (tab, at) => {
    const own = shots.filter((shot) => shot.tab === tab);
    if (own.length === 0) {
      shotsNote(`${labelOf(tab)} has no screenshot`);
      return;
    }
    shotsNote(null);
    let pick = null;
    let best = Infinity;
    let last = null;
    let latest = -Infinity;
    for (const shot of own) {
      for (const time of shot.times) {
        if (time >= at - 0.5 && time < best) {
          best = time;
          pick = shot;
        }
        if (time < at && time > latest) {
          latest = time;
          last = shot;
        }
      }
    }
    pick ??= last ?? own[own.length - 1];
    for (const shot of shots) shot.img.hidden = shot !== pick;
  };

  // The heading under the players names the tab in front: its title (unless
  // one given at the stop heads the report) and its address.
  const h1 = document.querySelector('.page-header h1');
  const address = document.querySelector('.page-header .page-url');
  const first = { title: h1?.textContent ?? '', url: address?.textContent ?? '', href: address?.getAttribute('href') ?? null };
  let headed = FIRST;
  const head = (tab) => {
    if (tab === headed) return;
    headed = tab;
    const own = tab === FIRST ? first : heading.find((each) => each.n === tab);
    if (!own) return;
    if (h1 && !given && tab !== FIRST) h1.textContent = own.title || own.url || labelOf(tab);
    else if (h1 && !given) h1.textContent = first.title;
    if (address) {
      address.textContent = own.url;
      // A tab with no address to open (about:blank, a data: page) leaves no stale link.
      if (address.tagName === 'A') {
        if (own.href) address.setAttribute('href', own.href);
        else address.removeAttribute('href');
      }
    }
  };

  const visible = (panel) => panel && !panel.hidden;
  const moved = (at, playing) => {
    if (!Number.isFinite(at)) return;
    front = frontAt(at);
    head(front);
    if (visible(replayPanel)) showReplay(front, at, playing);
    videoNote(visible(videoPanel) && front !== FIRST ? `Video shows ${labelOf(FIRST)} only; this moment is in ${labelOf(front)}` : null);
    if (visible(shotsStage?.closest('.panel'))) showShot(front, at);
  };
  const listen = () => window.stepcast.onTime(moved);
  if (window.stepcast) listen();
  else document.addEventListener('stepcast:ready', listen, { once: true });

  window.stepcastTabs = { frontAt, chosen };
})();
