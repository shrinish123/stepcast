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

  // The pane and the player in sight are kept in the address's query
  // (?pane=network&media=video), as the panes keep their filters, so a view
  // survives a reload and can be shared. A file:// page keeps its query too.
  const params = new URLSearchParams(location.search);
  // <url-state> (the same as in templates/panels.js; extension/test/url-state.test.js)
  /**
   * Sets each key of `values` in the query, taking out the empty ones.
   * `dropHash` for a choice the reader made: a row the address pointed to
   * must not pull the view back to its pane on a reload.
   */
  function setParams(values, dropHash = false) {
    const query = new URLSearchParams(location.search);
    for (const [key, value] of Object.entries(values)) {
      if (value) {
        query.set(key, value);
      } else {
        query.delete(key);
      }
    }
    const search = query.toString();
    const hash = dropHash ? '' : location.hash;
    if (search === location.search.slice(1) && hash === location.hash) {
      return;
    }
    try {
      history.replaceState(history.state, '', `${location.pathname}${search ? `?${search}` : ''}${hash}`);
    } catch {
      // A page that may not change its address: the view lasts until it is closed.
    }
  }
  // </url-state>

  // <player-helpers> (extension/test/player-controls.test.js)
  /** `ms` as `1:05`, or `1:02:05` past an hour, as the replay's clock shows it. */
  function clockText(ms) {
    const total = Math.max(0, Math.floor(ms / 1000));
    const [h, m, s] = [Math.floor(total / 3600), Math.floor(total / 60) % 60, total % 60];
    const ss = String(s).padStart(2, '0');
    return h > 0 ? `${h}:${String(m).padStart(2, '0')}:${ss}` : `${m}:${ss}`;
  }

  /**
   * Problems close together, as one mark: `items` in time order, `x` their
   * places in px. A group takes the next item while it is less than `gap`
   * px from the group's first, so a group is never wider than `gap`, and
   * sits where its first problem is.
   */
  function groupMarks(items, x, gap) {
    const groups = [];
    let first = -Infinity;
    items.forEach((item, i) => {
      if (groups.length > 0 && x[i] - first < gap) {
        groups[groups.length - 1].push(item);
      } else {
        groups.push([item]);
        first = x[i];
      }
    });
    return groups;
  }

  /**
   * What a key press does to the player: 'toggle', 'prev', 'next',
   * 'back' or 'forward' (a frame or a second), 'fullscreen', or null.
   * `inPlayer` says the key was pressed on the page itself (<body>) or in
   * the media panel, with the player at least partly in sight: anywhere
   * else (the panes, a request's details, a field) the keys are the
   * page's own, to type, scroll and read. Never with a modifier, and
   * never a key a control already used.
   */
  function shortcut(event, inPlayer) {
    if (!inPlayer || event.defaultPrevented || event.shiftKey || event.altKey || event.ctrlKey || event.metaKey) {
      return null;
    }
    const target = event.target;
    const action = { ' ': 'toggle', ArrowLeft: 'prev', ArrowRight: 'next', ',': 'back', '.': 'forward', f: 'fullscreen', F: 'fullscreen', i: 'inspect', I: 'inspect' }[event.key] ?? null;
    // On the position bar every key is the player's; its arrows go from step to step.
    if (target?.closest?.('input[type="range"]')) {
      return held(event, action);
    }
    // The video's own controls take Space and the arrows; a button focused
    // from the keyboard is pressed with Space.
    if (action === 'toggle' && target?.closest?.('button, video')) {
      return null;
    }
    if ((action === 'prev' || action === 'next') && target?.closest?.('video')) {
      return null;
    }
    return held(event, action);
  }

  /**
   * A held Space or F would play and pause, or go in and out, over and
   * over: its repeats do nothing ('held'), but stay the player's, so the
   * page does not scroll either.
   */
  function held(event, action) {
    return event.repeat && (action === 'toggle' || action === 'fullscreen') ? 'held' : action;
  }

  /**
   * The report's own address, opening at `ms` on the steps' clock: `?t=` in
   * seconds, to a tenth, rounded up so it never opens before the moment (a
   * step at 3115 ms opens at 3.2, on that step, not at 3.1 on the one before).
   */
  function linkAt(href, ms) {
    const url = new URL(href);
    url.searchParams.set('t', String(linkTime(ms) / 1000));
    return url.href;
  }

  /** The moment a link to `ms` opens at, in ms: up to the next tenth of a second. */
  function linkTime(ms) {
    return Math.ceil(Math.max(0, ms) / 100) * 100;
  }

  /** The moment `?t=` asks for, in ms, or null: plain decimal seconds only (not `0x10` or `1e3`). */
  function linkedMoment(search) {
    const t = new URLSearchParams(search).get('t');
    const seconds = t !== null && /^\d+(\.\d+)?$/.test(t) ? Number(t) : NaN;
    // Past about 30 years is no recording's moment (and 1e300 s is Infinity in ms).
    return Number.isFinite(seconds) && seconds >= 0 && seconds <= 1e9 ? seconds * 1000 : null;
  }

  /** The step after the playhead: the index of the first of `times` past `now` (by over 1 ms), or -1 to stay put. */
  function nextStep(times, now) {
    return times.findIndex((at) => at > now + 1);
  }

  /**
   * The step back from `now`, as an index of `times`, or -1 for the start
   * (0 ms): the step the playhead is in, or the one before it when the
   * playhead passed its start only just now (within half a second as the
   * reader sees it while playing, `speed` times more of the replay; within
   * a millisecond when paused). Steps at one moment count as one.
   */
  function prevStep(times, now, playing, speed) {
    const allowance = playing ? 500 * speed : 1;
    let index = times.length - 1;
    while (index >= 0 && times[index] > now) {
      index -= 1;
    }
    if (index >= 0 && now - times[index] < allowance) {
      const passed = times[index];
      while (index >= 0 && times[index] >= passed) {
        index -= 1;
      }
    }
    return index;
  }

  /**
   * Back pressed again soon (within 1.5 s): the step the last back went
   * to, when the playhead is still just past where that back left the
   * player (`landed`; it played on since, `speed` times `elapsed` ms) and
   * back from the playhead would pick that step again or an earlier one
   * (`picked`, its time), so back walks on rather than landing on it
   * again. Else null: back goes from the playhead, which also takes a
   * step that played in between. Played or paused since (`playing` is
   * not what it was after that back): null too.
   */
  function chainedBack(last, now, elapsed, speed, picked, playing) {
    // A step past where the last back left the player played since (a
    // step a held player never showed, before a late video's first frame,
    // did not).
    if (last === null || !(elapsed < 1500) || picked > Math.max(last.at, last.landed) || playing !== last.playing) {
      return null;
    }
    return now >= last.landed - 1 && now <= last.landed + elapsed * speed + 500 ? last.at : null;
  }

  /**
   * The steps the player's controls know (ticks, previous and next, the
   * caption) from the timeline's rows: rows with a moment, not the page's
   * own events (li.event), in page order, with their moments.
   */
  function stepsOf(rows) {
    return Array.from(rows)
      .filter((row) => !row.classList.contains('event'))
      .map((row) => ({ row, at: Number(row.dataset.at) }))
      .filter(({ at }) => Number.isFinite(at));
  }

  /**
   * The step a row click asked for (`pinned`), while the player is still
   * in the second before it that the replay plays first (the lead-in):
   * the caption, the link and the step buttons go by that step, not the
   * one the lead-in starts in. Else null.
   */
  function leadInStep(pinned, now) {
    return pinned !== null && now < pinned && now >= pinned - LEAD_IN_MS ? pinned : null;
  }
  // A row plays the replay from a second before its step (templates/replay.js, LEAD_MS); a little slack.
  const LEAD_IN_MS = 1100;

  /**
   * Whether a video seek landing at `current` (s) is the reader's, with the
   * video's own controls, rather than the report's: the report last set
   * `asked` (s), or never set one. Two seeks the report sets before the
   * browser reports the first both land on the second.
   */
  function readerSeek(asked, current) {
    return asked === null || Math.abs(current - asked) > 0.001;
  }

  /**
   * The player shown first, of the media panels' ids in page order: the
   * video when there is one, as it shows the page as it was on screen; the
   * replay is a click away. Else the first.
   */
  function firstMedia(ids) {
    return ids.includes('video') ? 'video' : ids[0] ?? null;
  }
  // </player-helpers>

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
      // A smooth scroll cut short by hiding its pane fires no scrollend.
      if (pane.element.hidden) {
        pane.ownScrolling = false;
        pane.smoothUntil = 0;
      }
    }
    // Also when a link or the panels' own code showed it: the address says
    // what is in sight.
    setParams(viewParams());
    // The row the playhead is at, in sight in the pane just shown.
    place(panes.get(name));
    follow(panes.get(name), true);
  };

  /** The pane and the player in sight, as the query keeps them: empty for the first of each. */
  const viewParams = () => ({
    pane: shownPane === devtoolsTabs[0]?.getAttribute('aria-controls') ? '' : shownPane ?? '',
    media: shown === firstMedia(mediaPanels.map((panel) => panel.id)) ? '' : shown ?? '',
  });

  /** A pane or a player the reader chose: shown, and kept in the address without its hash. */
  const choosePane = (name) => {
    selectPane(name);
    setParams(viewParams(), true);
  };
  const chooseMedia = (id) => {
    selectMedia(id);
    setParams(viewParams(), true);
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
    pane.unfollowed = false;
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
      // A row marked without following (the player saying where it is as
      // it arrives) is followed by the next move that would, even inside it.
      pane.unfollowed ||= changed;
      return;
    }
    // When the current row changes, and while playing every
    // FOLLOW_CHECK_MS too, which brings back a row that went out of sight.
    // follow() scrolls only when the row is out of sight.
    if (changed || pane.unfollowed || (playing && performance.now() - pane.followedAt > FOLLOW_CHECK_MS)) {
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
        unfollowed: false,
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
  let shown = firstMedia(mediaPanels.map((panel) => panel.id));
  // The moment a row asked for, for a player that comes later; first, the
  // one the address asks for (`?t=12.5`, a link to a moment).
  let wanted = linkedMoment(location.search);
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

  // Where the last skip went, when the player could not go there: a video
  // starts after the recording, so a step before its first frame lands on
  // that frame, and a step after the player's end on its end. The next skip
  // goes on from the step, not from where the player is held.
  let clamped = null;
  // Where the last back went, when and on which player, for presses close
  // together (skip()).
  let lastBack = null;
  // The step a row click played the replay toward, from a second before
  // it (the replay's lead-in, player.leadIn): until the player gets there,
  // the caption, the link and the step buttons go by it. Only the report's
  // own seeks set it; the reader moving the player clears it (scrubbed()).
  let leadIn = null;
  // The moment the player in sight shows: where it is, or the step a
  // clamped skip went to. The caption and the copied link both say it.
  let shownMoment = null;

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
    // Held at its first frame or its end by a step it cannot show (see
    // hold()): the caption and the steps say the step the reader chose,
    // until playing moves it on.
    if (playing && clamped !== null && Math.abs(at - clamped.landed) > 1) {
      // The held step is behind it now (a video that ended plays from its
      // start): its row is not waited for either.
      if (pinnedUntil === clamped.at) {
        pinnedUntil = null;
      }
      clamped = null;
    }
    // The reader played, paused or moved the player since the last back
    // (its bar, its own controls): the next back starts from the playhead.
    if (lastBack !== null && (playing !== lastBack.playing || (!playing && Math.abs(at - lastBack.landed) > 1))) {
      lastBack = null;
    }
    const held = !playing && clamped !== null && Math.abs(at - clamped.landed) <= 1;
    lastAt = at;
    if (leadIn !== null && at >= leadIn) {
      leadIn = null;
    }
    shownMoment = held ? clamped.at : leadInStep(leadIn, at) ?? at;
    showMoment(id, shownMoment);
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
      const before = playing ? at < pinnedUntil : Math.abs(shownMoment - pinnedUntil) <= 0.5;
      if (before) {
        return;
      }
      pinnedUntil = null;
    }
    // Moved while paused (the position bar, the other player) is a jump;
    // a player saying where it is as it arrives moves no list. Held by a
    // clamped skip, the rows mark the step it went to.
    markAll(shownMoment, playing ? 'play' : first ? null : 'jump');
  };

  const register = (id, player) => {
    if (!id || players.has(id)) {
      return;
    }
    players.set(id, player);
    player.moved = (at, playing) => moved(id, at, playing);
    // The reader moved it with its own controls (the replay's bar, the
    // video's): no row is waited for, and no lead-in stands.
    player.scrubbed = () => {
      if (id === shown) {
        pinnedUntil = null;
        leadIn = null;
      }
    };
    controls(id, player);
    // A row chosen before this player came is shown, paused; else the opening moment.
    if (wanted !== null) {
      player.show(wanted, false);
      // A step it cannot show (`?t=` past its end, say) is held, as a seek
      // holds it; a moment with no step there is left where it clamps.
      const step = stepNear(wanted);
      if (id === shown && step !== null) {
        hold(player, step);
      }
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
    clamped = null;
    lastBack = null;
    leadIn = play && players.get(shown)?.leadIn && !pastEnd(players.get(shown), at) ? at : null;
    opening.clear();
    if (players.size > 0) {
      engage();
    }
    markAll(at, row ? null : 'jump');
    const pane = row ? paneOf(row) : null;
    if (pane) {
      setCurrent(pane, row);
    }
    // Playing from a moment past the player's end would start it over, and
    // drop the step held there.
    for (const [id, player] of players) {
      player.show(at, play && id === shown && !pastEnd(player, at));
    }
    hold(players.get(shown), at);
    // Stacked, the player is above the lists: bring it into sight.
    if (media) {
      const box = media.getBoundingClientRect();
      if (box.bottom < 0 || box.top > window.innerHeight) {
        media.scrollIntoView({ block: 'start', behavior: 'smooth' });
      }
    }
  };

  /**
   * A step the player in sight cannot show (before its first frame, or
   * after its end): it is held at that bound, and the caption, the steps
   * and the link say the step, until it plays on (moved()). Every way of
   * choosing a moment comes here: a skip, a row, a tick, `?t=`.
   */
  const hold = (player, at) => {
    const reach = player?.reach?.() ?? player?.range?.();
    if (!reach || (at >= reach.from && at <= reach.to)) {
      return;
    }
    // Where it says it is now: the replay reads back a few ms off the
    // bound, and a video may read back the moment asked for until its seek
    // ends.
    const landed = player.now();
    const inside = Number.isFinite(landed) && landed >= reach.from - 1 && landed <= reach.to + 1;
    clamped = { at, landed: inside ? landed : at < reach.from ? reach.from : reach.to };
    // The replay said where it is during the seek, before this knew it
    // was held: say it again, so the caption and the steps show the step.
    moved(shown, clamped.landed, false);
  };

  /**
   * The step at `at`, or just before it by under a tenth of a second (a
   * link rounds its moment up to the tenth), as its time; else null.
   */
  const stepNear = (at) => {
    const index = lastAtOrBefore(stepTimes, at);
    return index >= 0 && at - stepTimes[index] < 100 ? stepTimes[index] : null;
  };

  /** Whether `at` is at or past the end of what `player` can show: playing on from there would start over. */
  const pastEnd = (player, at) => {
    const reach = player?.reach?.() ?? player?.range?.();
    return Boolean(reach) && at >= reach.to - 1;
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
      // The other player shows where this one was, not a skip it clamped.
      clamped = null;
      lastBack = null;
      // The replay's lead-in is the replay's: the other player stands at the moment.
      leadIn = null;
      players.get(id)?.show(at, false);
      lastAt = at;
      markAll(at, 'jump');
    }
  };

  // ── The players' shared controls: the marks on their position bars, the
  // step at the playhead, the step buttons, full screen, a link to the
  // moment and the keyboard. A player may bring range() (the moments its
  // bar spans), marks (the element they go in), screen (what full screen
  // shows), play(), playing() and frame (the ms a frame step moves).
  const stepRows = stepsOf(document.querySelectorAll('.timeline li[data-at]:not(.event)'));
  const problemRows = Array.from(document.querySelectorAll('.media-problems > li[data-at]'))
    .map((row) => ({ row, at: Number(row.dataset.at) }))
    .filter(({ at }) => Number.isFinite(at))
    .sort((a, b) => a.at - b.at);
  const stepTimes = stepRows.map(({ at }) => at);
  // Problems whose dots would touch share one, with their count.
  const GROUP_PX = 24;

  /** A step's row as one line: "Clicked button “Pay”", without its selector. */
  const stepText = (row) => {
    const title = row.querySelector('.row-title')?.cloneNode(true);
    if (!title) {
      return '';
    }
    title.querySelectorAll('.selector, .visually-hidden').forEach((part) => part.remove());
    return title.textContent.replace(/\s+/g, ' ').trim();
  };

  /**
   * A problem's mark opens its details: the first of its group, or the
   * first in the pane in sight (a failed request and the console error it
   * caused share a spot), by the address, as a link to it would.
   */
  const openProblem = (group) => {
    const kind = { network: 'request-', console: 'console-' }[shownPane];
    const picked = (kind && group.find(({ row }) => row.dataset.target.startsWith(kind))) ?? group[0];
    const target = picked.row.dataset.target;
    seek(picked.at, { play: false });
    // In full screen the details would open out of sight: the mark only seeks.
    if (document.fullscreenElement) {
      return;
    }
    // The pane focuses the row it opens (panels.js, once it has drawn it):
    // that is undone, so the focus stays where it was, on the
    // page (a mouse press takes none) or on the mark (from the keyboard),
    // and the player's keys keep working.
    const before = document.activeElement;
    const stop = () => {
      document.removeEventListener('focusin', undo);
      document.removeEventListener('pointerdown', stop, true);
      document.removeEventListener('keydown', stop, true);
    };
    // The pane may focus the row more than once as it draws it: each of
    // those moves is undone, nothing else.
    const undo = (event) => {
      if (!devtools?.contains(event.target) || !event.target.closest('[role="row"]')) {
        return;
      }
      if (before && before !== document.body && before.isConnected) {
        before.focus({ preventScroll: true });
      } else {
        event.target.blur();
      }
    };
    document.addEventListener('focusin', undo);
    // A press or a key of the reader's own, or two seconds gone by, and
    // the focus is theirs to move.
    document.addEventListener('pointerdown', stop, true);
    document.addEventListener('keydown', stop, true);
    setTimeout(stop, 2000);
    if (location.hash === `#${target}`) {
      window.dispatchEvent(new HashChangeEvent('hashchange'));
    } else {
      location.hash = target;
    }
  };

  /** The marks' boxes that already move the focus between their marks. */
  const roving = new WeakSet();
  /** The problems each mark holds. */
  const groupsOf = new WeakMap();

  /** Draws a player's marks for its bar's range: a tick per step and note, a dot per group of problems. */
  const drawMarks = (player) => {
    const range = player.range?.();
    const box = player.marks;
    if (!box || !range || !(range.to > range.from)) {
      return;
    }
    const width = box.clientWidth;
    const place = (at) => (at - range.from) / (range.to - range.from);
    const inside = ({ at }) => place(at) >= 0 && place(at) <= 1;
    // A step's tick shows the step, as its row does; the row is how the
    // keyboard gets there, so the tick is only for the pointer.
    const ticks = stepRows.filter(inside).map(({ at, row }) => {
      const tick = document.createElement('span');
      tick.className = 'player-tick';
      tick.style.left = `${place(at) * 100}%`;
      tick.title = `${row.querySelector('.seek')?.textContent ?? clockText(at)} ${stepText(row)}`;
      tick.setAttribute('aria-hidden', 'true');
      // As the step buttons do: the step, playing on if the player was.
      tick.addEventListener('click', () => {
        const player = players.get(shown);
        const resume = player?.playing?.() ?? false;
        seek(at, { play: false, row });
        if (resume && !pastEnd(player, at)) {
          player.play?.();
        }
      });
      return tick;
    });
    const visible = problemRows.filter(inside);
    const groups = groupMarks(visible, visible.map(({ at }) => place(at) * width), GROUP_PX);
    const dots = groups.map((group) => {
      const dot = document.createElement('button');
      dot.type = 'button';
      dot.className = 'player-problem';
      dot.style.left = `${place(group[0].at) * 100}%`;
      dot.textContent = group.length > 1 ? String(group.length) : '';
      // Each at the time its row in the pane says.
      const lines = group.map(({ row, at }) => `${row.dataset.time || clockText(at)} ${row.textContent}`);
      dot.title = lines.join('\n');
      dot.setAttribute('aria-label', group.length > 1 ? `${group.length} problems: ${lines.join('; ')}` : `Show ${lines[0]}`);
      dot.addEventListener('click', () => openProblem(group));
      groupsOf.set(dot, group);
      return dot;
    });
    // One tab stop for the marks; Left and Right go between them. A redraw
    // (the bar changed width, so problems group differently) keeps it on
    // the mark that holds the problem it was on.
    const was = box.rovingAt;
    const holding = was === undefined ? -1 : groups.findIndex((group) => group.some(({ at }) => at === was));
    const focusedAt = holding >= 0 ? holding : dots.length > 0 ? Math.min(box.roving ?? 0, dots.length - 1) : 0;
    box.roving = focusedAt;
    dots.forEach((dot, i) => {
      dot.tabIndex = i === focusedAt ? 0 : -1;
    });
    // A redraw (the bar changed width) keeps the focus on the same mark.
    const hadFocus = box.contains(document.activeElement);
    box.replaceChildren(...ticks, ...dots);
    if (hadFocus && dots[focusedAt]) {
      dots[focusedAt].focus({ preventScroll: true });
    }
    if (!roving.has(box)) {
      roving.add(box);
      box.addEventListener('focusin', (event) => {
        const group = groupsOf.get(event.target);
        if (group && !group.some(({ at }) => at === box.rovingAt)) {
          box.rovingAt = group[0].at;
        }
      });
      box.addEventListener('keydown', (event) => {
        const all = Array.from(box.querySelectorAll('.player-problem'));
        const at = all.indexOf(event.target);
        const step = { ArrowLeft: -1, ArrowRight: 1, Home: -Infinity, End: Infinity }[event.key];
        if (at < 0 || step === undefined) {
          return;
        }
        const next = Math.min(all.length - 1, Math.max(0, Number.isFinite(step) ? at + step : step > 0 ? all.length - 1 : 0));
        all.forEach((dot, i) => {
          dot.tabIndex = i === next ? 0 : -1;
        });
        box.roving = next;
        box.rovingAt = groupsOf.get(all[next])?.[0].at;
        all[next].focus();
        event.preventDefault();
      });
    }
  };

  /** The controls in a player's panel, set up once it has registered. */
  const controls = (id, player) => {
    const panel = document.getElementById(id);
    if (!panel) {
      return;
    }
    if (player.marks) {
      drawMarks(player);
      // Problems that touch at one width may not at another.
      let lastWidth = player.marks.clientWidth;
      new ResizeObserver(() => {
        if (player.marks.clientWidth !== lastWidth) {
          lastWidth = player.marks.clientWidth;
          drawMarks(player);
        }
      }).observe(player.marks);
    }
    panel.querySelector('.player-prev')?.addEventListener('click', () => skip(-1));
    panel.querySelector('.player-next')?.addEventListener('click', () => skip(1));
    const fullscreenButton = panel.querySelector('.player-fullscreen');
    if (fullscreenButton && !document.fullscreenEnabled) {
      fullscreenButton.hidden = true;
    }
    fullscreenButton?.addEventListener('click', () => fullscreen(player));
    panel.querySelector('.player-link')?.addEventListener('click', () => copyLink());
    showMoment(id, player.now());
  };

  /** The caption and the link's time in a player's panel, for the moment `at`. */
  const showMoment = (id, at) => {
    const panel = document.getElementById(id);
    if (!panel || at === null || !Number.isFinite(at)) {
      return;
    }
    const index = lastAtOrBefore(stepTimes, at);
    const caption = panel.querySelector('.player-caption');
    if (caption) {
      const text = index >= 0 ? stepText(stepRows[index].row) : '';
      if (caption.textContent !== text) {
        caption.textContent = text;
        caption.title = text;
      }
    }
    const time = panel.querySelector('.player-link-time');
    const clock = clockText(linkTime(at));
    if (time && time.textContent !== clock) {
      time.textContent = clock;
      panel.querySelector('.player-link').setAttribute('aria-label', `Copy link at ${clock}`);
    }
  };

  /**
   * Goes to the step before (`-1`) or after (`1`) the playhead, playing on
   * if it was (nextStep and prevStep choose it).
   */
  const skip = (direction) => {
    const player = players.get(shown);
    const now = player?.now();
    if (now === null || now === undefined || stepRows.length === 0) {
      return;
    }
    const resume = player.playing?.() ?? false;
    const speed = player.rate?.() ?? 1;
    const clampedFrom = clamped !== null && Math.abs(now - clamped.landed) <= 1 ? clamped.at : null;
    // In a row's lead-in: from the step the row asked for, as if there.
    const leadFrom = clampedFrom === null ? leadInStep(leadIn, now) : null;
    // Back pressed again soon, on the same player, with the playhead still
    // just past where the last back went (it played on since): back from
    // that step, not from the playhead, or playing would keep landing on it.
    const last = direction < 0 && lastBack?.player === shown ? lastBack : null;
    const fromPlayhead = prevStep(stepTimes, now, resume, speed);
    const picked = fromPlayhead < 0 ? 0 : stepTimes[fromPlayhead];
    const chainedFrom = chainedBack(last, now, last ? performance.now() - last.time : Infinity, speed, picked, resume);
    const chained = chainedFrom !== null;
    const from = clampedFrom ?? leadFrom ?? chainedFrom ?? now;
    let at;
    let row = null;
    if (direction > 0) {
      const index = nextStep(stepTimes, from);
      if (index < 0) {
        return;
      }
      ({ at, row } = stepRows[index]);
    } else {
      const index = prevStep(stepTimes, from, resume && clampedFrom === null && leadFrom === null && !chained, speed);
      ({ at, row } = index >= 0 ? stepRows[index] : { at: 0, row: null });
    }
    seek(at, { play: false, row });
    if (direction < 0) {
      lastBack = { at, landed: clamped?.landed ?? player.now() ?? at, time: performance.now(), player: shown, playing: resume && !pastEnd(player, at) };
    }
    // Playing on from the player's end would start it over.
    if (resume && !pastEnd(player, at)) {
      player.play?.();
    }
  };

  /** Moves the player in sight by `direction` frames (a second for the replay), paused. */
  const nudge = (direction) => {
    const player = players.get(shown);
    const now = player?.now();
    if (now === null || now === undefined || !player.frame) {
      return;
    }
    player.pause();
    seek(Math.max(0, now + direction * player.frame), { play: false });
  };

  /** Full screen for the player in sight, or back. */
  // Where the page was scrolled before full screen, put back after it: a
  // narrow page can come back scrolled far down.
  let scrolledBefore = null;
  const fullscreen = (player) => {
    if (document.fullscreenElement) {
      document.exitFullscreen?.().catch(() => {});
    } else if (player?.screen?.requestFullscreen) {
      scrolledBefore = [window.scrollX, window.scrollY];
      player.screen.requestFullscreen().catch(() => {
        scrolledBefore = null;
      });
    }
  };
  document.addEventListener('fullscreenchange', () => {
    const on = Boolean(document.fullscreenElement);
    if (!on && scrolledBefore) {
      const [x, y] = scrolledBefore;
      scrolledBefore = null;
      // Once the page has its own size again.
      requestAnimationFrame(() => window.scrollTo(x, y));
    }
    for (const button of document.querySelectorAll('.player-fullscreen')) {
      const label = on ? 'Exit full screen (F)' : 'Full screen (F)';
      button.setAttribute('aria-label', label);
      button.title = label;
      button.querySelector('.icon').className = `icon ${on ? 'i-close-fullscreen' : 'i-open-in-full'}`;
    }
  });

  // <copy-text> (as templates/agent.js copies)
  /** Puts `text` on the clipboard, or where a file:// page lacks the API, through a selected textarea. */
  const copyText = async (text) => {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      const area = document.createElement('textarea');
      area.className = 'visually-hidden';
      area.value = text;
      document.body.append(area);
      area.select();
      let ok = false;
      try {
        ok = document.execCommand('copy');
      } catch {
        ok = false;
      }
      area.remove();
      return ok;
    }
  };
  // </copy-text>
  // The panels' toast (templates/panels.css), as the report's other copies say so.
  const toast = document.createElement('div');
  toast.className = 'dt-toast';
  toast.setAttribute('role', 'status');
  toast.setAttribute('aria-live', 'polite');
  let toastTimer = 0;
  const say = (text) => {
    // In full screen only that element shows: the toast goes inside it.
    const host = document.fullscreenElement ?? document.body;
    if (toast.parentElement !== host) {
      host.append(toast);
    }
    toast.textContent = text;
    toast.classList.add('shown');
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => toast.classList.remove('shown'), 4000);
  };

  /** Copies the report's address, opening at the moment the player in sight is at. */
  const copyLink = async () => {
    const at = shownMoment ?? players.get(shown)?.now();
    if (at === null || at === undefined) {
      return;
    }
    const ok = await copyText(linkAt(location.href, at));
    // The time the link opens at, which rounds up.
    say(ok ? `Copied a link to ${clockText(linkTime(at))}.` : 'Could not copy: the browser refused.');
  };

  // A player's button or a media tab pressed with the mouse does not take
  // the focus, so Space plays or pauses afterwards rather than pressing it
  // again, and the arrows step rather than switching tabs. The keyboard's
  // Tab still focuses them.
  media?.addEventListener('mousedown', (event) => {
    if (event.button === 0 && event.target.closest('.player-row button, .player-problem, .media-tab')) {
      event.preventDefault();
      // A field typed in before keeps no hold on the keys.
      const active = document.activeElement;
      if (active && active !== document.body && !media.contains(active)) {
        active.blur();
      }
    }
  });

  /** Whether a key pressed on `target` is for the player: on the page itself or in the media panel, the player in sight. */
  const forPlayer = (target) => {
    const home = target === document.body || target === document.documentElement || Boolean(media?.contains(target));
    if (!home || !media) {
      return false;
    }
    if (document.fullscreenElement) {
      return true;
    }
    const box = media.getBoundingClientRect();
    return box.bottom > 0 && box.top < window.innerHeight;
  };

  document.addEventListener('keydown', (event) => {
    const player = players.get(shown);
    const action = player ? shortcut(event, forPlayer(event.target)) : null;
    if (!action) {
      return;
    }
    // I inspects the replay's elements, from whichever player is in sight.
    if (action === 'inspect') {
      const replay = players.get('replay');
      if (replay?.inspect && !event.repeat) {
        if (shown !== 'replay') {
          chooseMedia('replay');
        }
        replay.inspect();
        event.preventDefault();
      }
      return;
    }
    // A key this player has nothing for (the screenshots cannot play, go
    // full screen or step a frame) is the page's: Space scrolls it.
    const fullscreenKey = action === 'fullscreen' || (action === 'held' && event.key !== ' ');
    const can = action === 'prev' || action === 'next'
      || (fullscreenKey ? Boolean(player.screen && document.fullscreenEnabled)
        : action === 'toggle' || action === 'held' ? Boolean(player.play) : Boolean(player.frame));
    if (!can) {
      return;
    }
    if (action === 'toggle') {
      if (player.playing()) {
        player.pause();
      } else {
        player.play();
      }
    } else if (action === 'prev' || action === 'next') {
      skip(action === 'next' ? 1 : -1);
    } else if (action === 'back' || action === 'forward') {
      nudge(action === 'forward' ? 1 : -1);
    } else if (action === 'fullscreen') {
      fullscreen(player);
    }
    event.preventDefault();
  });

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
        chooseMedia(tab.getAttribute('aria-controls'));
      }
    });
    tabKeys(switcher, mediaTabs, () => shown, chooseMedia);
    if (mediaPanels.some((panel) => panel.id === params.get('media'))) {
      selectMedia(params.get('media'));
    }
  }

  if (media) {
    media.addEventListener('stepcast:player', (event) => {
      register(event.target.closest('.panel')?.id, event.detail);
    });
  }

  /** A tab's name for screen readers: "Console, 2 errors". */
  const labelTab = (tab) => {
    const parts = [tab.dataset.label];
    const bad = tab.querySelector('[data-problems]');
    if (bad && !bad.hidden && tab.dataset.problemNouns) {
      const [one, many] = tab.dataset.problemNouns.split(' ');
      const n = Number(bad.textContent.replace(/,/g, ''));
      parts.push(`${bad.textContent} ${n === 1 ? one : many}`);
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
    devtools.querySelector('.devtools-bar').hidden = false;
    shownPane = null;
    selectPane(panes.has(params.get('pane')) ? params.get('pane') : devtoolsTabs[0]?.getAttribute('aria-controls'));
    const tabList = devtools.querySelector('.devtools-tabs');
    tabList.addEventListener('click', (event) => {
      const tab = event.target.closest('[role="tab"]');
      if (tab) {
        choosePane(tab.getAttribute('aria-controls'));
      }
    });
    tabKeys(tabList, devtoolsTabs, () => shownPane, choosePane);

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

    // The divider: the panel's width beside the player, between 400px and
    // what leaves the player 320px, kept for the next report.
    const resizer = devtools.querySelector('.devtools-resizer');
    if (resizer) {
      const root = document.documentElement;
      /** The divider's value for screen readers: the panel's width, and its range. */
      const showWidth = (width, max) => {
        resizer.setAttribute('aria-valuemin', '400');
        resizer.setAttribute('aria-valuemax', String(Math.max(400, max)));
        resizer.setAttribute('aria-valuenow', String(width));
      };
      showWidth(Math.round(devtools.getBoundingClientRect().width), Math.round(devtools.closest('main').getBoundingClientRect().width - 320));
      const setWidth = (px) => {
        // The two columns are the page's own (templates/report.html).
        const max = Math.round(devtools.closest('main').getBoundingClientRect().width - 320);
        const width = Math.round(Math.min(Math.max(px, 400), max));
        root.style.setProperty('--devtools-w', `${width}px`);
        showWidth(width, max);
        try {
          localStorage.setItem('stepcast-devtools-width', String(width));
        } catch {
          // No storage: the width holds for this visit only.
        }
      };
      resizer.addEventListener('pointerdown', (event) => {
        event.preventDefault();
        resizer.setPointerCapture(event.pointerId);
        resizer.classList.add('dragging');
        root.classList.add('resizing');
        const right = devtools.getBoundingClientRect().right;
        const move = (e) => setWidth(right - e.clientX);
        const up = () => {
          resizer.removeEventListener('pointermove', move);
          resizer.classList.remove('dragging');
          root.classList.remove('resizing');
        };
        resizer.addEventListener('pointermove', move);
        resizer.addEventListener('pointerup', up, { once: true });
        resizer.addEventListener('pointercancel', up, { once: true });
      });
      resizer.addEventListener('keydown', (event) => {
        const now = devtools.getBoundingClientRect().width;
        const to = { ArrowLeft: now + 32, ArrowRight: now - 32, Home: 400, End: Infinity }[event.key];
        if (to === undefined) return;
        event.preventDefault();
        setWidth(to);
      });
      resizer.addEventListener('dblclick', () => {
        root.style.removeProperty('--devtools-w');
        try {
          localStorage.removeItem('stepcast-devtools-width');
        } catch {
          // Nothing kept.
        }
      });
    }

    devtools.addEventListener('click', (event) => {
      const row = event.target.closest('[data-at]');
      if (!row || !devtools.contains(row)) {
        return;
      }
      // A row's time seeks; so does a click anywhere on a step's row, apart
      // from its links.
      const onSeek = event.target.closest('.seek');
      const onStep = row.matches('.timeline li') && !event.target.closest('a, button, summary, input, label');
      if (onSeek || onStep) {
        seek(Number(row.dataset.at), { row });
        // A step chosen to play hands the keys to the player (Space pauses
        // it); a click anywhere else in a pane keeps them in the pane.
        if (event.detail > 0 && row.matches('.timeline li') && devtools.contains(document.activeElement)) {
          document.activeElement.blur();
        }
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
    pane.scrolledAt = performance.now();
    row.scrollIntoView({ block: 'center' });
    if (row.dataset.at !== undefined) {
      seek(Number(row.dataset.at), { row });
    }
  };

  // The identical steps that follow a step are folded under a button on it,
  // "+2 more (steps 2–3)" (extension/test/step-fold.test.js).
  // <step-fold>
  const addFold = (head, number) => {
    const rows = [];
    for (let row = head.nextElementSibling; row?.classList.contains('repeat'); row = row.nextElementSibling) {
      row.id = `fold-${number}-${rows.length + 1}`;
      rows.push(row);
    }
    const label = `+${head.dataset.more} more (${head.dataset.folds})`;
    const button = document.createElement('button');
    button.type = 'button';
    button.className = 'fold';
    button.textContent = label;
    button.setAttribute('aria-expanded', 'false');
    button.setAttribute('aria-controls', rows.map((row) => row.id).join(' '));
    button.addEventListener('click', () => {
      const open = button.getAttribute('aria-expanded') !== 'true';
      button.setAttribute('aria-expanded', String(open));
      button.textContent = open ? 'Show less' : label;
      for (const row of rows) {
        row.classList.toggle('open', open);
      }
    });
    head.lastElementChild.append(button);
  };
  document.querySelectorAll('.timeline li[data-more]').forEach(addFold);
  // </step-fold>

  // Opens the row the address points to, even if a filter hid it, showing
  // its pane first. A link to a pane shows it; to a media panel the switch
  // hides, that one; to a heading in a pane (the footer's "About
  // redaction"), that pane, scrolled to the heading.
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
      if (pane && target !== pane.element) {
        pane.scrolledAt = performance.now();
        target.scrollIntoView({ block: 'start' });
        target.focus({ preventScroll: true });
        // On a reload the browser puts back where the page was scrolled
        // once it has loaded, and that can carry the heading out of the
        // pane's sight: scroll to it again then.
        if (document.readyState !== 'complete') {
          window.addEventListener('load', () => requestAnimationFrame(() => target.scrollIntoView({ block: 'start' })), { once: true });
        }
      }
      return;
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
    // The footer's link works every time too.
    const link = event.target.closest('footer a');
    if (link && location.hash === link.hash) {
      reveal();
    }
  });
  // A link or Back went to another hash: show it, then write the view
  // into the address, as Back may have brought an older query with it.
  // Back between two entries with the same hash fires popstate only.
  const followHistory = () => {
    reveal();
    setParams(viewParams());
  };
  window.addEventListener('hashchange', followHistory);
  window.addEventListener('popstate', followHistory);
  reveal();
  setParams(viewParams());
  // The panes and the player are shown by this script now: theme.js's
  // first-paint stand-ins go (see templates/report.html).
  delete document.documentElement.dataset.pane;
  delete document.documentElement.dataset.media;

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
    now: () => lastAt,
    pane: () => shownPane,
  };
  document.dispatchEvent(new Event('stepcast:ready'));

  // Without a replay or a video, the screenshots stand in for a player: a
  // moment shows the first screenshot taken at or after it (a step's is
  // taken once the page settled after it), else the last one.
  const shotsPanel = document.getElementById('shots');
  if (shotsPanel) {
    const frames = Array.from(shotsPanel.querySelectorAll('img[data-times]'), (img) => ({
      img,
      times: img.dataset.times.split(' ').map(Number).filter(Number.isFinite),
    }));
    let at = null;
    const player = {
      moved: () => {},
      show(moment) {
        let pick = null;
        let best = Infinity;
        for (const frame of frames) {
          for (const time of frame.times) {
            if (time >= moment - 0.5 && time < best) {
              best = time;
              pick = frame;
            }
          }
        }
        pick ??= frames[frames.length - 1];
        for (const frame of frames) {
          frame.img.hidden = frame !== pick;
        }
        at = moment;
        player.moved(at, false);
      },
      now: () => at,
      pause: () => {},
    };
    if (frames.length > 0) {
      player.show(frames[0].times[0] ?? 0);
      register(shotsPanel.id, player);
      // From now on this shows one at a time (until now, CSS showed the first).
      shotsPanel.querySelector('.shots-stage')?.classList.add('ready');
    }
  }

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
      // The time the report last set (s): a seek that lands elsewhere is the reader's.
      let askedTime = null;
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
            // As the video took it: it clamps a time past its end.
            askedTime = video.currentTime;
          }
        },
        now: () => (measuring ? null : offset + video.currentTime * 1000),
        pause: () => video.pause(),
        play: () => {
          video.play().catch(() => {});
        },
        playing: () => !video.paused && !video.ended,
        rate: () => video.playbackRate || 1,
        // One frame at 30 a second.
        frame: 1000 / 30,
        screen: video.closest('.panel'),
        marks: video.closest('.panel').querySelector('.player-marks'),
        // Once the browser knows the video's length.
        range: () => (measuring || !Number.isFinite(video.duration) || !(video.duration > 0)
          ? null
          : { from: offset, to: offset + video.duration * 1000 }),
      };
      // Under the video, a thin bar of its moment among the steps, with the
      // replay's marks: it fills as the video plays, and a click on it seeks.
      const panelId = video.closest('.panel').id;
      const bar = video.closest('.panel').querySelector('.video-controls');
      const track = bar?.querySelector('.video-track');
      const progress = bar?.querySelector('.video-progress');
      const showProgress = () => {
        if (progress && !measuring && video.duration > 0 && Number.isFinite(video.duration)) {
          progress.style.transform = `scaleX(${Math.min(1, video.currentTime / video.duration)})`;
        }
      };
      let drawn = false;
      const known = () => {
        if (!drawn && player.range()) {
          drawn = true;
          drawMarks(player);
          // Its length known only now: a moment asked for before (`?t=`, a
          // row) that it cannot show is held, if it still stands there.
          const range = player.range();
          const now = player.now();
          const step = wanted === null ? null : stepNear(wanted);
          if (shown === panelId && clamped === null && step !== null && (step < range.from || step > range.to)
            && Number.isFinite(now) && (Math.abs(now - range.from) <= 1 || Math.abs(now - range.to) <= 1)) {
            hold(player, step);
          }
        }
        showProgress();
      };
      video.addEventListener('durationchange', known);
      video.addEventListener('timeupdate', showProgress);
      // Pressed and dragged, it scrubs as it goes.
      const scrubTo = (event) => {
        const range = player.range();
        if (!range) {
          return;
        }
        const box = track.getBoundingClientRect();
        const share = Math.min(1, Math.max(0, (event.clientX - box.left) / box.width));
        seek(range.from + share * (range.to - range.from), { play: false });
      };
      // A press on a mark is a click on it, unless it moves more than 4 px:
      // then it scrubs too.
      let pressedOnMark = null;
      track?.addEventListener('pointerdown', (event) => {
        if (event.button !== 0) {
          return;
        }
        if (event.target.closest('.player-problem, .player-tick')) {
          pressedOnMark = { x: event.clientX, id: event.pointerId };
          return;
        }
        track.setPointerCapture(event.pointerId);
        scrubTo(event);
      });
      track?.addEventListener('pointermove', (event) => {
        if (pressedOnMark?.id === event.pointerId && Math.abs(event.clientX - pressedOnMark.x) > 4) {
          pressedOnMark = null;
          track.setPointerCapture(event.pointerId);
        }
        if (track.hasPointerCapture(event.pointerId)) {
          scrubTo(event);
        }
      });
      track?.addEventListener('pointerup', () => {
        pressedOnMark = null;
      });
      // A seek the report did not ask for is the reader's, with the video's
      // own controls.
      video.addEventListener('seeking', () => {
        if (!measuring && readerSeek(askedTime, video.currentTime)) {
          player.scrubbed?.();
        }
      });
      video.addEventListener('seeked', () => {
        if (measuring) {
          measuring = false;
          video.currentTime = seekTo ?? 0;
          askedTime = video.currentTime;
          seekTo = null;
          known();
          return;
        }
        // That seek has landed: the next one at the same time is the reader's.
        if (!video.seeking) {
          askedTime = null;
        }
        showProgress();
        player.moved(player.now(), !video.paused && !video.ended);
      });
      video.addEventListener('timeupdate', () => {
        if (!measuring && !video.seeking) {
          player.moved(player.now(), !video.paused);
        }
      });
      register(video.closest('.panel').id, player);
      if (bar) {
        bar.hidden = false;
      }
      known();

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
