(() => {
  // System, light or dark, as the reader picks; the choice is kept for the
  // next report (templates/theme.js puts it back before the page is drawn).
  const themeSwitch = document.querySelector('.theme-switch');
  if (themeSwitch) {
    const root = document.documentElement;
    const showTheme = () => {
      const theme = root.dataset.theme ?? 'system';
      for (const button of themeSwitch.querySelectorAll('button[value]')) {
        button.setAttribute('aria-pressed', String(button.value === theme));
      }
    };
    themeSwitch.addEventListener('click', (event) => {
      const button = event.target.closest('button[value]');
      if (!button) {
        return;
      }
      const theme = button.value;
      if (theme === 'system') {
        delete root.dataset.theme;
      } else {
        root.dataset.theme = theme;
      }
      try {
        if (theme === 'system') {
          localStorage.removeItem('stepcast-theme');
        } else {
          localStorage.setItem('stepcast-theme', theme);
        }
      } catch {
        // No storage for this page: the choice lasts until it is closed.
      }
      showTheme();
    });
    showTheme();
    themeSwitch.hidden = false;
  }

  // Click a screenshot to see it at full width; click again to shrink it.
  document.addEventListener('click', (event) => {
    const button = event.target.closest('.shot-button');
    if (button) {
      button.setAttribute('aria-pressed', String(button.getAttribute('aria-pressed') !== 'true'));
    }
  });

  // Show the recording time in the reader's own time zone; UTC stays in the tooltip.
  for (const time of document.querySelectorAll('time[datetime]')) {
    const local = new Date(time.dateTime);
    if (!Number.isNaN(local.getTime())) {
      time.textContent = local.toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' });
    }
  }

  // Filters above the network and console tables. Without scripts they stay hidden
  // and every row shows.
  const filters = [];
  for (const box of document.querySelectorAll('.filters')) {
    const rows = Array.from(document.getElementById(box.dataset.rows).rows);
    const text = box.querySelector('.filter-text');
    const problems = box.querySelector('.filter-problems');
    const count = box.querySelector('.filter-count');
    const searchable = new Map();
    const textOf = (row) => {
      if (!searchable.has(row)) {
        const cells = Array.from(row.querySelectorAll('.s'), (cell) => cell.textContent);
        // A long URL is shortened on screen; search all of it.
        if (row.dataset.url) {
          cells.push(row.dataset.url);
        }
        searchable.set(row, cells.join(' ').toLowerCase());
      }
      return searchable.get(row);
    };
    const apply = () => {
      const query = text.value.trim().toLowerCase();
      let shown = 0;
      for (const row of rows) {
        const show = (!problems.checked || row.classList.contains('bad'))
          && (query === '' || textOf(row).includes(query));
        row.hidden = !show;
        shown += show ? 1 : 0;
      }
      count.textContent = shown === rows.length ? '' : `Showing ${shown} of ${rows.length}`;
    };
    const set = (onlyProblems) => {
      text.value = '';
      problems.checked = onlyProblems;
      apply();
    };
    text.addEventListener('input', apply);
    problems.addEventListener('change', apply);
    box.hidden = false;
    filters.push({ section: box.closest('section'), set });
  }
  const filterOf = (element) => filters.find(({ section }) => section.contains(element));


  // The devtools panel beside the player: Steps, Console, Network and Info,
  // one pane at a time under tabs. Without scripts every pane shows, one
  // below the other. Each pane is a section the tabs control by its id.
  const devtools = document.getElementById('devtools');
  const devtoolsTabs = Array.from(document.querySelectorAll('.devtools-tabs > [role="tab"]'));
  const panes = new Map();
  let shownPane = null;

  /** Shows the pane `name` (a pane's id) under its tab. */
  const selectPane = (name) => {
    if (!panes.has(name) || name === shownPane) {
      return;
    }
    shownPane = name;
    for (const tab of devtoolsTabs) {
      const selected = tab.getAttribute('aria-controls') === name;
      tab.setAttribute('aria-selected', String(selected));
      tab.tabIndex = selected ? 0 : -1;
    }
    for (const [id, pane] of panes) {
      pane.element.hidden = id !== name;
    }
    // The row the playhead is at, in sight in the pane just shown.
    place(panes.get(name));
    follow(panes.get(name), true);
  };

  /** The pane holding `element`, if any. */
  const paneOf = (element) => {
    for (const pane of panes.values()) {
      if (pane.element.contains(element)) {
        return pane;
      }
    }
    return null;
  };

  /** Keyboard for a row of tabs: arrows, Home and End. */
  const tabKeys = (list, tabs, current, choose) => {
    list.addEventListener('keydown', (event) => {
      const at = tabs.findIndex((tab) => tab.getAttribute('aria-controls') === current());
      const step = { ArrowLeft: tabs.length - 1, ArrowRight: 1 }[event.key];
      let next;
      if (step !== undefined) {
        next = tabs[(at + step) % tabs.length];
      } else if (event.key === 'Home' || event.key === 'End') {
        next = event.key === 'Home' ? tabs[0] : tabs[tabs.length - 1];
      } else {
        return;
      }
      choose(next.getAttribute('aria-controls'));
      next.focus();
      event.preventDefault();
    });
  };

  // ── Playback sync. Every pane's rows with data-at (ms after the recording
  // started, in time order in the page) follow the playhead: .past for rows
  // at or before it, .current (and aria-current) for the last of those. What
  // the reader sees is drawn by two elements per list, moved rather than
  // restyling rows, so a long table costs nothing per frame: a highlight on
  // the current row, and once playback has started, a veil that dims the
  // rows still to come. The list in sight follows playback, unless the
  // reader scrolled it in the last few seconds. A .seek button in a row
  // shows that moment in the player; a click anywhere on a step's row does
  // too.
  const FOLLOW_PAUSE_MS = 4000;
  // How often a playing list checks that its current row is still in sight.
  const FOLLOW_CHECK_MS = 250;
  // While playing, the highlight and the veil move at most this often: rows
  // can pass faster than frames, and each move repaints a little.
  const PLACE_MS = 50;
  const reducedMotion = window.matchMedia('(prefers-reduced-motion: reduce)');
  // Set once the reader plays or seeks: from then on rows to come are dimmed.
  let engaged = false;

  /** The list the rows are in: their table, ol or ul, or their parent. */
  const listOf = (rows) => rows[0]?.closest('table, ol, ul') ?? rows[0]?.parentElement ?? null;

  /**
   * The element the overlays go in: the element around the list. A list
   * straight inside its pane (the box that scrolls) gets a wrapper, so the
   * overlays are never inside the list itself and scroll with it.
   */
  const hostOf = (pane, list) => {
    if (!list) {
      return null;
    }
    if (list.parentElement !== pane.element) {
      return list.parentElement;
    }
    const wrapper = document.createElement('div');
    list.before(wrapper);
    wrapper.append(list);
    return wrapper;
  };

  /** Whether `row` takes up room on the page (a filter may hide it). */
  const onPage = (row) => row.isConnected && row.getClientRects().length > 0;

  /**
   * Moves the pane's highlight to its current row, and its veil from below
   * the last row shown at or before the playhead to the end of the list.
   * Sizes come from the list's own box, never from the host's scroll size,
   * which would count the overlays themselves.
   */
  const place = (pane) => {
    if (!pane.host || pane.element.hidden) {
      return;
    }
    // Rows taken off the page wait for registerPanel to read the new ones;
    // overlays taken off with the host's contents are put back.
    if (!pane.list?.isConnected) {
      return;
    }
    if (pane.highlight?.parentNode !== pane.host) {
      overlay(pane);
    }
    const { host, highlight, veil, current, list } = pane;
    const origin = host.getBoundingClientRect().top;
    const listBox = list.getBoundingClientRect();
    const width = `${listBox.width}px`;
    const box = current && onPage(current) ? current.getBoundingClientRect() : null;
    highlight.hidden = !box;
    if (box) {
      highlight.style.width = width;
      highlight.style.height = `${box.height}px`;
      highlight.style.transform = `translateY(${box.top - origin}px)`;
    }
    veil.hidden = !engaged;
    if (engaged) {
      let last = null;
      for (let i = pane.index; i >= 0 && !last; i -= 1) {
        last = onPage(pane.rows[i]) ? pane.rows[i] : null;
      }
      const top = (last ? last.getBoundingClientRect().bottom : listBox.top) - origin;
      veil.style.width = width;
      veil.style.height = `${Math.max(0, listBox.bottom - origin - top)}px`;
      veil.style.transform = `translateY(${top}px)`;
    }
  };

  /** Puts the highlight and the veil beside the list the pane's rows are in. */
  function overlay(pane) {
    const list = listOf(pane.rows);
    if (list && list === pane.list && pane.highlight?.parentNode === pane.host) {
      return;
    }
    pane.highlight?.remove();
    pane.veil?.remove();
    pane.resized?.disconnect();
    pane.list = list;
    pane.host = hostOf(pane, list);
    if (!pane.host) {
      return;
    }
    pane.host.classList.add('sync-host');
    const make = (className) => {
      const element = document.createElement('div');
      element.className = className;
      element.setAttribute('aria-hidden', 'true');
      element.hidden = true;
      return element;
    };
    pane.veil = make('sync-veil');
    pane.highlight = make('sync-current');
    pane.host.append(pane.veil, pane.highlight);
    // Rows that grow or hide (details opened, a filter, a picture loaded)
    // move the rows below them. The list, not the host: the overlays are
    // in the host, and moving them must not call this again.
    pane.resized = new ResizeObserver(() => place(pane));
    pane.resized.observe(list);
  }

  /** Reads a pane's rows: elements with data-at, in time order. */
  const readRows = (pane, rows) => {
    for (const row of pane.rows) {
      row.classList.remove('past', 'current');
      row.removeAttribute('aria-current');
    }
    const list = Array.from(rows ?? pane.element.querySelectorAll('[data-at]'))
      .filter((row) => Number.isFinite(Number(row.dataset.at)));
    // Stable: rows at one moment keep their order.
    list.sort((a, b) => Number(a.dataset.at) - Number(b.dataset.at));
    pane.rows = list;
    pane.times = list.map((row) => Number(row.dataset.at));
    pane.index = -1;
    pane.current = null;
    overlay(pane);
    place(pane);
  };

  /** The index of the last of `times` at or before `at`; -1 for none. */
  const lastAtOrBefore = (times, at) => {
    let low = 0;
    let high = times.length;
    while (low < high) {
      const middle = (low + high) >> 1;
      // Half a millisecond of slack for a time read back from the player.
      if (times[middle] <= at + 0.5) {
        low = middle + 1;
      } else {
        high = middle;
      }
    }
    return low - 1;
  };

  /**
   * Brings the pane's current row into sight, if the pane scrolls and is
   * shown, and the reader has not just scrolled it. A scroll this started
   * and still running is left to finish, unless `force`. Smooth only for a
   * short way, at most every FOLLOW_CHECK_MS, and not when the reader asks
   * for less motion.
   */
  function follow(pane, force) {
    const row = pane?.current;
    const box = pane?.element;
    if (!row || box.hidden || !onPage(row)) {
      return;
    }
    const now = performance.now();
    if (now - pane.scrolledAt < FOLLOW_PAUSE_MS || (!force && now < pane.smoothUntil)) {
      return;
    }
    if (box.scrollHeight <= box.clientHeight) {
      return;
    }
    const header = box.querySelector(':scope > .panel-header');
    const covered = header && getComputedStyle(header).position === 'sticky' ? header.offsetHeight : 0;
    const rowBox = row.getBoundingClientRect();
    const top = rowBox.top - box.getBoundingClientRect().top + box.scrollTop;
    if (top >= box.scrollTop + covered && top + rowBox.height <= box.scrollTop + box.clientHeight) {
      return;
    }
    const target = Math.min(box.scrollHeight - box.clientHeight, Math.max(0, top - covered - (box.clientHeight - covered) / 3));
    const smooth = !reducedMotion.matches
      && Math.abs(target - box.scrollTop) <= box.clientHeight
      && now - pane.followedAt > FOLLOW_CHECK_MS;
    pane.followedAt = now;
    if (Math.abs(target - box.scrollTop) < 1) {
      return;
    }
    // Its scroll events, between where it starts and where it goes, are not
    // the reader's until `scrollend`, however late a busy page delivers
    // them; the time is only a backstop. A smooth scroll is left to finish.
    pane.ownScrolling = true;
    pane.ownScrollUntil = now + 3000;
    pane.ownScrollTarget = target;
    pane.ownScrollRange = [Math.min(box.scrollTop, target) - 2, Math.max(box.scrollTop, target) + 2];
    pane.smoothUntil = smooth ? now + 1000 : 0;
    box.scrollTo({ top: target, behavior: smooth ? 'smooth' : 'auto' });
  }

  /** place(), at most every PLACE_MS: now, or once when that time is up. */
  const placeSoon = (pane) => {
    if (pane.placeTimer) {
      return;
    }
    const wait = pane.placedAt + PLACE_MS - performance.now();
    if (wait <= 0) {
      pane.placedAt = performance.now();
      place(pane);
      return;
    }
    pane.placeTimer = setTimeout(() => {
      pane.placeTimer = 0;
      pane.placedAt = performance.now();
      place(pane);
    }, wait);
  };

  /** Marks `row` as the pane's current one; `soon` moves the highlight with placeSoon(). */
  const setCurrent = (pane, row, soon = false) => {
    if (row === pane.current) {
      return false;
    }
    pane.current?.classList.remove('current');
    pane.current?.removeAttribute('aria-current');
    pane.current = row;
    if (row) {
      row.classList.add('current');
      row.setAttribute('aria-current', pane.element.id === 'steps' ? 'step' : 'true');
    }
    if (soon) {
      placeSoon(pane);
    } else {
      place(pane);
    }
    return true;
  };

  /**
   * Marks the rows of `pane` at `at`. `how` says whether the list follows:
   * 'play' (it is playing: when the current row changes, and every
   * FOLLOW_CHECK_MS in case it went out of sight), 'jump' (when the current
   * row changes), or null (it does not).
   */
  const markPane = (pane, at, how) => {
    const index = lastAtOrBefore(pane.times, at);
    if (index !== pane.index) {
      const [from, to] = index > pane.index ? [pane.index + 1, index] : [index + 1, pane.index];
      for (let i = Math.max(from, 0); i <= to; i += 1) {
        pane.rows[i].classList.toggle('past', i <= index);
      }
      pane.index = index;
    }
    const playing = how === 'play';
    const changed = setCurrent(pane, pane.rows[index] ?? null, playing);
    if (how === null) {
      return;
    }
    // When the current row changes, and while playing every
    // FOLLOW_CHECK_MS too, which brings back a row that went out of sight.
    // follow() scrolls only when the row is out of sight.
    if (changed || (playing && performance.now() - pane.followedAt > FOLLOW_CHECK_MS)) {
      follow(pane, false);
    }
  };

  const markAll = (at, how) => {
    for (const pane of panes.values()) {
      markPane(pane, at, how);
    }
  };

  /** From the first play or seek on, rows to come are dimmed. */
  const engage = () => {
    if (!engaged) {
      engaged = true;
      for (const pane of panes.values()) {
        place(pane);
      }
    }
  };

  /** Listens for the reader scrolling `element`, which pauses following. */
  const watchScrolling = (pane, element) => {
    if (pane.watched.has(element)) {
      return;
    }
    pane.watched.add(element);
    const byReader = () => {
      pane.scrolledAt = performance.now();
      pane.ownScrolling = false;
      pane.smoothUntil = 0;
    };
    // A scroll this did not start: a scrollbar dragged, find in page,
    // autoscroll, a script. Also one during its own scroll that lands
    // outside the way that scroll goes.
    element.addEventListener('scroll', () => {
      if (pane.element !== element) {
        return;
      }
      const [from, to] = pane.ownScrollRange;
      const top = element.scrollTop;
      // Its own: inside the way its scroll goes while that runs, or at the
      // place it went (a smooth scroll can report its last spot twice).
      const atTarget = Math.abs(top - pane.ownScrollTarget) < 2;
      const own = performance.now() <= pane.ownScrollUntil && top >= from && top <= to && (pane.ownScrolling || atTarget);
      if (!own) {
        byReader();
      }
    }, { passive: true });
    element.addEventListener('scrollend', () => {
      pane.ownScrolling = false;
      pane.smoothUntil = 0;
    });
    for (const type of ['wheel', 'touchmove', 'pointerdown']) {
      element.addEventListener(type, (event) => {
        // A press on a control (a row's time, a filter) is not scrolling.
        if (pane.element === element && !(type === 'pointerdown' && event.target.closest('button, input, select, label, a, summary'))) {
          byReader();
        }
      }, { passive: true });
    }
    element.addEventListener('keydown', (event) => {
      if (pane.element === element && ['ArrowUp', 'ArrowDown', 'PageUp', 'PageDown', 'Home', 'End', ' '].includes(event.key)) {
        byReader();
      }
    });
  };

  /**
   * Adds a pane to the panel, or reads its rows again after they changed.
   * `name` is the id of its tab's aria-controls; `rows` defaults to the
   * elements with data-at inside it.
   */
  const registerPanel = (name, element, rows) => {
    let pane = panes.get(name);
    if (!pane) {
      pane = {
        element,
        rows: [],
        times: [],
        index: -1,
        current: null,
        host: null,
        scrolledAt: -Infinity,
        followedAt: -Infinity,
        placedAt: -Infinity,
        placeTimer: 0,
        ownScrollUntil: 0,
        ownScrollRange: [0, 0],
        ownScrollTarget: 0,
        ownScrolling: false,
        smoothUntil: 0,
        watched: new WeakSet(),
      };
      panes.set(name, pane);
    }
    pane.element = element;
    watchScrolling(pane, element);
    readRows(pane, rows);
    if (lastAt !== null) {
      markPane(pane, lastAt, null);
    }
  };

  // The players: the replay and the video. Each is an object the media
  // panel holds: show(at, inSight), now() and pause(), with `at` in ms after
  // the recording started; it tells where it is with moved(at, playing).
  // The video's player is below; the replay's comes from replay.js, with a
  // `stepcast:player` event, once its events are unpacked. With both, a
  // switch above them shows one at a time, at the moment the other was at.
  const media = document.getElementById('media');
  const mediaPanels = media ? Array.from(media.querySelectorAll(':scope > .panel')) : [];
  const mediaTabs = media ? Array.from(media.querySelectorAll('.media-tab')) : [];
  const players = new Map();
  // The media panel in sight; without the switch, every panel is.
  let shown = mediaPanels[0]?.id ?? null;
  // The moment a row asked for, for a player that comes later.
  let wanted = null;
  // Where the player in sight is, once it has said.
  let lastAt = null;
  // A row chosen from a list stays marked until the player gets to it, as
  // the replay plays from a moment before it.
  let pinnedUntil = null;
  // Where the players open, in ms after the recording started: the first
  // moment the page had settled (opening_moment in src/report/view.rs), not
  // its first frame, which shows what was on screen as recording began, often
  // a page still loading. Without it they open at 0. The position bar still
  // goes back to 0.
  const openAt = Number.parseFloat(media?.dataset.openAt ?? '');
  // Players shown the opening moment that have not said so yet: that says
  // where they are, and moves no list.
  const opening = new Set();
  const listeners = new Set();

  /**
   * A player is at `at`, `playing` or not (it was moved, or paused). Only
   * the one in sight moves the marks, and it keeps the current row in sight
   * as it plays. A pinned row stays marked while the player plays up to it,
   * or stands at its moment (another row may share it).
   */
  const moved = (id, at, playing, first = false) => {
    if (opening.delete(id) && !playing) {
      first = true;
    }
    if (id !== shown || !Number.isFinite(at)) {
      return;
    }
    lastAt = at;
    if (playing) {
      engage();
    }
    for (const listener of listeners) {
      try {
        listener(at, playing);
      } catch (error) {
        console.error(error);
      }
    }
    if (pinnedUntil !== null) {
      const before = playing ? at < pinnedUntil : Math.abs(at - pinnedUntil) <= 0.5;
      if (before) {
        return;
      }
      pinnedUntil = null;
    }
    // Moved while paused (the position bar, the other player) is a jump;
    // a player saying where it is as it arrives moves no list.
    markAll(at, playing ? 'play' : first ? null : 'jump');
  };

  const register = (id, player) => {
    if (!id || players.has(id)) {
      return;
    }
    players.set(id, player);
    player.moved = (at, playing) => moved(id, at, playing);
    // A row chosen before this player came is shown, paused; else the opening moment.
    if (wanted !== null) {
      player.show(wanted, false);
    } else if (Number.isFinite(openAt)) {
      opening.add(id);
      player.show(openAt, false);
    } else {
      moved(id, player.now() ?? NaN, false, true);
    }
  };

  /**
   * Shows the moment `at` in every player, playing the one in sight (from
   * just before, for the replay) unless `play` is false. `row`, when given,
   * is marked as the current one of its pane until the player gets there.
   */
  const seek = (at, { play = true, row = null } = {}) => {
    if (!Number.isFinite(at)) {
      return;
    }
    wanted = at;
    pinnedUntil = at;
    opening.clear();
    if (players.size > 0) {
      engage();
    }
    markAll(at, row ? null : 'jump');
    const pane = row ? paneOf(row) : null;
    if (pane) {
      setCurrent(pane, row);
    }
    for (const [id, player] of players) {
      player.show(at, play && id === shown);
    }
    // Stacked, the player is above the lists: bring it into sight.
    if (media) {
      const box = media.getBoundingClientRect();
      if (box.bottom < 0 || box.top > window.innerHeight) {
        media.scrollIntoView({ block: 'start', behavior: 'smooth' });
      }
    }
  };

  /** Shows the media panel `id`, at the moment the one in sight was at. */
  const selectMedia = (id) => {
    if (id === shown) {
      return;
    }
    const from = players.get(shown);
    const at = from?.now() ?? null;
    from?.pause();
    shown = id;
    opening.clear();
    for (const tab of mediaTabs) {
      const selected = tab.getAttribute('aria-controls') === id;
      tab.setAttribute('aria-selected', String(selected));
      tab.tabIndex = selected ? 0 : -1;
    }
    for (const panel of mediaPanels) {
      panel.hidden = panel.id !== id;
    }
    if (at !== null) {
      // Also for a player still on its way.
      wanted = at;
      pinnedUntil = null;
      players.get(id)?.show(at, false);
      lastAt = at;
      markAll(at, 'jump');
    }
  };

  if (mediaTabs.length > 1) {
    for (const panel of mediaPanels) {
      panel.setAttribute('role', 'tabpanel');
      const tab = mediaTabs.find((t) => t.getAttribute('aria-controls') === panel.id);
      if (tab) {
        panel.setAttribute('aria-labelledby', tab.id);
      }
      panel.hidden = panel.id !== shown;
    }
    const switcher = media.querySelector('.media-switch');
    switcher.hidden = false;
    switcher.addEventListener('click', (event) => {
      const tab = event.target.closest('.media-tab');
      if (tab) {
        selectMedia(tab.getAttribute('aria-controls'));
      }
    });
    tabKeys(switcher, mediaTabs, () => shown, selectMedia);
  }

  if (media) {
    media.addEventListener('stepcast:player', (event) => {
      register(event.target.closest('.panel')?.id, event.detail);
    });
  }

  /** A tab's name for screen readers: "Console, 5 messages, 2 errors". */
  const labelTab = (tab) => {
    const words = (text) => (text ?? '').split(' ');
    const said = (chip, [one, many]) => {
      const n = Number(chip.textContent.replace(/,/g, ''));
      return `${chip.textContent} ${n === 1 ? one : many}`;
    };
    const parts = [tab.dataset.label];
    const total = tab.querySelector('[data-count]');
    if (total && tab.dataset.nouns) {
      parts.push(said(total, words(tab.dataset.nouns)));
    }
    const bad = tab.querySelector('[data-problems]');
    if (bad && !bad.hidden && tab.dataset.problemNouns) {
      parts.push(said(bad, words(tab.dataset.problemNouns)));
    }
    tab.setAttribute('aria-label', parts.join(', '));
  };

  // The panes and their tabs.
  if (devtools) {
    for (const tab of devtoolsTabs) {
      const element = document.getElementById(tab.getAttribute('aria-controls'));
      if (element) {
        element.setAttribute('role', 'tabpanel');
        element.setAttribute('aria-labelledby', tab.id);
        element.tabIndex = -1;
        registerPanel(element.id, element);
      }
    }
    for (const tab of devtoolsTabs) {
      labelTab(tab);
    }
    devtools.classList.add('tabbed');
    devtools.querySelector('.devtools-bar').hidden = false;
    // Beside the player, the panel is as tall as it (within the window), so
    // their bottoms line up.
    if (media) {
      new ResizeObserver(([entry]) => {
        devtools.style.setProperty('--media-h', `${Math.round(entry.borderBoxSize?.[0]?.blockSize ?? media.offsetHeight)}px`);
      }).observe(media);
    }
    shownPane = null;
    selectPane(devtoolsTabs[0]?.getAttribute('aria-controls'));
    const tabList = devtools.querySelector('.devtools-tabs');
    tabList.addEventListener('click', (event) => {
      const tab = event.target.closest('[role="tab"]');
      if (tab) {
        selectPane(tab.getAttribute('aria-controls'));
      }
    });
    tabKeys(tabList, devtoolsTabs, () => shownPane, selectPane);

    // Full width below the player, or beside it.
    const widen = devtools.querySelector('.devtools-widen');
    if (widen) {
      widen.addEventListener('click', () => {
        const wide = widen.getAttribute('aria-pressed') !== 'true';
        widen.setAttribute('aria-pressed', String(wide));
        widen.setAttribute('aria-label', wide ? 'Show the panel beside the player' : 'Show the panel at full width, below the player');
        widen.title = wide ? 'Beside the player' : 'Full width';
        widen.querySelector('.icon').className = `icon ${wide ? 'i-close-fullscreen' : 'i-open-in-full'}`;
        devtools.parentElement.classList.toggle('wide', wide);
      });
    }

    devtools.addEventListener('click', (event) => {
      const row = event.target.closest('[data-at]');
      if (!row || !devtools.contains(row)) {
        return;
      }
      // A row's time seeks; so does a click anywhere on a step's row, apart
      // from its links and the screenshot buttons.
      const onSeek = event.target.closest('.seek');
      const onStep = row.matches('.timeline li') && !event.target.closest('a, button, summary, input, label');
      if (onSeek || onStep) {
        seek(Number(row.dataset.at), { row });
      }
    });
  }

  /** Shows the pane holding `row`, scrolls to it and shows its moment. */
  const selectRow = (row) => {
    const pane = paneOf(row);
    if (!pane) {
      return;
    }
    selectPane(pane.element.id);
    if (row.hidden) {
      filterOf(row)?.set(false);
    }
    pane.scrolledAt = performance.now();
    row.scrollIntoView({ block: 'center' });
    if (row.dataset.at !== undefined) {
      seek(Number(row.dataset.at), { row });
    }
  };

  // Opens the row the address points to, even if a filter hid it, showing
  // its pane first. A timeline row (a screenshot an unchanged one links to)
  // is only shown. A link to a pane shows it; to a media panel the switch
  // hides, that one.
  const reveal = () => {
    const target = location.hash ? document.getElementById(location.hash.slice(1)) : null;
    if (!target) {
      return;
    }
    if (mediaPanels.includes(target)) {
      selectMedia(target.id);
      return;
    }
    const pane = paneOf(target);
    if (pane) {
      selectPane(pane.element.id);
    }
    if (target.tagName !== 'TR' && target.tagName !== 'LI') {
      // A pane: bring the panel into sight, when stacked below the player
      // or at full width it may be far down the page.
      if (pane && devtools) {
        const box = devtools.getBoundingClientRect();
        if (box.top < 0 || box.top > window.innerHeight - 120) {
          devtools.scrollIntoView({ block: 'start' });
        }
      }
      return;
    }
    if (target.hidden) {
      filterOf(target)?.set(false);
    }
    const details = target.querySelector('details');
    if (details) {
      details.open = true;
    }
    if (pane) {
      pane.scrolledAt = performance.now();
    }
    target.scrollIntoView({ block: 'center' });
  };

  document.addEventListener('click', (event) => {
    // "Show details" works every time, also when the address already points
    // at the row and so would not change.
    const jump = event.target.closest('a.jump');
    if (jump) {
      event.preventDefault();
      if (location.hash === jump.hash) {
        reveal();
      } else {
        location.hash = jump.hash;
      }
      return;
    }
    // The failed requests and console errors tiles show only those; the
    // requests tile shows every request again.
    const tile = event.target.closest('a.stat');
    if (tile) {
      filterOf(document.getElementById(tile.hash.slice(1)))?.set(tile.hasAttribute('data-problems'));
      if (location.hash === tile.hash) {
        reveal();
      }
    }
  });
  window.addEventListener('hashchange', reveal);
  reveal();

  /**
   * window.stepcast, for the panes' own code (a pane is a section in
   * #devtools whose id a tab's aria-controls names: steps, console,
   * network, info). Times are ms after the recording started, as in the
   * rows' data-at.
   *
   * - registerPanel(name, element, rows?): adds a pane, or reads its rows
   *   again after they were rendered. `rows` defaults to the elements with
   *   data-at inside `element`. Those rows get .past and .current as the
   *   playhead passes them, the list follows playback, and a .seek button
   *   in a row seeks the player.
   * - onTime(callback): calls back with (at, playing) whenever the
   *   playhead moves; returns a function that stops it.
   * - seek(at, { play = true, row }): shows `at` in the players; `row`
   *   stays marked as current until the player gets there.
   * - selectPane(name), selectRow(row): show a pane; show a row in its
   *   pane, scroll to it and seek to it.
   * - setCount(name, count, problems): the numbers on a pane's tab.
   * - now(): where the player in sight is, or null before it says.
   * - pane(): the name of the pane in sight.
   *
   * Pane code that may run before this: use window.stepcast if it is
   * there, else wait for the `stepcast:ready` event on document. Rows must
   * be in time order in the page: the veil dims everything below the
   * current row.
   */
  window.stepcast = {
    registerPanel,
    onTime(callback) {
      listeners.add(callback);
      return () => listeners.delete(callback);
    },
    seek,
    selectPane,
    selectRow,
    setCount(name, count, problems = 0) {
      const tab = devtoolsTabs.find((t) => t.getAttribute('aria-controls') === name);
      const total = tab?.querySelector('[data-count]');
      if (total) {
        total.textContent = Number(count).toLocaleString('en-US');
      }
      const bad = tab?.querySelector('[data-problems]');
      if (bad) {
        bad.textContent = Number(problems).toLocaleString('en-US');
        bad.hidden = !problems;
      }
      if (tab) {
        labelTab(tab);
      }
    },
    now: () => lastAt,
    pane: () => shownPane,
  };
  document.dispatchEvent(new Event('stepcast:ready'));

  if (media) {
    const video = document.getElementById('session-video');
    if (video) {
      // When the video's first frame was recorded, in ms after the recording started.
      const offset = Number(video.dataset.offset) || 0;

      // The recorder writes no length into the file, so the browser learns it
      // only once it has read to the end. A seek far past the end makes it
      // look; a seek asked for meanwhile, or made before (the opening
      // moment, set as the page loads), waits for that.
      let measuring = false;
      let seekTo = null;
      const measure = () => {
        if (video.duration === Infinity && !measuring) {
          measuring = true;
          seekTo ??= video.currentTime;
          video.currentTime = 1e101;
        }
      };
      video.addEventListener('loadedmetadata', measure);
      // A long page may finish parsing after the video has loaded.
      if (video.readyState >= HTMLMediaElement.HAVE_METADATA) {
        measure();
      }
      const player = {
        moved: () => {},
        // The video shows the moment itself, playing on if it was.
        show(at) {
          const time = Math.max(0, (at - offset) / 1000);
          if (measuring) {
            seekTo = time;
          } else {
            video.currentTime = time;
          }
        },
        now: () => (measuring ? null : offset + video.currentTime * 1000),
        pause: () => video.pause(),
      };
      video.addEventListener('seeked', () => {
        if (measuring) {
          measuring = false;
          video.currentTime = seekTo ?? 0;
          seekTo = null;
          return;
        }
        player.moved(player.now(), false);
      });
      video.addEventListener('timeupdate', () => {
        if (!measuring && !video.seeking) {
          player.moved(player.now(), !video.paused);
        }
      });
      register(video.closest('.panel').id, player);

      // A video played from beside the report that is not there. On a large
      // report the error can fire before this script runs, so check it too.
      // (Not networkState: it reads NO_SOURCE before a present file starts
      // loading.)
      const showMissing = () => {
        document.querySelector('.video-missing')?.removeAttribute('hidden');
      };
      video.addEventListener('error', showMissing);
      if (video.error) showMissing();
    }
  }
})();
