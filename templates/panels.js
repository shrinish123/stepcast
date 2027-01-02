// The network and console panels of a stepcast report, drawn from the JSON
// the report carries (src/report/panels.rs): the session's HAR with a row
// of report facts beside each request, and the console messages with their
// arguments, stacks and source.
//
// Each panel draws itself into an element with data-stepcast-panel
// ("network" or "console") and data-source (the id of its JSON), wherever
// that element sits in the page. Everything recorded is text from the
// recorded page: it is only ever set as textContent or attribute values,
// never parsed as HTML.
//
// The panels live in the devtools panel beside the player, and use the
// report's `window.stepcast` (templates/report.js) once it is ready: rows
// carry data-at (ms after the recording started) and a .seek time, which
// the report marks as the player passes them and seeks to when clicked;
// the panels register their rows again whenever a filter or a sort
// changes which are shown.
(() => {
  const MASK = '[redacted]';
  const hasMedia = () => document.getElementById('media') !== null;

  // ── Filters in the address ──
  // Each panel keeps its filters in the address's query, as the report keeps
  // the pane in sight (templates/report.js), so a filtered view survives a
  // reload and can be shared: ?type=fetch&status=5xx&requests=cart,
  // ?level=error&messages=timeout.

  /** The query's value for `key`, or '' when it has none. */
  const param = (key) => new URLSearchParams(location.search).get(key) ?? '';

  // <url-state> (the same as in templates/report.js; extension/test/url-state.test.js)
  /**
   * Sets each key of `values` in the query, taking out the empty ones.
   * `dropHash` for a choice the reader made: a row the address pointed to
   * must not pull the view back to its pane on a reload.
   */
  function setParams(values, dropHash = false) {
    const query = new URLSearchParams(location.search);
    for (const [key, value] of Object.entries(values)) {
      if (value) query.set(key, value);
      else query.delete(key);
    }
    const search = query.toString();
    const hash = dropHash ? '' : location.hash;
    if (search === location.search.slice(1) && hash === location.hash) return;
    try {
      history.replaceState(history.state, '', `${location.pathname}${search ? `?${search}` : ''}${hash}`);
    } catch {
      // A page that may not change its address: the filters last until it is closed.
    }
  }
  // </url-state>

  // ── Small DOM helpers ──

  /** A count as the report's Rust side writes it: `2,000`. */
  const num = (n) => Number(n).toLocaleString('en-US');

  /** An element with a class, attributes and children (strings become text). */
  function el(tag, props, ...children) {
    const node = document.createElement(tag);
    for (const [key, value] of Object.entries(props ?? {})) {
      if (value === undefined || value === null || value === false) continue;
      if (key === 'class') node.className = value;
      else if (key === 'text') node.textContent = value;
      else if (key === 'style') node.setAttribute('style', value);
      else if (key.startsWith('on')) node.addEventListener(key.slice(2), value);
      else node.setAttribute(key, value === true ? '' : String(value));
    }
    for (const child of children.flat(Infinity)) {
      if (child === null || child === undefined || child === false) continue;
      node.append(child instanceof Node ? child : document.createTextNode(String(child)));
    }
    return node;
  }

  /** Text with every `[redacted]` in it marked, so a reader sees what was taken out. */
  function masked(text, cls) {
    const node = el('span', { class: cls });
    const parts = String(text).split(MASK);
    parts.forEach((part, i) => {
      if (i > 0) node.append(el('span', { class: 'dt-mask', title: 'Redacted by stepcast before it was saved', text: MASK }));
      if (part) node.append(part);
    });
    return node;
  }

  /** The frame on another site or the worker a row came from (`{type, label, origin}`), said in full: `service worker on https://a.test`. */
  function targetText(target) {
    if (!target) return '';
    return target.origin ? `${target.label} on ${target.origin}` : target.label;
  }

  /** A small tag naming the frame or worker a row came from; nothing for the tab's own document. */
  function targetTag(target) {
    if (!target) return null;
    return el('span', { class: 'dt-badge dt-target', 'data-target': target.type, title: `From a ${targetText(target)}`, text: target.label });
  }

  /** `12.4s` under a minute, then `1:05.3`, as the steps show it. */
  function clock(ms) {
    const tenths = Math.round(Math.max(0, ms) / 100);
    const minutes = Math.floor(tenths / 600);
    const secs = ((tenths % 600) / 10).toFixed(1);
    if (minutes === 0) return `${secs}s`;
    const hours = Math.floor(minutes / 60);
    const pad = secs.padStart(4, '0');
    return hours === 0 ? `${minutes}:${pad}` : `${hours}:${String(minutes % 60).padStart(2, '0')}:${pad}`;
  }

  function duration(ms) {
    if (ms === null || ms === undefined || !Number.isFinite(ms)) return '';
    if (ms < 1) return `${ms.toFixed(2)} ms`;
    if (Math.round(ms) < 1000) return `${Math.round(ms)} ms`;
    return `${(ms / 1000).toFixed(2)} s`;
  }

  function bytes(n) {
    if (n === null || n === undefined || !Number.isFinite(n) || n < 0) return '';
    if (n < 1000) return `${n} B`;
    if (n < 1000 * 1000) return `${(n / 1000).toFixed(1)} kB`;
    return `${(n / 1000 / 1000).toFixed(1)} MB`;
  }

  /**
   * A time that seeks the replay and the video, or plain text without them.
   * In a row with data-at, the report seeks on a .seek; elsewhere this does.
   */
  function timeButton(at, inRow = true) {
    if (!hasMedia()) return el('span', { class: 'dt-time num', text: clock(at) });
    return el('button', {
      type: 'button',
      class: `dt-time num ${inRow ? 'seek' : 'dt-seek'}`,
      'data-at': at,
      'aria-label': `Show the recording at ${clock(at)}`,
      title: 'Show this moment in the replay and the video',
      text: clock(at),
    });
  }

  document.addEventListener('click', (event) => {
    const seek = event.target.closest('.dt-seek');
    if (seek && seek.dataset.at !== undefined) {
      window.stepcast?.seek(Number(seek.dataset.at), { play: false });
    }
  });

  /**
   * Scrolls the page so a pane opened by a link is in sight: on a narrow
   * screen it is below the player, with its tabs above it.
   */
  function bringIntoView(paneBox) {
    const box = paneBox.getBoundingClientRect();
    if (box.top >= 0 && box.bottom <= window.innerHeight + 1) return;
    (paneBox.closest('.devtools') ?? paneBox).scrollIntoView({ block: 'start' });
  }

  /** Runs `fn` once the report's window.stepcast is there. */
  const whenReady = (fn) => {
    if (window.stepcast) fn(window.stepcast);
    else document.addEventListener('stepcast:ready', () => fn(window.stepcast), { once: true });
  };

  /**
   * A list that keeps only the rows in sight in the page, and OVERSCAN
   * either side: a session of thousands of requests or messages costs the
   * page the same few dozen rows. Each item is drawn by `build(item)` when it
   * comes into sight and taken out when it leaves; its place comes from the
   * heights of the items above it. With `measure`, rows are measured as they
   * show and as they change (an object or stack opened, the theme or zoom
   * changed: `item.h`, `estimate()` before), and the rows below move; without,
   * every row is as high as the first one, measured again when the zoom or
   * the box changes.
   *
   * The list scrolls with whatever box holds it (the pane beside the
   * player, or the page). `keep(item)` says a row is to be kept built while
   * out of sight, so what was opened in it stays open.
   */
  // <virtual-list> (extension/test/virtual-list.test.js)
  const OVERSCAN = 12;

  function virtualList({ build, estimate, measure = false, keep = () => false, active = () => null, covered: coveredBy = null }) {
    const space = el('div', { class: 'dt-vspace', role: 'rowgroup' });
    const current = el('div', { class: 'sync-current', hidden: true, 'aria-hidden': 'true' });
    const veil = el('div', { class: 'sync-veil', hidden: true, 'aria-hidden': 'true' });
    space.append(veil, current);
    let items = [];
    let index = new Map();
    let tops = new Float64Array(1);
    const shown = new Map();
    let scroller = null;
    let frame = 0;
    let fixed = 0;
    let marked = { at: -1, dim: false };
    let relayout = 0;
    let shift = 0;

    const heightOf = (item) => (measure ? (item.h ?? estimate()) : (fixed || estimate()));
    const layout = () => {
      tops = new Float64Array(items.length + 1);
      for (let i = 0; i < items.length; i += 1) tops[i + 1] = tops[i] + heightOf(items[i]);
      space.style.height = `${tops[items.length]}px`;
    };
    /** The index of the item at `y` in the list: the last whose top is at or above it. */
    const indexAt = (y) => {
      let low = 0;
      let high = items.length;
      while (low < high) {
        const middle = (low + high) >> 1;
        if (tops[middle] <= y) low = middle + 1;
        else high = middle;
      }
      return Math.max(0, low - 1);
    };
    const findScroller = () => {
      for (let e = space.parentElement; e && e !== document.body; e = e.parentElement) {
        const overflow = getComputedStyle(e).overflowY;
        if (overflow === 'auto' || overflow === 'scroll') return e;
      }
      return window;
    };
    /** The part of the list in sight, as [from, to] in its own coordinates. */
    const viewport = () => {
      const top = space.getBoundingClientRect().top;
      if (scroller === window) return [-top, window.innerHeight - top];
      const box = scroller.getBoundingClientRect();
      return [box.top - top, box.bottom - top];
    };
    const place = () => {
      for (const [item, node] of shown) node.style.transform = `translateY(${tops[index.get(item)]}px)`;
      mark(marked.at, marked.dim);
    };
    const sizes = measure ? new ResizeObserver((records) => {
      const [from] = viewport();
      const firstInSight = indexAt(from);
      let moved = false;
      let above = 0;
      for (const record of records) {
        const node = record.target;
        const item = node.item;
        const height = node.offsetHeight;
        if (!item || !height || item.h === height || !node.isConnected) continue;
        const was = heightOf(item);
        item.h = height;
        moved = true;
        // A row above those in sight grew or shrank: what is in sight stays put.
        if ((index.get(item) ?? Infinity) < firstInSight) above += height - was;
      }
      if (!moved) return;
      // The new heights move the rows and the list's own height at the next
      // frame, not in this callback: changing a size an observer watches
      // here is a ResizeObserver loop.
      shift += above;
      relayout ||= requestAnimationFrame(() => {
        relayout = 0;
        layout();
        place();
        if (shift && scroller) {
          if (scroller === window) window.scrollBy(0, shift);
          else scroller.scrollTop += shift;
        }
        shift = 0;
        render();
      });
    }) : null;
    const drop = (item, node) => {
      sizes?.unobserve(node);
      node.remove();
      shown.delete(item);
      if (!keep(item)) item.node = null;
    };
    /** Every row is as high as the first one, in this theme and zoom: measured once the list shows. */
    const ensureFixed = () => {
      if (measure || fixed || !items.length || space.offsetParent === null) return;
      const sample = build(items[0]);
      sample.style.visibility = 'hidden';
      space.append(sample);
      fixed = sample.offsetHeight || estimate();
      sample.remove();
      layout();
      place();
    };
    const render = () => {
      frame = 0;
      if (printing || !space.isConnected || space.offsetParent === null) return;
      scroller ??= findScroller();
      ensureFixed();
      // Rows that come into sight are measured here, at once, and the list
      // laid out again before anything is painted, so they never overlap;
      // a few passes, as what is in sight changes with their heights.
      for (let pass = 0; pass < 4 && draw(); pass += 1) {
        layout();
        place();
        if (shift && scroller) {
          if (scroller === window) window.scrollBy(0, shift);
          else scroller.scrollTop += shift;
        }
        shift = 0;
      }
    };
    /** Draws the rows in sight; true when some came in with a height other than the one guessed. */
    const draw = () => {
      const [from, to] = viewport();
      const fresh = [];
      const first = Math.max(0, indexAt(from) - OVERSCAN);
      const last = Math.min(items.length - 1, indexAt(to) + OVERSCAN);
      const wanted = new Set();
      for (let i = first; i <= last; i += 1) {
        const item = items[i];
        wanted.add(item);
        let node = shown.get(item);
        if (!node) {
          node = item.node ?? build(item);
          node.item = item;
          if (!item.node) {
            // The grid moves between rows; what is in a row is reached by the pointer.
            for (const control of node.querySelectorAll('button, a, input, select, summary')) control.tabIndex = -1;
          }
          item.node = node;
          // In index order, for what reads the page in order.
          let after = null;
          for (const [other, otherNode] of shown) {
            const j = index.get(other);
            if (j > i && (after === null || j < index.get(after.item))) after = otherNode;
          }
          space.insertBefore(node, after);
          shown.set(item, node);
          sizes?.observe(node);
          fresh.push(node);
        }
        node.style.transform = `translateY(${tops[i]}px)`;
        node.setAttribute('aria-rowindex', String(i + 2));
      }
      let moved = false;
      if (measure) {
        const firstInSight = indexAt(from);
        for (const node of fresh) {
          const height = node.offsetHeight;
          const item = node.item;
          if (!height || item.h === height) continue;
          const was = heightOf(item);
          item.h = height;
          moved = true;
          // A row above those in sight: what is in sight stays put.
          if (index.get(item) < firstInSight) shift += height - was;
        }
      }
      for (const [item, node] of shown) {
        // A row with focus stays until focus leaves it.
        if (!wanted.has(item) && !node.contains(document.activeElement)) drop(item, node);
      }
      // One row is in the tab order: the one chosen, or else the first in sight.
      const chosen = active();
      const tabbable = chosen && shown.has(chosen) ? chosen : items[Math.min(items.length - 1, indexAt(from))];
      for (const [item, node] of shown) node.tabIndex = item === tabbable ? 0 : -1;
      return moved;
    };
    const schedule = () => {
      frame ||= requestAnimationFrame(render);
    };
    // Printing: every row, in the page's flow (panels.css), so a print shows
    // the whole list whatever box holds it on screen; back after.
    let printing = false;
    const printAll = (on) => {
      if (on === printing) return;
      printing = on;
      space.classList.toggle('printing', on);
      if (on) {
        for (const item of items) {
          let node = shown.get(item);
          if (!node) {
            node = item.node ?? build(item);
            node.item = item;
            item.node = node;
            shown.set(item, node);
          }
          space.append(node);
        }
        return;
      }
      if (space.offsetParent === null) {
        for (const [item, node] of shown) if (!node.contains(document.activeElement)) drop(item, node);
      } else {
        render();
      }
    };
    window.addEventListener('beforeprint', () => printAll(true));
    window.addEventListener('afterprint', () => printAll(false));
    window.matchMedia?.('print').addEventListener?.('change', (event) => printAll(event.matches));
    // The box the scroll listener is on, apart from `scroller`, which render
    // may have found first: a list shown from the start still listens.
    let listened = null;
    const listen = () => {
      scroller = findScroller();
      if (listened === scroller) return;
      listened?.removeEventListener('scroll', schedule);
      scroller.addEventListener('scroll', schedule, { passive: true });
      listened = scroller;
    };
    // Showing the pane, a narrower box, a new zoom: the scroller and the row height may have changed.
    new ResizeObserver(() => {
      listen();
      fixed = 0;
      schedule();
    }).observe(space);

    /** Puts the playback highlight on row `at` (-1 for none), and the veil below it when `dim`. */
    function mark(at, dim) {
      marked = { at, dim };
      const has = at >= 0 && at < items.length;
      current.hidden = !has;
      if (has) {
        current.style.transform = `translateY(${tops[at]}px)`;
        current.style.height = `${tops[at + 1] - tops[at]}px`;
      }
      veil.hidden = !dim;
      if (dim) {
        const top = has ? tops[at + 1] : 0;
        veil.style.transform = `translateY(${top}px)`;
        veil.style.height = `${Math.max(0, tops[items.length] - top)}px`;
      }
    }

    return {
      element: space,
      /** Shows `list` in place of the items shown. */
      setItems(list) {
        items = list;
        index = new Map(list.map((item, i) => [item, i]));
        space.closest('[role="grid"]')?.setAttribute('aria-rowcount', String(list.length + 1));
        layout();
        for (const [item, node] of shown) if (!index.has(item)) drop(item, node);
        place();
        render();
      },
      items: () => items,
      indexOf: (item) => index.get(item) ?? -1,
      /** The row of `item`, when it is in the page. */
      nodeOf: (item) => shown.get(item) ?? null,
      /** Draws what is in sight now, rather than at the next frame. */
      render,
      mark,
      /** Whether row `i` is wholly in sight. */
      inSight(i) {
        if (i < 0 || i >= items.length || space.offsetParent === null) return false;
        scroller ??= findScroller();
        ensureFixed();
        const [from, to] = viewport();
        return tops[i] >= from && tops[i + 1] <= to;
      },
      /**
       * Scrolls row `i` into sight: `nearest` moves it just in, `third` puts
       * it a third of the way down (as playback follows), `center` in the
       * middle. `smooth` for a short way only.
       */
      scrollToIndex(i, align = 'nearest', smooth = false) {
        if (i < 0 || i >= items.length || space.offsetParent === null) return;
        listen();
        ensureFixed();
        // Rows drawn on the way are measured, which can move row `i`: aim
        // again until it stays (a jump, not a smooth scroll, only).
        for (let pass = 0; pass < 4; pass += 1) {
          const [from, to] = viewport();
          const height = to - from;
          // Sticky bars above the list cover its top part: as high as the
          // list says they are, or a guess.
          const covered = Math.min(height / 2, coveredBy ? coveredBy() : Math.min(height / 3, 80));
          if (align === 'nearest' && tops[i] >= from + covered && tops[i + 1] <= to) return;
          let target;
          if (align === 'nearest') target = tops[i] < from + covered ? tops[i] - covered : tops[i + 1] - height;
          else if (align === 'third') target = tops[i] - height / 3;
          else target = tops[i] - height / 2 + (tops[i + 1] - tops[i]) / 2;
          const delta = target - from;
          if (Math.abs(delta) < 1) return;
          const behavior = smooth && Math.abs(delta) <= height ? 'smooth' : 'auto';
          (scroller === window ? window : scroller).scrollBy({ top: delta, behavior });
          if (behavior !== 'auto') return;
          render();
        }
      },
    };
  }
  // </virtual-list>

  /**
   * Playback for a virtual list: the report's highlight and veil, and the
   * list following the playhead, drawn by the list itself, since rows out
   * of sight have no element for the report to mark. `inTime()` says whether
   * the list is in time order (sorted otherwise, nothing is marked);
   * `atOf(item)` is an item's time. Once the reader scrolls the box,
   * following stops until they act on the player again (play, seek, a
   * step's time), so the list never jumps away from what they are reading.
   */
  // <follow-playback> (extension/test/follow-playback.test.js)
  /** What the lists following playback do when the reader acts on the player. */
  const playerActs = new Set();
  /** A press on the player or a time that seeks it, or a player key outside the lists and fields. */
  const actsOnPlayer = (event) => {
    const target = event.target;
    if (!target?.closest) return false;
    // A step in the Steps pane plays the replay from it (report.js).
    if (event.type === 'pointerdown') return Boolean(target.closest('.media, .seek, .dt-seek, .timeline li[data-at]'));
    if (target.closest('.media')) return true;
    if (target.closest('input, textarea, select, [contenteditable="true"], .devtools')) return false;
    return ['.', ',', 'k', 'j', 'l', 'ArrowLeft', 'ArrowRight'].includes(event.key);
  };
  for (const type of ['pointerdown', 'keydown']) {
    document.addEventListener(type, (event) => {
      if (actsOnPlayer(event)) for (const act of playerActs) act();
    }, { capture: true, passive: true });
  }
  function followPlayback(section, list, atOf, inTime) {
    const CHECK_MS = 250;
    let detached = false;
    let followedAt = -Infinity;
    let firstAt = null;
    let engaged = false;
    let last = -1;
    let times = [];
    let timesOf = null;
    // The reader takes over: scrolling, a press in the list (a row, an
    // object opened), or keys that move through it. A row's time seeks the
    // player instead, and the filters change what is listed, not where.
    const reader = (event) => {
      if (event.type === 'pointerdown' && event.target.closest('.seek, .dt-seek, .dt-toolbar')) return;
      if (event.type === 'keydown') {
        const fromRow = ['ArrowUp', 'ArrowDown', 'Enter'].includes(event.key) && event.target.closest('[role="row"]');
        if (!fromRow && !['PageUp', 'PageDown', 'Home', 'End', ' '].includes(event.key)) return;
      }
      detached = true;
    };
    // Acting on the player again (playing, seeking, a step, a row's time)
    // brings following back: told by the press itself, not guessed from
    // how the time moved.
    playerActs.add(() => {
      detached = false;
    });
    for (const type of ['wheel', 'touchmove', 'pointerdown', 'keydown']) section.addEventListener(type, reader, { passive: true });
    const update = (at, playing) => {
      if (!Number.isFinite(at)) return;
      if (firstAt === null) firstAt = at;
      if (playing || at !== firstAt) engaged = true;
      if (!inTime()) {
        list.mark(-1, false);
        last = -1;
        return;
      }
      const items = list.items();
      if (timesOf !== items) {
        timesOf = items;
        times = items.map(atOf);
      }
      let low = 0;
      let high = times.length;
      while (low < high) {
        const middle = (low + high) >> 1;
        if (times[middle] <= at + 0.5) low = middle + 1;
        else high = middle;
      }
      const index = low - 1;
      list.mark(index, engaged);
      const now = performance.now();
      const changed = index !== last;
      last = index;
      if (section.hidden || index < 0 || detached) return;
      if ((changed || (playing && now - followedAt > CHECK_MS)) && !list.inSight(index)) {
        followedAt = now;
        list.scrollToIndex(index, 'third', !matchMedia('(prefers-reduced-motion: reduce)').matches);
        // Rows measured on the way may have moved it: look again after they
        // were (sizes are read after a frame's layout), until it is in sight.
        let tries = 8;
        const settle = () => {
          if (last !== index || detached) return;
          if (!list.inSight(index)) list.scrollToIndex(index, 'third', false);
          if ((tries -= 1) > 0) setTimeout(settle, 40);
        };
        setTimeout(settle, 40);
      }
    };
    whenReady((stepcast) => {
      stepcast.onTime(update);
      const at = stepcast.now();
      if (at !== null) update(at, false);
    });
    return { refresh: () => update(window.stepcast?.now() ?? NaN, false) };
  }
  // </follow-playback>

  /** `fn` run once typing pauses, on a list long enough for a filter to be felt. */
  function debounced(fn, size) {
    if (size < 500) return fn;
    let timer = null;
    return () => {
      clearTimeout(timer);
      timer = setTimeout(fn, 120);
    };
  }

  // <curl> (extension/test/panels-curl.test.js runs this part on its own)
  /**
   * Characters that make a value need $'…': control characters and line
   * separators (pasted raw they act before the shell reads the line), and
   * ' and ! (a quote to escape, and history expansion, which interactive
   * bash also does inside $'…'), and half a surrogate pair (no character:
   * it is written as U+FFFD, as a browser shows it).
   */
  const NEEDS_ESCAPES = /[\u0000-\u001f\u007f-\u009f\u2028\u2029'!\ud800-\udfff]/u;
  /** Characters written as themselves inside $'…'; every other byte is \xHH. */
  const PLAIN = /[A-Za-z0-9 ,./:=_@%+-]/;

  /** The bytes of `char` (one code point) in UTF-8; half a surrogate pair is U+FFFD. */
  function utf8(char) {
    let code = char.codePointAt(0);
    if (code >= 0xd800 && code <= 0xdfff) code = 0xfffd;
    if (code < 0x80) return [code];
    if (code < 0x800) return [0xc0 | (code >> 6), 0x80 | (code & 0x3f)];
    if (code < 0x10000) return [0xe0 | (code >> 12), 0x80 | ((code >> 6) & 0x3f), 0x80 | (code & 0x3f)];
    return [0xf0 | (code >> 18), 0x80 | ((code >> 12) & 0x3f), 0x80 | ((code >> 6) & 0x3f), 0x80 | (code & 0x3f)];
  }

  /**
   * `text` as one POSIX shell word. Text without a control character, a
   * quote or a ! is single-quoted, where nothing is expanded. Other text is
   * written as $'…' in which every character outside a small safe set is
   * the \xHH escapes of its UTF-8 bytes, so no quote, !, `, $, \ or control
   * character is ever in the command itself: pasted into an interactive
   * bash 3.2 or zsh, or run, it gives back exactly the value. (bash 3.2,
   * which macOS has, knows no \u.) A NUL ends a shell word, so the value
   * stops there when run.
   */
  function shellQuote(text) {
    const value = String(text);
    if (!NEEDS_ESCAPES.test(value)) return `'${value}'`;
    let escaped = '';
    for (const char of value) {
      escaped += PLAIN.test(char) ? char : utf8(char).map((byte) => `\\x${byte.toString(16).padStart(2, '0')}`).join('');
    }
    return `$'${escaped}'`;
  }

  /**
   * A cURL command for a HAR entry. Every part the page chose (method, URL,
   * headers, body) is quoted: a page can send a method like GET`id`, or a
   * header holding control characters.
   */
  function curlCommand(entry) {
    const { method, url, headers, postData } = entry.request;
    const lines = [`curl ${shellQuote(url)}`];
    if (method === 'HEAD') lines.push('--head');
    else if (method !== 'GET' || postData?.text) lines.push(`-X ${shellQuote(method)}`);
    let compressed = false;
    for (const h of headers) {
      // HTTP/2 pseudo-headers and what curl works out itself.
      if (h.name.startsWith(':') || /^(content-length|host|connection)$/i.test(h.name)) continue;
      if (/^accept-encoding$/i.test(h.name)) compressed = true;
      lines.push(`-H ${shellQuote(`${h.name}: ${h.value}`)}`);
    }
    if (postData?.text !== undefined) lines.push(`--data-raw ${shellQuote(postData.text)}`);
    // The response came compressed; curl then decompresses it, as the browser did.
    if (compressed) lines.push('--compressed');
    return lines.join(' \\\n  ');
  }
  // </curl>

  // ── Copying ──

  const status = el('div', { class: 'dt-toast', role: 'status', 'aria-live': 'polite' });
  let statusTimer = null;
  function say(text) {
    if (!status.isConnected) document.body.append(status);
    status.textContent = text;
    status.classList.add('shown');
    clearTimeout(statusTimer);
    statusTimer = setTimeout(() => status.classList.remove('shown'), 4000);
  }

  async function copy(text, done) {
    let note = text.includes(MASK) ? ' Redacted values stay [redacted]: put real ones in before using it.' : '';
    if (text.includes('\\x00')) note += ' A NUL byte cannot be passed through a shell, so a value holding one stops there.';
    try {
      await navigator.clipboard.writeText(text);
    } catch {
      // A file:// page may not have the clipboard API: the old way.
      const area = el('textarea', { class: 'visually-hidden' });
      area.value = text;
      document.body.append(area);
      area.select();
      const ok = document.execCommand('copy');
      area.remove();
      if (!ok) {
        say('Could not copy: the browser refused.');
        return;
      }
    }
    say(`${done}.${note}`);
  }

  function icon(name) {
    return el('span', { class: `icon i-${name}`, 'aria-hidden': 'true' });
  }

  /** A small icon button, its label as its name and tooltip. */
  function iconButton(name, label, onclick) {
    return el('button', {
      type: 'button',
      class: 'button ghost sm icon-only',
      'aria-label': label,
      title: label,
      onclick: (event) => {
        event.stopPropagation();
        onclick();
      },
    }, icon(name));
  }

  function copyButton(label, text, done, cls = 'button sm') {
    return el('button', {
      type: 'button',
      class: cls,
      'aria-label': label ? null : 'Copy',
      title: label ? null : 'Copy',
      onclick: (event) => {
        event.stopPropagation();
        copy(typeof text === 'function' ? text() : text, done ?? 'Copied');
      },
    }, icon('copy'), label);
  }

  // ── Values: JSON trees and console objects ──

  /** A collapsible node: a toggle line and children drawn the first time it opens. */
  function expandable(summary, children, open) {
    const node = el('div', { class: 'dt-node' });
    const toggle = el('button', { type: 'button', class: 'dt-twisty', 'aria-expanded': 'false' }, summary);
    const body = el('div', { class: 'dt-children', hidden: true });
    let drawn = false;
    const set = (expanded) => {
      if (expanded && !drawn) {
        body.append(...children());
        drawn = true;
      }
      body.hidden = !expanded;
      toggle.setAttribute('aria-expanded', String(expanded));
    };
    toggle.addEventListener('click', (event) => {
      event.stopPropagation();
      const expanded = toggle.getAttribute('aria-expanded') !== 'true';
      set(expanded);
      // Alt-click opens or closes everything inside, as in DevTools.
      if (event.altKey) {
        for (const inner of body.querySelectorAll('.dt-twisty')) {
          if ((inner.getAttribute('aria-expanded') === 'true') !== expanded) inner.click();
        }
      }
    });
    node.append(toggle, body);
    node.setOpen = set;
    if (open) set(true);
    return node;
  }

  const JSON_ITEMS = 200;

  /** A JSON value as a tree, open `openDepth` levels deep. */
  function jsonTree(value, key, openDepth, depth = 0) {
    const label = key === undefined ? [] : [el('span', { class: 'dt-key', text: key }), ': '];
    if (value === null || typeof value !== 'object') {
      return el('div', { class: 'dt-leaf' }, label, jsonLeaf(value));
    }
    const isArray = Array.isArray(value);
    const keys = isArray ? value.map((_, i) => i) : Object.keys(value);
    const summary = jsonSummary(value);
    return expandable([...label, el('span', { class: 'dt-summary', text: summary })], () => {
      const items = [];
      const draw = (from) => {
        const out = [];
        for (const k of keys.slice(from, from + JSON_ITEMS)) out.push(jsonTree(value[k], String(k), openDepth, depth + 1));
        if (keys.length > from + JSON_ITEMS) {
          const more = el('button', { type: 'button', class: 'dt-more', text: `Show ${Math.min(JSON_ITEMS, keys.length - from - JSON_ITEMS)} more of ${keys.length - from - JSON_ITEMS}` });
          more.addEventListener('click', (event) => {
            event.stopPropagation();
            more.replaceWith(...draw(from + JSON_ITEMS));
          });
          out.push(more);
        }
        return out;
      };
      items.push(...draw(0));
      return items;
    }, depth < openDepth);
  }

  /** A JSON value on one line as DevTools previews it: `{id: 3, name: "x", …}`, `(3) [1, 2, {…}]`. */
  function jsonSummary(value, room = 100) {
    const short = (v) => {
      if (v === null) return 'null';
      if (Array.isArray(v)) return v.length ? '[…]' : '[]';
      if (typeof v === 'object') return Object.keys(v).length ? '{…}' : '{}';
      if (typeof v === 'string') return `"${v.length > 30 ? `${v.slice(0, 30)}…` : v}"`;
      return String(v);
    };
    const isArray = Array.isArray(value);
    const keys = isArray ? value.map((_, i) => i) : Object.keys(value);
    const parts = [];
    let used = 0;
    for (const key of keys) {
      const part = isArray ? short(value[key]) : `${key}: ${short(value[key])}`;
      if (used + part.length > room && parts.length) {
        parts.push('…');
        break;
      }
      parts.push(part);
      used += part.length + 2;
    }
    return isArray ? `(${keys.length}) [${parts.join(', ')}]` : `{${parts.join(', ')}}`;
  }

  function jsonLeaf(value) {
    if (typeof value === 'string') return el('span', { class: 'dt-string' }, '"', masked(value), '"');
    if (typeof value === 'number') return el('span', { class: 'dt-number', text: String(value) });
    if (typeof value === 'boolean') return el('span', { class: 'dt-boolean', text: String(value) });
    return el('span', { class: 'dt-null', text: 'null' });
  }

  /** A `Runtime.RemoteObject`'s value as DevTools writes it on one line. */
  function remoteText(arg) {
    if (!arg || typeof arg !== 'object') return '';
    if (typeof arg.value === 'string') return arg.value;
    if (arg.value !== undefined && arg.value !== null) return String(arg.value);
    if (arg.unserializableValue) return arg.unserializableValue;
    if (arg.type === 'undefined') return 'undefined';
    if (arg.subtype === 'null') return 'null';
    if (arg.preview && (arg.subtype === undefined || arg.subtype === 'array')) return previewText(arg.preview);
    return arg.description ?? arg.type ?? '';
  }

  function previewText(preview) {
    const props = preview.properties ?? [];
    const array = preview.subtype === 'array';
    const parts = props.slice(0, 5).map((p) => {
      const value = p.type === 'string' ? `'${p.value ?? ''}'` : (p.value ?? (p.valuePreview ? previewText(p.valuePreview) : ''));
      return array ? value : `${p.name}: ${value}`;
    });
    for (const entry of (preview.entries ?? []).slice(0, 5)) {
      parts.push(`${entry.key ? previewText(entry.key) + ' => ' : ''}${entry.value ? previewText(entry.value) : ''}`);
    }
    if (preview.overflow || props.length > 5) parts.push('…');
    if (props.length === 0 && !(preview.entries?.length) && preview.description && preview.type !== 'object') return preview.description;
    return array ? `[${parts.join(', ')}]` : `{${parts.join(', ')}}`;
  }

  /** One value inside a preview: a property, or a Map or Set entry's side. */
  function previewValue(p) {
    if (p.valuePreview) return previewNode(p.valuePreview, p.value);
    return primitive(p.type, p.subtype, p.value ?? '');
  }

  function primitive(type, subtype, text) {
    const cls = { string: 'dt-string', number: 'dt-number', bigint: 'dt-number', boolean: 'dt-boolean', undefined: 'dt-null', symbol: 'dt-string', function: 'dt-fn' }[type]
      ?? (subtype === 'null' ? 'dt-null' : 'dt-object');
    return type === 'string' ? el('span', { class: cls }, "'", masked(text), "'") : el('span', { class: cls }, masked(text));
  }

  /** An object preview, expandable to its properties as recorded. */
  function previewNode(preview, description) {
    const props = preview.properties ?? [];
    const entries = preview.entries ?? [];
    const label = description && description !== 'Object' && preview.subtype !== 'array' ? `${description} ` : preview.subtype === 'array' ? `${description ?? 'Array'} ` : '';
    return expandable([el('span', { class: 'dt-summary' }, label, masked(previewText(preview)))], () => {
      const items = props.map((p) => el('div', { class: 'dt-leaf' }, el('span', { class: 'dt-key', text: p.name }), ': ', previewValue(p)));
      for (const entry of entries) {
        items.push(el('div', { class: 'dt-leaf' }, entry.key ? previewNode(entry.key, entry.key.description) : '', entry.key ? ' => ' : '', entry.value ? previewNode(entry.value, entry.value.description) : ''));
      }
      if (preview.overflow) items.push(el('div', { class: 'dt-leaf dt-note', text: 'More properties were not recorded.' }));
      if (items.length === 0) items.push(el('div', { class: 'dt-leaf dt-note', text: 'No properties were recorded.' }));
      return items;
    }, false);
  }

  /** A console argument as DevTools shows it: text, a value, or an object to expand. */
  function remoteNode(arg, top) {
    if (!arg || typeof arg !== 'object') return el('span');
    if (arg.type === 'string') return top ? masked(arg.value ?? '') : primitive('string', null, arg.value ?? '');
    if (arg.type !== 'object' || arg.subtype === 'null') return primitive(arg.type, arg.subtype, remoteText(arg));
    if (arg.subtype === 'error') return masked(arg.description ?? 'Error', 'dt-error-text');
    if (arg.preview && (arg.preview.properties?.length || arg.preview.entries?.length || arg.preview.overflow)) return previewNode(arg.preview, arg.description);
    return primitive('object', arg.subtype, arg.description ?? arg.className ?? 'Object');
  }

  /** Styles `%c` may set: how text looks, never where anything loads from. */
  const SAFE_STYLES = new Set(['color', 'background', 'background-color', 'font-weight', 'font-style', 'text-decoration', 'font-size', 'padding', 'border-radius', 'border', 'margin']);
  function safeStyle(css) {
    return String(css).split(';').map((rule) => rule.trim()).filter((rule) => {
      const [name, ...rest] = rule.split(':');
      const value = rest.join(':');
      return SAFE_STYLES.has(name?.trim().toLowerCase()) && !/url\s*\(|expression|@import|\\/i.test(value);
    }).join('; ');
  }

  /** The arguments of a console call with its format specifiers applied. */
  function formatArgs(args) {
    const out = el('span', { class: 'dt-args' });
    let target = out;
    let rest = args;
    if (args[0]?.type === 'string' && /%[sdifoOc%]/.test(args[0].value ?? '')) {
      const format = args[0].value;
      rest = args.slice(1);
      let text = '';
      const flush = () => {
        if (text) target.append(masked(text));
        text = '';
      };
      for (let i = 0; i < format.length; i++) {
        const c = format[i];
        const spec = format[i + 1];
        if (c !== '%' || spec === undefined) {
          text += c;
          continue;
        }
        if (spec === '%') {
          text += '%';
          i++;
          continue;
        }
        if (!'sdifoOc'.includes(spec)) {
          text += c;
          continue;
        }
        if (rest.length === 0) {
          // DevTools leaves the specifier as typed.
          text += c + spec;
          i++;
          continue;
        }
        const arg = rest.shift();
        i++;
        if (spec === 's') text += remoteText(arg);
        else if (spec === 'd' || spec === 'i') text += String(Math.trunc(Number(arg.value ?? arg.unserializableValue ?? NaN)) + 0);
        else if (spec === 'f') text += String(Number(arg.value ?? arg.unserializableValue ?? NaN));
        else if (spec === 'c') {
          flush();
          target = el('span', { style: safeStyle(remoteText(arg)) });
          out.append(target);
        } else {
          flush();
          target.append(remoteNode(arg, false));
        }
      }
      flush();
    }
    for (const arg of rest) {
      if (out.childNodes.length) out.append(' ');
      out.append(remoteNode(arg, true));
    }
    return out;
  }

  // ── URLs ──

  function parseUrl(url) {
    try {
      return new URL(url);
    } catch {
      return null;
    }
  }

  /** The site a host belongs to (`a.example.co.uk` → `example.co.uk`), for "page's domains only". */
  function site(host) {
    if (!host || /^[\d.]+$/.test(host) || host.includes(':') || !host.includes('.')) return host;
    const labels = host.split('.');
    const two = labels.slice(-2);
    const second = ['co', 'com', 'net', 'org', 'gov', 'ac', 'edu', 'ne', 'or', 'go'];
    if (labels.length > 2 && two[1].length === 2 && second.includes(two[0])) return labels.slice(-3).join('.');
    return two.join('.');
  }

  function decode(text) {
    try {
      return decodeURIComponent(text.replace(/\+/g, ' '));
    } catch {
      return text;
    }
  }

  function headerValue(headers, name) {
    const found = (headers ?? []).find((h) => h.name.toLowerCase() === name);
    return found ? found.value : '';
  }

  // ── Body views ──

  function parseJson(text) {
    const trimmed = text.trim();
    if (!/^[[{]/.test(trimmed)) return undefined;
    try {
      return JSON.parse(trimmed);
    } catch {
      return undefined;
    }
  }

  /** `multipart/form-data` parts as [name, value] pairs, files by their names. */
  function multipartPairs(text, type) {
    const boundary = /boundary="?([^";]+)"?/i.exec(type)?.[1] ?? /^--([^\r\n]+)/.exec(text)?.[1];
    if (!boundary) return null;
    const pairs = [];
    for (const part of text.split(`--${boundary}`)) {
      const split = part.search(/\r?\n\r?\n/);
      if (split < 0) continue;
      const head = part.slice(0, split);
      const name = /name="([^"]*)"/i.exec(head)?.[1];
      if (name === undefined) continue;
      const file = /filename="([^"]*)"/i.exec(head)?.[1];
      const value = part.slice(split).replace(/^\r?\n\r?\n/, '').replace(/\r?\n$/, '');
      pairs.push([name, file !== undefined ? `(file: ${file || 'unnamed'})` : value]);
    }
    return pairs;
  }

  function pairTable(pairs, caption) {
    return el('table', { class: 'dt-kv' },
      el('caption', { class: 'visually-hidden', text: caption }),
      el('tbody', {}, pairs.map(([name, value]) => el('tr', {}, el('th', { scope: 'row' }, masked(name)), el('td', {}, masked(value))))));
  }

  /** Text with matches of `query` marked; returns the node and how many it found. */
  function highlighted(text, query) {
    const node = el('pre', { class: 'dt-pre' });
    if (!query) {
      node.append(masked(text));
      return [node, 0];
    }
    const lower = text.toLowerCase();
    const q = query.toLowerCase();
    let at = 0;
    let found = 0;
    while (true) {
      const next = lower.indexOf(q, at);
      if (next < 0 || found > 5000) break;
      node.append(masked(text.slice(at, next)), el('mark', { text: text.slice(next, next + q.length) }));
      at = next + q.length;
      found++;
    }
    node.append(masked(text.slice(at)));
    return [node, found];
  }

  /**
   * A body as a tree (JSON), a table (forms) or text, with a switch to the
   * raw text and a search inside it.
   */
  function bodyView(text, type, { searchable } = {}) {
    const json = parseJson(text);
    const lowerType = (type ?? '').toLowerCase();
    let pairs = null;
    if (json === undefined) {
      if (lowerType.includes('x-www-form-urlencoded') || (/^[^\s=&]+=[^\s]*$/.test(text.trim()) && !lowerType.includes('json'))) {
        pairs = text.trim().split('&').filter(Boolean).map((pair) => {
          const at = pair.indexOf('=');
          return at < 0 ? [decode(pair), ''] : [decode(pair.slice(0, at)), decode(pair.slice(at + 1))];
        });
      } else if (lowerType.includes('multipart/form-data') || /^--\S+\r?\n/.test(text)) {
        pairs = multipartPairs(text, type);
      }
    }
    const pretty = json !== undefined || (pairs && pairs.length > 0);
    const box = el('div', { class: 'dt-body' });
    const view = el('div', { class: 'dt-body-view' });
    let mode = pretty ? 'pretty' : 'raw';
    let query = '';
    const count = el('span', { class: 'dt-muted num' });
    const draw = () => {
      view.replaceChildren();
      count.textContent = '';
      if (mode === 'pretty' && !query) {
        if (json !== undefined) view.append(el('div', { class: 'dt-tree' }, jsonTree(json, undefined, 2)));
        else view.append(pairTable(pairs, 'Form fields'));
        return;
      }
      let shown = text;
      if (mode === 'pretty' && json !== undefined) shown = JSON.stringify(json, null, 2);
      const [node, found] = highlighted(shown, query);
      view.append(node);
      if (query) {
        count.textContent = found === 0 ? 'No matches' : `${found} ${found === 1 ? 'match' : 'matches'}`;
        view.querySelector('mark')?.scrollIntoView({ block: 'nearest' });
      }
    };
    const bar = el('div', { class: 'dt-body-bar' });
    if (pretty) {
      const toggle = el('button', { type: 'button', class: 'button sm', 'aria-pressed': 'false', text: 'View raw' });
      toggle.addEventListener('click', () => {
        mode = mode === 'pretty' ? 'raw' : 'pretty';
        toggle.textContent = mode === 'pretty' ? 'View raw' : json !== undefined ? 'View tree' : 'View table';
        toggle.setAttribute('aria-pressed', String(mode === 'raw'));
        draw();
      });
      bar.append(toggle);
      if (json !== undefined) {
        const all = el('button', { type: 'button', class: 'button sm ghost', text: 'Expand all' });
        all.addEventListener('click', () => {
          if (mode !== 'pretty' || query) return;
          // Opening draws children, which may have more to open: go until none is left.
          for (let pass = 0; pass < 12; pass++) {
            const closed = Array.from(view.querySelectorAll('.dt-twisty[aria-expanded="false"]'));
            if (closed.length === 0) break;
            closed.forEach((t) => t.click());
          }
        });
        const none = el('button', { type: 'button', class: 'button sm ghost', text: 'Collapse all' });
        none.addEventListener('click', () => {
          view.querySelectorAll('.dt-twisty[aria-expanded="true"]').forEach((t) => t.click());
        });
        bar.append(all, none);
      }
    }
    if (searchable) {
      const search = el('input', { type: 'search', class: 'input dt-input dt-input-sm', placeholder: 'Find in body', 'aria-label': 'Find in body' });
      search.addEventListener('input', () => {
        query = search.value;
        draw();
      });
      bar.append(search, count);
    }
    if (bar.childNodes.length) box.append(bar);
    box.append(view);
    draw();
    return box;
  }

  // ── Network ──

  const TYPES = [
    ['all', 'All'], ['fetch', 'Fetch/XHR'], ['ws', 'WS'], ['js', 'JS'], ['css', 'CSS'], ['img', 'Img'],
    ['media', 'Media'], ['font', 'Font'], ['doc', 'Doc'], ['other', 'Other'],
  ];
  // <ws-messages> (extension/test/ws-messages.test.js)
  const WS_DIRECTIONS = [['all', 'All'], ['send', 'Sent'], ['receive', 'Received']];
  /** The height of a message's row, in px (.dt-ws-row in panels.css). */
  const WS_ROW = 27;

  /** `12.345s` under a minute, then `1:05.300`: a message's time to the millisecond. */
  function preciseClock(ms) {
    const total = Math.round(Math.max(0, ms));
    const minutes = Math.floor(total / 60000);
    const secs = ((total % 60000) / 1000).toFixed(3);
    if (minutes === 0) return `${secs}s`;
    const hours = Math.floor(minutes / 60);
    const pad = secs.padStart(6, '0');
    return hours === 0 ? `${minutes}:${pad}` : `${hours}:${String(minutes % 60).padStart(2, '0')}:${pad}`;
  }

  /** A Socket.IO packet's head (`42`, `40/chat,`) and its JSON, or null for other text. */
  function socketIoParts(data) {
    const match = /^(\d{1,10}(?:\/[\w./-]*,)?\d*)([[{][\s\S]*)$/.exec(data);
    return match ? [match[1], match[2]] : null;
  }
  const WS_KIND_NAMES = { send: 'Sent', receive: 'Received', error: 'Error' };

  /**
   * A socket's messages from its HAR entry (`_webSocketMessages`, times in
   * seconds since the epoch) and its frame errors from its row (`ws`), in
   * time order: {kind, at (ms after the recording started), opcode, size,
   * data (null when not recorded), cut, preview (one line)}.
   */
  function socketMessages(har, ws) {
    const out = (har ?? []).map((m) => {
      const binary = m.opcode !== 1;
      const data = binary || m._omitted ? null : String(m.data ?? '');
      return {
        kind: m.type === 'send' ? 'send' : 'receive',
        at: Math.max(0, Math.round(m.time * 1000 - ws.t0)),
        opcode: m.opcode,
        size: typeof m._size === 'number' ? m._size : null,
        data,
        cut: m._cut === true,
        preview: data === null ? (binary ? 'Binary message' : 'Text not kept') : data.length > 300 ? `${data.slice(0, 300)}…` : data,
      };
    });
    for (const e of ws.errors ?? []) {
      // Chrome gives no text for some errors (a refused connection).
      const text = String(e.text || 'Connection failed');
      out.push({ kind: 'error', at: e.at, opcode: 0, size: null, data: text, cut: false, preview: text });
    }
    // Stable: errors come after the messages of the same moment.
    return out.sort((a, b) => a.at - b.at);
  }

  /** The messages of `direction` ('all', 'send', 'receive'; errors show with either) whose data holds `query`, case aside. */
  function filterMessages(messages, query, direction) {
    const q = query.trim().toLowerCase();
    return messages.filter((m) => (direction === 'all' || m.kind === direction || m.kind === 'error')
      && (!q || (m.data ?? m.preview).toLowerCase().includes(q)));
  }
  /**
   * The address a request's row is listed by. A socket open before the
   * recording has none: its HAR URL is only a placeholder
   * (`wss://opened-before-recording.invalid/`), so its domain stays blank.
   */
  function requestAddress(entry, row) {
    return row.ws?.before ? '' : entry.request.url;
  }
  // </ws-messages>

  /** The icon at the start of a request's row, by its kind. */
  const TYPE_ICONS = { fetch: 'sync-alt', ws: 'sync-alt', js: 'code', css: 'code', img: 'image', media: 'image', font: 'description', doc: 'description', other: 'description' };
  const STATUSES = [['4xx', '4xx'], ['5xx', '5xx'], ['failed', 'Failed']];
  // The first column numbers the requests in the order they started, and
  // its number shows that moment in the player; the second is their kind.
  // <columns>
  const COLUMNS = [
    ['at', ''], ['kind', ''], ['name', 'Name'], ['method', 'Method'], ['status', 'Status'], ['domain', 'Domain'],
    ['type', 'Type'], ['size', 'Size'], ['duration', 'Time'], ['waterfall', 'Waterfall'],
  ];
  /** The names of the two headers with no text, for screen readers. */
  const COLUMN_NAMES = { at: 'Number', kind: 'Kind' };
  /** What each column sorts by; a column without one has no sort button. */
  const SORT_VALUES = {
    at: (r) => r.row.at,
    method: (r) => r.entry.request.method,
    status: (r) => r.status || (r.row.state === 'failed' ? 1000 : 0),
    name: (r) => r.name.toLowerCase(),
    domain: (r) => r.url?.host ?? '',
    type: (r) => r.entry._resourceType ?? '',
    size: (r) => r.size ?? -1,
    waterfall: (r) => r.row.at,
    duration: (r) => r.duration ?? Infinity,
  };
  // </columns>

  function networkPanel(root, data) {
    const entries = data.har?.log?.entries ?? [];
    const pageSite = site(parseUrl(data.page)?.hostname ?? '');
    const requests = data.rows.map((row, i) => {
      const entry = entries[i] ?? { request: { headers: [] }, response: { headers: [], content: {} } };
      // Every place the list and the pane show or search the URL reads this.
      const address = requestAddress(entry, row);
      const url = parseUrl(address);
      const path = url ? url.pathname : address;
      const last = url ? (path.split('/').filter(Boolean).pop() ?? '') : '';
      return {
        row,
        entry,
        index: i,
        url,
        address,
        name: row.ws?.before ? 'Socket opened before recording' : url ? `${last || url.host}${url.search}` : address,
        site: url ? site(url.hostname) : '',
        status: entry.response.status,
        duration: row.dur ?? (row.end !== null ? row.end - row.at : null),
        size: entry.response._transferSize ?? null,
        resource: entry.response.content?.size || null,
        haystack: null,
      };
    });
    const total = requests.length;
    const counts = Object.fromEntries(TYPES.map(([key]) => [key, 0]));
    for (const r of requests) counts[r.row.cat] = (counts[r.row.cat] ?? 0) + 1;
    counts.all = total;
    const statusOf = (r) => {
      const failed = r.row.state === 'failed';
      return { '4xx': r.status >= 400 && r.status < 500, '5xx': r.status >= 500, failed };
    };
    const statusCounts = { '4xx': 0, '5xx': 0, failed: 0 };
    for (const r of requests) for (const [key, on] of Object.entries(statusOf(r))) statusCounts[key] += on ? 1 : 0;

    const state = {
      type: 'all', statuses: new Set(), query: '', ownSite: false, sort: 'at', desc: false, selected: null, tab: ['payload', 'response', 'timing', 'messages'].includes(param('detail')) ? param('detail') : 'headers',
      wsQuery: param('wsq'), wsDirection: ['send', 'receive'].includes(param('wsdir')) ? param('wsdir') : 'all',
    };
    // The filters the address asks for, of those that apply.
    if (counts[param('type')] > 0 && param('type') !== 'all') state.type = param('type');
    for (const key of param('status').split(',')) if (statusCounts[key] > 0) state.statuses.add(key);
    state.query = param('requests');

    // Toolbar.
    const search = el('input', { type: 'search', class: 'dt-input dt-input-bare', placeholder: 'Filter', title: 'By URL, method, status, header or body', 'aria-label': 'Filter requests by URL, method, status, header or body', value: state.query || null });
    // A row of type chips under the search: every kind, as DevTools has, Img
    // only when the session has images. How many each holds is in its tooltip.
    const typeChips = TYPES.filter(([key]) => key !== 'img' || counts.img > 0).map(([key, label]) => el('button', {
      type: 'button', class: 'dt-chip', 'data-type': key, 'aria-pressed': String(key === state.type),
      title: `${num(counts[key] ?? 0)} ${(counts[key] ?? 0) === 1 ? 'request' : 'requests'}`,
    }, label));
    const failing = STATUSES.map(([key]) => key).filter((key) => statusCounts[key] > 0);
    const problemTotal = requests.filter((r) => Object.values(statusOf(r)).some(Boolean)).length;
    // Errors only: the requests that failed or answered 4xx or 5xx.
    const errorsOnly = el('input', { type: 'checkbox', 'data-failed': '', disabled: failing.length ? null : true });
    errorsOnly.checked = state.statuses.size > 0;
    const errorsLabel = el('label', { class: 'dt-check', title: failing.length ? `${num(problemTotal)} failed: ${failing.join(', ')}` : 'No request failed' }, errorsOnly, 'Errors only');
    const own = el('input', { type: 'checkbox' });
    if (pageSite && param('site') === 'same') {
      state.ownSite = true;
      own.checked = true;
    }
    const shown = el('span', { class: 'dt-shown num', 'aria-live': 'polite' });
    const har = el('button', { type: 'button', class: 'button ghost sm dt-har', title: 'HAR 1.2 with the recorded headers and bodies, redacted as they are here', 'aria-label': 'Download HAR' }, icon('download'), el('span', { class: 'dt-har-label', text: 'Download HAR' }));
    har.addEventListener('click', () => {
      const blob = new Blob([JSON.stringify(data.har, null, 2)], { type: 'application/json' });
      const link = el('a', { href: URL.createObjectURL(blob), download: 'session.har' });
      document.body.append(link);
      link.click();
      link.remove();
      setTimeout(() => URL.revokeObjectURL(link.href), 10000);
    });
    // A grey band with the search and the checkboxes, then the type chips.
    const band = el('div', { class: 'dt-band' },
      el('span', { class: 'icon i-search dt-band-icon', 'aria-hidden': 'true' }),
      search,
      shown,
      pageSite ? el('label', { class: 'dt-check', title: `Only requests to ${pageSite} and its subdomains` }, own, 'Same site') : null,
      errorsLabel,
      har);
    const toolbar = el('div', { class: 'dt-toolbar dt-toolbar-stack' },
      band,
      el('div', { class: 'dt-chips', role: 'group', 'aria-label': 'Request type' }, typeChips));

    // Table.
    const nameCount = el('span', { class: 'dt-head-count num' });
    const headCells = COLUMNS.map(([key, label]) => {
      const name = COLUMN_NAMES[key] ?? null;
      if (!SORT_VALUES[key]) return el('div', { role: 'columnheader', class: `dt-col-${key}`, 'aria-label': name });
      const button = el('button', { type: 'button', class: 'dt-sort', 'data-key': key, 'aria-label': name }, label, key === 'name' ? nameCount : null);
      return el('div', { role: 'columnheader', class: `dt-col-${key}`, 'aria-sort': key === 'at' ? 'ascending' : 'none' }, button);
    });
    // Only the rows in sight are in the page (virtualList): sort, filter
    // and search work on the requests, and the list draws what they leave.
    const head = el('div', { class: 'dt-row dt-head', role: 'row', 'aria-rowindex': '1' }, headCells);
    const rows = virtualList({ build: (r) => buildRow(r), estimate: () => 25, active: () => state.selected, covered: () => toolbar.offsetHeight + head.offsetHeight });
    // A pane narrower than the columns scrolls sideways, as DevTools does:
    // the pane itself, so the bar is at its bottom edge, and the header row
    // (which stays in sight on scrolling down) moves with the rows.
    const headBox = el('div', { class: 'dt-head-box', role: 'rowgroup' }, head);
    const bodyBox = el('div', { class: 'dt-body-box' }, rows.element);
    const table = el('div', { class: 'dt-table dt-body', role: 'grid', 'aria-label': 'Requests', 'aria-readonly': 'true' }, headBox, bodyBox);
    const list = el('div', { class: 'dt-list', role: 'region', 'aria-label': 'Requests' }, table);
    const pane = el('div', { class: 'dt-pane', hidden: true, role: 'region', 'aria-label': 'Request details' });
    const split = el('div', { class: 'dt-split' }, list, pane);
    root.replaceChildren(el('div', { class: 'dt-toolbar-box' }, toolbar), split);
    // The table's header sticks below the toolbar, whose height varies.
    new ResizeObserver(() => root.style.setProperty('--dt-toolbar-h', `${toolbar.offsetHeight}px`)).observe(toolbar);

    /** The request's number; with a player, a button that shows its moment there. */
    const numberCell = (r) => {
      const n = String(r.index + 1);
      if (!hasMedia()) return el('span', { class: 'dt-time', title: clock(r.row.at), text: n });
      return el('button', {
        type: 'button', class: 'dt-time num seek', 'data-at': r.row.at,
        'aria-label': `Show the recording at ${clock(r.row.at)}`, title: `Started at ${clock(r.row.at)}: show this moment`, text: n,
      });
    };
    const buildRow = (r) => {
      const { row, entry } = r;
      const statusText = row.state === 'canceled' ? '(canceled)' : row.state === 'pending' ? '(pending)' : row.state === 'open' ? '(open)'
        : row.state === 'failed' ? (row.failure ?? 'failed') : `${r.status}`;
      const sizeText = row.from ? `(${row.from})` : bytes(r.size) || (row.df ? '' : '—');
      const sizeTitle = row.from ? `Served from ${row.from}` : [r.size !== null ? `${bytes(r.size)} transferred` : '', r.resource ? `${bytes(r.resource)} body` : ''].filter(Boolean).join(', ');
      const waitPart = row.resp !== null && row.end !== null && row.end > row.at ? ((row.resp - row.at) / (row.end - row.at)) * 100 : 100;
      // Bars span the time of the rows shown (placeBars).
      const bar = el('div', { class: 'dt-wf' }, el('span', {
        class: `dt-wf-bar${row.end === null ? ' open' : ''}`,
        style: `--wait:${Math.min(100, Math.max(0, waitPart)).toFixed(1)}%;left:${r.barLeft ?? 0}%;width:${r.barWidth ?? 0}%`,
      }));
      const selected = state.selected === r;
      const tr = el('div', {
        role: 'row',
        id: row.id,
        'data-at': row.at,
        class: ['dt-row', r.pos % 2 ? 'odd' : '', row.bad ? 'bad' : '', row.state === 'canceled' ? 'canceled' : '', row.state === 'pending' ? 'pending' : '', selected ? 'selected' : ''].join(' ').trim(),
        tabindex: selected ? '0' : '-1',
        'aria-selected': String(selected),
      },
      el('div', { role: 'gridcell', class: 'dt-col-at num' }, numberCell(r)),
      el('div', { role: 'gridcell', class: 'dt-col-kind' }, el('span', { class: `icon i-${TYPE_ICONS[row.cat] ?? 'description'} dt-kind dt-kind-${row.cat}`, title: entry._resourceType || row.cat, 'aria-hidden': 'true' })),
      el('div', { role: 'gridcell', class: 'dt-col-name', title: r.address || r.name },
        targetTag(row.target), masked(r.name, 'dt-name')),
      el('div', { role: 'gridcell', class: 'dt-col-method', text: entry.request.method }),
      el('div', { role: 'gridcell', class: 'dt-col-status num', title: [r.status ? `${r.status} ${entry.response.statusText ?? ''}`.trim() : '', row.failure ?? ''].filter(Boolean).join(', ') }, statusText),
      el('div', { role: 'gridcell', class: 'dt-col-domain', title: r.url?.host ?? '' }, r.url ? masked(r.url.host) : ''),
      el('div', { role: 'gridcell', class: 'dt-col-type', text: (entry._resourceType || row.cat || '').toLowerCase() }),
      el('div', { role: 'gridcell', class: 'dt-col-size num', title: sizeTitle || null, text: sizeText }),
      el('div', { role: 'gridcell', class: 'dt-col-duration num', text: duration(r.duration) || (row.state === 'pending' ? 'pending' : '') }),
      el('div', { role: 'gridcell', class: 'dt-col-waterfall', 'aria-hidden': 'true' }, bar));
      tr.addEventListener('click', (event) => {
        if (event.target.closest('button, a')) return;
        select(r);
      });
      return tr;
    };

    // The short fields are kept lowercased for search; bodies are searched
    // where they are, so the page never holds a second copy of each.
    const haystack = (r) => {
      if (r.haystack === null) {
        const e = r.entry;
        const parts = [r.address, r.name, e.request.method, String(r.status), e.response.statusText, e._resourceType, r.row.failure ?? '', targetText(r.row.target)];
        for (const h of [...e.request.headers, ...e.response.headers]) parts.push(`${h.name}: ${h.value}`);
        r.haystack = parts.join('\n').toLowerCase();
      }
      return r.haystack;
    };
    const matches = (r, q, pattern) => {
      if (haystack(r).includes(q)) return true;
      const e = r.entry;
      const body = e.request.postData?.text;
      if (body && pattern.test(body)) return true;
      const content = e.response.content;
      return Boolean(content?.text && content.encoding !== 'base64' && pattern.test(content.text));
    };

    /** The requests the filters and the search leave, in the order the list is sorted in. */
    let view = requests;
    /** The filters as the query keeps them; `dropHash` when the reader set them. */
    const saveParams = (dropHash = false) => setParams({
      type: state.type === 'all' ? '' : state.type,
      status: [...state.statuses].join(','),
      requests: state.query.trim(),
      site: state.ownSite ? 'same' : '',
    }, dropHash);
    /** Filters, sorts and draws the list; `byUser` when the reader changed a filter. */
    const apply = (byUser = false) => {
      const q = state.query.trim().toLowerCase();
      // Case-insensitive, without lowercasing the bodies.
      const pattern = new RegExp(q.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'), 'i');
      const filtered = requests.filter((r) => {
        const st = statusOf(r);
        return (state.type === 'all' || r.row.cat === state.type)
          && (state.statuses.size === 0 || [...state.statuses].some((key) => st[key]))
          && (!state.ownSite || r.site === pageSite)
          && (q === '' || matches(r, q, pattern));
      });
      if (!(state.sort === 'at' && !state.desc)) {
        const value = SORT_VALUES[state.sort];
        filtered.sort((a, b) => {
          const x = value(a);
          const y = value(b);
          const c = x < y ? -1 : x > y ? 1 : a.index - b.index;
          return state.desc ? -c : c;
        });
      }
      view = filtered;
      view.forEach((r, i) => {
        r.pos = i;
        rows.nodeOf(r)?.classList.toggle('odd', i % 2 === 1);
      });
      const count = view.length;
      // A count only when it says something: a filter is on, or the list is cut short.
      shown.textContent = count !== total ? `Showing ${num(count)} of ${num(total)}` : data.total > total ? `Listing ${num(total)} of ${num(data.total)}` : '';
      saveParams(byUser);
      nameCount.textContent = count === total ? '' : ` ${count} of ${total}`;
      placeBars();
      rows.setItems(view);
      playback?.refresh();
    };

    /** Puts the waterfall bars of the rows shown on the time those rows span. */
    const placeBars = () => {
      let from = Infinity;
      let to = -Infinity;
      for (const r of view) {
        from = Math.min(from, r.row.at);
        to = Math.max(to, r.row.end ?? r.row.resp ?? r.row.at);
      }
      const span = Math.max(1, to - from);
      for (const r of view) {
        const end = r.row.end ?? to;
        r.barLeft = (((r.row.at - from) / span) * 100).toFixed(2);
        r.barWidth = Math.max(((end - r.row.at) / span) * 100, 0.6).toFixed(2);
        // Rows already drawn and kept are not drawn again.
        const node = rows.nodeOf(r);
        const bar = node?.querySelector('.dt-wf-bar');
        if (bar) {
          bar.style.left = `${r.barLeft}%`;
          bar.style.width = `${r.barWidth}%`;
        }
      }
    };
    const paneBox = root.closest('.panel') ?? root;
    // When the pane box scrolls itself (beside the player), the details are
    // as tall as it; otherwise as the window (panels.css).
    new ResizeObserver(() => {
      // Beside the player, or widened under it, the panel has the window's
      // height and its pane scrolls (templates/report.html).
      // Narrower, the list has a box as high as the window (panels.css).
      const bound = parseFloat(getComputedStyle(paneBox).maxHeight);
      const scrolls = paneBox.matches('.with-media > .devtools > .panel') && matchMedia('(min-width: 1100px)').matches && paneBox.clientHeight > 0;
      if (scrolls) root.style.setProperty('--dt-view-h', `${paneBox.clientHeight}px`);
      else if (bound > 0) root.style.setProperty('--dt-view-h', `${bound}px`);
      else root.style.removeProperty('--dt-view-h');
    }).observe(paneBox);
    // The report marks and follows the rows itself only when they are in the
    // page; this list draws its own highlight and veil (followPlayback).
    const registerRows = () => window.stepcast?.registerPanel(paneBox.id, paneBox, []);
    let playback = null;

    const sort = () => {
      apply();
      for (const th of headCells) {
        const key = th.querySelector('.dt-sort')?.dataset.key;
        if (key) th.setAttribute('aria-sort', key === state.sort ? (state.desc ? 'descending' : 'ascending') : 'none');
      }
    };

    /** Shows the filter state on the chips. */
    const showFilters = () => {
      for (const c of typeChips) c.setAttribute('aria-pressed', String(c.dataset.type === state.type));
      errorsOnly.checked = state.statuses.size > 0;
    };
    toolbar.addEventListener('click', (event) => {
      const chip = event.target.closest('.dt-chip');
      if (!chip) return;
      state.type = chip.dataset.type;
      showFilters();
      apply(true);
    });
    errorsOnly.addEventListener('change', () => {
      state.statuses = new Set(errorsOnly.checked ? failing : []);
      showFilters();
      apply(true);
    });
    search.addEventListener('input', debounced(() => {
      state.query = search.value;
      apply(true);
    }, total));
    own.addEventListener('change', () => {
      state.ownSite = own.checked;
      apply(true);
    });
    head.addEventListener('click', (event) => {
      const button = event.target.closest('.dt-sort');
      if (!button) return;
      const key = button.dataset.key;
      state.desc = state.sort === key ? !state.desc : false;
      state.sort = key;
      sort();
    });
    // Up and Down step through the rows shown, Home and End go to the ends;
    // the row stepped to has focus (one row of the grid is in the tab order).
    list.addEventListener('keydown', (event) => {
      // Enter or Space on a row opens its details, as a click does.
      if ((event.key === 'Enter' || event.key === ' ') && event.target.matches('[role="row"]') && event.target.item) {
        event.preventDefault();
        if (event.target.item !== state.selected) select(event.target.item);
        else if (covers()) focusBack();
        return;
      }
      const moves = { ArrowDown: 1, ArrowUp: -1, Home: -Infinity, End: Infinity };
      if (!(event.key in moves) || event.target.closest('input, select, textarea, button, a')) return;
      if (view.length === 0) return;
      const at = state.selected ? rows.indexOf(state.selected) : -1;
      const step = moves[event.key];
      const next = Math.min(view.length - 1, Math.max(0, Number.isFinite(step) ? at + step : step > 0 ? view.length - 1 : 0));
      event.preventDefault();
      if (next === at) return;
      select(view[next]);
      rows.scrollToIndex(next, 'nearest');
      rows.render();
      // Covered by the details, the row is out of sight: focus stays on them.
      if (covers()) focusBack();
      else rows.nodeOf(view[next])?.focus({ preventScroll: true });
    });

    // Detail pane.
    const PANE_TABS = [['headers', 'Headers'], ['payload', 'Payload'], ['response', 'Response'], ['timing', 'Timing']];
    /** A WebSocket's tabs, as DevTools has them: its messages in place of a body. */
    const SOCKET_TABS = [['headers', 'Headers'], ['messages', 'Messages'], ['timing', 'Timing']];
    const tabsOf = (r) => (r.row.cat === 'ws' ? SOCKET_TABS : PANE_TABS);

    /** Shows on the row of `r`, when it is in the page, whether it is the one selected. */
    const markSelected = (r, on) => {
      const node = r && rows.nodeOf(r);
      if (!node) return;
      node.setAttribute('aria-selected', String(on));
      node.classList.toggle('selected', on);
      node.tabIndex = on ? 0 : -1;
    };

    /**
     * Shows `r`'s details, or none. Opened by the reader (not by the
     * address), they get a history entry, so Back closes them.
     */
    function select(r, { byAddress = false } = {}) {
      const opening = r && !state.selected;
      // The reader's choice replaces a request the address pointed to, so
      // Back or a reload never brings that one back.
      if (r && !byAddress && /^#(network|(request|console)-\d+)$/.test(location.hash)) setParams({}, true);
      markSelected(state.selected, false);
      state.selected = r;
      if (!r) {
        openedBy = null;
        pane.hidden = true;
        split.classList.remove('open');
        return;
      }
      markSelected(r, true);
      pane.hidden = false;
      split.classList.add('open');
      // A socket's message filters do not follow to a request that has no messages.
      if (r.row.cat !== 'ws' && (state.wsQuery || state.wsDirection !== 'all')) {
        state.wsQuery = '';
        state.wsDirection = 'all';
        setParams({ wsq: '', wsdir: '' });
      }
      drawPane(r);
      if (byAddress) {
        openedBy = 'address';
      } else if (opening) {
        openedBy = 'reader';
        try {
          // Back closes them where the page is, rather than scrolling it.
          // The browser restores after popstate, with the mode then set, so
          // it stays manual: the report's own code brings rows into sight.
          history.scrollRestoration = 'manual';
          history.pushState({ ...history.state, details: r.row.id }, '', location.href);
          pushed = true;
        } catch {
          // A page that may not change its address: Back leaves it, as before.
        }
      } else if (pushed) {
        // Another row in the same details: a reload shows that one.
        history.replaceState({ ...history.state, details: r.row.id }, '');
      }
      // Covering the list (a narrow panel), the details take the focus from the row under them.
      if (opening && covers()) focusBack();
    }
    /** How the details were opened: by the address (a link) or by the reader, who got a history entry. */
    let openedBy = null;
    /** Whether the current history entry is the one the details added. */
    let pushed = false;
    /** The next popstate is the details' own entry being left by the page itself: where the page was then. */
    let ownPop = false;
    /** Whether the details cover the list: a panel too narrow for both (panels.css, 420 px). */
    const covers = () => root.clientWidth > 0 && root.clientWidth < 420;
    const focusBack = () => pane.querySelector('.dt-pane-back')?.focus({ preventScroll: true });
    // Dragging the divider until the details cover the list: they take the focus from the row under them.
    let covered = false;
    new ResizeObserver(() => {
      const now = covers();
      if (now && !covered && state.selected && list.contains(document.activeElement)) focusBack();
      covered = now;
    }).observe(root);
    /** Leaves the details' history entry without closing anything (the page went back itself). */
    const leaveEntry = () => {
      if (!pushed) return;
      pushed = false;
      // A link may have added an entry on top of the details' one meanwhile: that one stays.
      if (!history.state?.details) return;
      // Where the page is, put back after the step back: a page opened at a
      // pane's address (#network) is otherwise scrolled to its top.
      ownPop = { x: window.scrollX, y: window.scrollY };
      history.back();
    };
    // Back from the details' entry closes them; Back from a link's address
    // closes the details that link opened. Any other Back is not theirs.
    const onHistory = () => {
      if (ownPop) {
        const { x, y } = ownPop;
        ownPop = false;
        window.scrollTo(x, y);
        return;
      }
      if (pushed && !history.state?.details) {
        pushed = false;
        if (state.selected) closeDetails(false);
        return;
      }
      if (openedBy === 'address' && state.selected && location.hash !== `#${state.selected.row.id}`) closeDetails(false);
      // Back onto the details' own entry when they no longer show (a link
      // was followed from them): they show again, in their pane, rather
      // than the press doing nothing.
      const again = typeof history.state?.details === 'string' && !state.selected
        ? requests.find((x) => x.row.id === history.state.details) : null;
      if (again) {
        window.stepcast?.selectPane(paneBox.id);
        select(again, { byAddress: true });
        openedBy = 'reader';
        pushed = true;
      }
    };
    window.addEventListener('popstate', onHistory);
    window.addEventListener('hashchange', onHistory);
    // Another pane shown: the details' entry goes, so Back there is not a press that does nothing.
    new MutationObserver(() => {
      if (paneBox.hidden) leaveEntry();
    }).observe(paneBox, { attributes: true, attributeFilter: ['hidden'] });

    /** Closes the details, focus back on the row; `pop` leaves their history entry. */
    function closeDetails(pop = true) {
      const r = state.selected;
      if (!r) return;
      select(null);
      // A request the address pointed to stays closed after a reload or Back.
      if (location.hash === `#${r.row.id}`) setParams({}, true);
      const i = rows.indexOf(r);
      rows.scrollToIndex(i, 'nearest');
      rows.render();
      // The row, or when a filter hid it meanwhile, the row in the tab order: focus stays in the list.
      const node = rows.nodeOf(r) ?? list.querySelector('[role="row"][tabindex="0"]');
      if (node) {
        node.tabIndex = 0;
        node.focus({ preventScroll: true });
      }
      if (pop) leaveEntry();
    }

    function drawPane(r) {
      const { entry, row } = r;
      const tabs = el('div', { class: 'dt-tabs', role: 'tablist', 'aria-label': 'Request details' });
      const body = el('div', { class: 'dt-pane-body', role: 'tabpanel' });
      const show = (key) => {
        state.tab = key;
        // The tab in the address, as the filters are, so a reload opens it again.
        setParams({ detail: key === 'headers' ? '' : key });
        for (const t of tabs.children) {
          const on = t.dataset.tab === key;
          t.setAttribute('aria-selected', String(on));
          t.tabIndex = on ? 0 : -1;
        }
        body.replaceChildren(...paneTab(r, key));
        body.scrollTop = 0;
      };
      const paneTabs = tabsOf(r);
      for (const [key, label] of paneTabs) {
        const tab = el('button', { type: 'button', role: 'tab', class: 'dt-tab', 'data-tab': key }, label);
        tab.addEventListener('click', () => show(key));
        tabs.append(tab);
      }
      tabs.addEventListener('keydown', (event) => {
        const keys = paneTabs.map(([k]) => k);
        const at = keys.indexOf(state.tab);
        const step = { ArrowRight: 1, ArrowLeft: keys.length - 1 }[event.key];
        if (step === undefined) return;
        show(keys[(at + step) % keys.length]);
        tabs.querySelector('[aria-selected="true"]').focus();
        event.preventDefault();
      });
      // A close button at the right end beside the table; a back arrow,
      // first in the head and in the tab order, when the details cover it
      // (panels.css shows one of them).
      const close = el('button', { type: 'button', class: 'button ghost sm icon-only dt-pane-close', 'aria-label': 'Close request details', title: 'Close (Esc)' }, icon('close'));
      const back = el('button', { type: 'button', class: 'button ghost sm icon-only dt-pane-back', 'aria-label': 'Back to the requests', title: 'Back (Esc)' }, icon('arrow-back'));
      close.addEventListener('click', () => closeDetails());
      back.addEventListener('click', () => closeDetails());
      const action = (name, label, text, done) => iconButton(name, label, () => copy(typeof text === 'function' ? text() : text, done));
      const actions = el('div', { class: 'dt-actions', role: 'group', 'aria-label': 'Copy' },
        // A socket open before the recording has no address to copy.
        r.address ? action('link', 'Copy URL', r.address, 'URL copied') : null,
        !r.address ? null : el('button', { type: 'button', class: 'button sm dt-curl', onclick: (event) => { event.stopPropagation(); copy(curlCommand(entry), 'cURL command copied'); } }, 'Copy cURL'),
        entry.response.content?.text !== undefined ? action('data-object', 'Copy response', () => entry.response.content.text, 'Response copied') : null,
        entry.request.headers.length ? action('list', 'Copy request headers', () => entry.request.headers.map((h) => `${h.name}: ${h.value}`).join('\n'), 'Request headers copied') : null);
      const status = row.state === 'ok' || row.state === 'error' ? `${r.status} ${entry.response.statusText ?? ''}`.trim() : row.state;
      pane.replaceChildren(
        el('div', { class: 'dt-pane-head' },
          back,
          el('div', { class: 'dt-pane-title', title: r.address || r.name }, masked(r.name, 'dt-name'), el('span', { class: `dt-pane-status${row.bad ? ' bad' : ''}` }, el('span', { text: entry.request.method }), el('span', { text: status }))),
          actions,
          close),
        tabs, body);
      // A tab this request has not (a socket's messages, a request's body): the one in its place.
      if (!paneTabs.some(([key]) => key === state.tab)) state.tab = state.tab === 'payload' || state.tab === 'response' ? (r.row.cat === 'ws' ? 'messages' : 'headers') : state.tab === 'messages' ? 'response' : 'headers';
      show(state.tab);
    }

    // Esc closes the details from anywhere in the pane: the list (a clicked
    // row keeps focus), the details, the filters, or the pane itself after a
    // click on something that takes no focus. A search box with text in it
    // clears itself first.
    paneBox.addEventListener('keydown', (event) => {
      if (event.key !== 'Escape' || !state.selected) return;
      if (event.target.matches?.('input[type="search"]') && event.target.value !== '') return;
      closeDetails();
    });

    function section(title, children, { open = true, copyText } = {}) {
      const node = el('details', { class: 'dt-section', open },
        el('summary', {}, el('span', { text: title }), copyText ? copyButton('Copy', copyText, `${title} copied`) : null),
        children);
      return node;
    }

    function headerList(headers) {
      if (!headers.length) return el('p', { class: 'dt-note', text: 'None recorded.' });
      return el('dl', { class: 'dt-headers' }, headers.map((h) => [el('dt', {}, masked(h.name)), el('dd', {}, masked(h.value))]));
    }

    function general(pairs) {
      return el('dl', { class: 'dt-general' }, pairs.filter(([, v]) => v !== '' && v !== null && v !== undefined)
        .map(([name, value]) => [el('dt', { text: name }), el('dd', {}, value instanceof Node ? value : masked(String(value)))]));
    }

    function paneTab(r, key) {
      const { entry, row } = r;
      const out = [];
      if (key === 'headers') {
        const init = entry._initiator;
        let initiator = '';
        if (init) {
          const where = init.url ? `${init.url}${init.lineNumber !== undefined ? `:${init.lineNumber + 1}${init.columnNumber !== undefined ? `:${init.columnNumber + 1}` : ''}` : ''}` : '';
          initiator = el('span', { class: 'dt-initiator' }, el('span', { text: init.type }), where ? masked(where) : null);
          if (init.stack?.callFrames?.length) {
            initiator = el('div', {}, initiator, stackView(init.stack.callFrames.map((f) => [f.functionName, f.url, f.lineNumber, f.columnNumber, f._asyncFrom ?? null]), false));
          }
        }
        const statusLine = row.state === 'failed' ? `${row.failure ?? 'failed'}` : row.state === 'canceled' ? `canceled${row.failure ? ` (${row.failure})` : ''}`
          : row.state === 'pending' ? 'pending: no response while recording' : row.state === 'open' ? 'open: the socket was open before the recording began'
            : `${r.status} ${entry.response.statusText ?? ''}`.trim();
        out.push(section('General', general([
          ['Request URL', r.address && r.address + (row.urlCut ? ' … (cut short)' : '')],
          ['Request method', entry.request.method],
          ['Status code', el('span', { class: `dt-status ${row.bad ? 'bad' : row.state}` }, statusLine)],
          ['Remote address', entry.serverIPAddress ?? ''],
          ['Protocol', entry.request.httpVersion],
          ['Served from', row.from ?? ''],
          ['Made by', row.target ? targetText(row.target) : ''],
          ['Type', [entry._resourceType, entry.response.content?.mimeType].filter(Boolean).join(', ')],
          ['Priority', entry._priority ?? ''],
          ['Initiator', initiator],
          ['Started', timeButton(row.at, false)],
          ['Duration', duration(r.duration)],
          ['Transferred', r.size !== null ? `${bytes(r.size)}${r.resource ? ` (${bytes(r.resource)} body)` : ''}` : ''],
        ])));
        if (!row.detail) {
          out.push(el('p', { class: 'dt-note', text: 'Headers and bodies of this request were not kept: the report keeps them for the first 2,000 requests of each kind.' }));
          return out;
        }
        out.push(section(`Response headers (${entry.response.headers.length})`, headerList(entry.response.headers),
          { copyText: () => entry.response.headers.map((h) => `${h.name}: ${h.value}`).join('\n') }));
        const note = row.df ? 'Recorded without Chrome\'s debugger: Chrome leaves out Cookie, Referer, Origin, Accept-Language and Accept-Encoding.'
          : row.ws?.before ? 'The handshake was not seen: the socket was open before the recording began.'
          : row.wire ? '' : 'Provisional headers: Chrome did not report the headers it sent on the wire, so cookies are not shown.';
        out.push(section(`Request headers (${entry.request.headers.length})`, [note ? el('p', { class: 'dt-note', text: note }) : null, headerList(entry.request.headers)],
          { copyText: () => entry.request.headers.map((h) => `${h.name}: ${h.value}`).join('\n') }));
      } else if (key === 'payload') {
        const query = entry.request.queryString ?? [];
        if (query.length) {
          out.push(section(`Query string parameters (${query.length})`, pairTable(query.map((q) => [decode(q.name), decode(q.value)]), 'Query string parameters')));
        }
        const post = entry.request.postData;
        if (post?.text !== undefined) {
          out.push(section('Request body', [bodyView(post.text, post.mimeType, { searchable: true }),
            row.bodyCut ? el('p', { class: 'dt-note', text: 'Cut short: the report keeps the first 256 KiB of a body.' }) : null]));
        } else if (!row.detail) {
          out.push(el('p', { class: 'dt-note', text: 'The body of this request was not kept, because of the size limits.' }));
        } else if (headerValue(entry.request.headers, 'content-length') && !['GET', 'HEAD'].includes(entry.request.method)) {
          out.push(el('p', { class: 'dt-note', text: row.df ? 'A body was sent, but it is not recorded without the debugger.' : 'A body was sent, but Chrome did not give it (bodies over 64 KiB are left out).' }));
        }
        if (out.length === 0) out.push(el('p', { class: 'dt-note', text: 'No query string or body.' }));
      } else if (key === 'response') {
        const content = entry.response.content ?? {};
        if (content.text === undefined) {
          out.push(el('p', { class: 'dt-note', text: row.responseNote ?? 'No body was recorded.' }));
        } else if (content.encoding === 'base64') {
          const type = /^image\/[\w.+-]+$/.test(content.mimeType ?? '') ? content.mimeType : 'image/png';
          const image = el('img', { class: 'dt-image', alt: `Image response: ${r.name}`, src: `data:${type};base64,${content.text}` });
          const size = el('p', { class: 'dt-note num' });
          image.addEventListener('load', () => {
            size.textContent = `${image.naturalWidth} × ${image.naturalHeight} px, ${bytes(content.size)}, ${type}`;
          });
          out.push(el('div', { class: 'dt-image-box' }, image), size);
        } else {
          out.push(bodyView(content.text, content.mimeType, { searchable: true }));
          if (content.comment) out.push(el('p', { class: 'dt-note', text: content.comment.replace(/^stepcast: /, 'Cut short: ').replace(/the body was cut short/, `the report keeps the first 256 KiB of ${bytes(content.size) || 'the body'}.`) }));
        }
      } else if (key === 'messages') {
        out.push(messagesView(r));
      } else if (key === 'timing') {
        out.push(timingView(r));
      }
      return out;
    }

    /**
     * A WebSocket's messages, as DevTools' Messages tab lists them: an
     * arrow for each one sent (up) or received (down), its data, length and
     * time, frame errors among them; a filter by text and by direction, and
     * the chosen message's data in full below the list.
     */
    function messagesView(r) {
      const { row } = r;
      const box = el('div', { class: 'dt-ws' });
      if (!row.ws) {
        box.append(el('p', { class: 'dt-note', text: row.df ? 'Not recorded: a socket\'s messages need Chrome\'s debugger, and this one was recorded without it.'
          : row.detail ? 'No messages were recorded.' : 'The messages of this socket were not kept, because of the size limits.' }));
        return box;
      }
      const all = socketMessages(r.entry._webSocketMessages, row.ws);
      const search = el('input', { type: 'search', class: 'input dt-input dt-input-sm', placeholder: 'Filter messages', 'aria-label': 'Filter messages', value: state.wsQuery });
      const chips = el('div', { class: 'dt-chips', role: 'group', 'aria-label': 'Direction' });
      for (const [key, label] of WS_DIRECTIONS) {
        const chip = el('button', { type: 'button', class: 'dt-chip', 'aria-pressed': String(state.wsDirection === key), 'data-direction': key, text: label });
        chip.addEventListener('click', () => {
          state.wsDirection = key;
          for (const c of chips.children) c.setAttribute('aria-pressed', String(c.dataset.direction === key));
          saveMessageFilters();
          draw();
        });
        chips.append(chip);
      }
      const shown = el('span', { class: 'dt-muted num' });
      // Only the rows in sight are drawn: a socket can have thousands.
      const list = el('div', { class: 'dt-ws-list', role: 'listbox', 'aria-label': 'Messages', tabIndex: 0 });
      const head = el('div', { class: 'dt-ws-row dt-head', role: 'presentation' },
        el('span', {}, el('span', { class: 'visually-hidden', text: 'Direction' })), el('span', { text: 'Data' }), el('span', { class: 'num', text: 'Length' }), el('span', { text: 'Time' }));
      const space = el('div', { class: 'dt-ws-space' });
      const empty = el('p', { class: 'dt-note', hidden: true });
      list.append(head, space, empty);
      const detail = el('div', { class: 'dt-ws-detail' });
      let view = [];
      let chosen = -1;
      const rowNode = (m, i) => {
        const node = el('div', { class: `dt-ws-row dt-ws-${m.kind}`, role: 'option', 'aria-selected': String(i === chosen), style: `transform:translateY(${i * WS_ROW}px)` },
          el('span', { class: 'dt-ws-dir', title: WS_KIND_NAMES[m.kind] }, icon(m.kind === 'error' ? 'error' : 'arrow-upward'), el('span', { class: 'visually-hidden', text: WS_KIND_NAMES[m.kind] })),
          masked(m.preview, 'dt-ws-data'),
          el('span', { class: 'num', text: m.size === null ? '' : bytes(m.size) }),
          preciseTime(m.at));
        node.addEventListener('click', (event) => {
          if (event.target.closest('button')) return;
          choose(i);
        });
        return node;
      };
      const paint = () => {
        const top = Math.max(0, Math.floor(list.scrollTop / WS_ROW) - 10);
        const end = Math.min(view.length, top + Math.ceil((list.clientHeight || 400) / WS_ROW) + 20);
        const nodes = [];
        for (let i = top; i < end; i++) nodes.push(rowNode(view[i], i));
        space.replaceChildren(...nodes);
      };
      const choose = (i) => {
        chosen = i;
        for (const n of space.querySelectorAll('[aria-selected="true"]')) n.setAttribute('aria-selected', 'false');
        space.children[i - Math.max(0, Math.floor(list.scrollTop / WS_ROW) - 10)]?.setAttribute('aria-selected', 'true');
        detail.replaceChildren(...messageDetail(view[i]));
        // The chosen message in sight, below the list (the bar above stays).
        detail.scrollIntoView({ block: 'nearest' });
      };
      const draw = () => {
        const was = view[chosen];
        view = filterMessages(all, state.wsQuery, state.wsDirection);
        // The count only says something when a filter hides messages.
        shown.textContent = view.length === all.length ? '' : `${view.length} of ${all.length}`;
        space.style.height = `${view.length * WS_ROW}px`;
        empty.hidden = view.length > 0;
        empty.textContent = all.length ? 'No messages match.' : 'No messages while recording.';
        chosen = was ? view.indexOf(was) : -1;
        if (chosen < 0) detail.replaceChildren();
        paint();
      };
      list.addEventListener('scroll', paint, { passive: true });
      // Printing: every message, one after another (panels.css); back after.
      const printAll = (on) => {
        if (!list.isConnected) {
          window.removeEventListener('beforeprint', onBefore);
          window.removeEventListener('afterprint', onAfter);
          return;
        }
        list.classList.toggle('printing', on);
        if (on) space.replaceChildren(...view.map((m, i) => rowNode(m, i)));
        else paint();
      };
      const onBefore = () => printAll(true);
      const onAfter = () => printAll(false);
      window.addEventListener('beforeprint', onBefore);
      window.addEventListener('afterprint', onAfter);
      list.addEventListener('keydown', (event) => {
        const page = Math.max(1, Math.floor(list.clientHeight / WS_ROW) - 1);
        const moves = { ArrowDown: 1, ArrowUp: -1, PageDown: page, PageUp: -page, Home: -Infinity, End: Infinity };
        if (!(event.key in moves) || view.length === 0) return;
        event.preventDefault();
        const step = moves[event.key];
        const next = Number.isFinite(step) ? Math.min(view.length - 1, Math.max(0, chosen + step)) : step > 0 ? view.length - 1 : 0;
        // Into sight first, so its row is drawn, then chosen.
        const y = next * WS_ROW;
        if (y < list.scrollTop) list.scrollTop = y;
        else if (y + WS_ROW > list.scrollTop + list.clientHeight - head.offsetHeight) list.scrollTop = y + WS_ROW - list.clientHeight + head.offsetHeight;
        paint();
        choose(next);
      });
      search.addEventListener('input', debounced(() => {
        state.wsQuery = search.value;
        saveMessageFilters();
        draw();
      }, all.length));
      box.append(el('div', { class: 'dt-ws-bar' }, search, chips, shown), list, detail);
      if (row.ws.note) box.append(el('p', { class: 'dt-note', text: row.ws.note }));
      draw();
      return box;
    }

    /** The message filters in the address, as the list's are. */
    function saveMessageFilters() {
      setParams({ wsq: state.wsQuery.trim(), wsdir: state.wsDirection === 'all' ? '' : state.wsDirection });
    }

    /** A message's time to the millisecond, so messages close together can be told apart; it seeks as the others do. */
    function preciseTime(at) {
      const node = timeButton(at, false);
      node.textContent = preciseClock(at);
      return node;
    }

    function messageDetail(m) {
      if (!m) return [];
      if (m.kind === 'error') return [el('p', { class: 'dt-note', text: m.data })];
      if (m.data === null) {
        return [el('p', { class: 'dt-note', text: m.opcode === 1 ? 'The text of this message was not kept, past the report\'s limit on bodies.' : `Binary message${m.size === null ? '' : ` of ${bytes(m.size)}`}: its bytes are not recorded.` })];
      }
      // A Socket.IO packet: its JSON in the tree, its head named above it.
      const packet = socketIoParts(m.data);
      return [
        packet ? el('p', { class: 'dt-muted', text: `Socket.IO packet ${packet[0]}` }) : null,
        bodyView(packet ? packet[1] : m.data, '', { searchable: true }),
        m.cut ? el('p', { class: 'dt-note', text: `Cut short: the recording keeps the first 65,536 characters of a message${m.size === null ? '' : ` (this one was ${bytes(m.size)})`}, without the value it was cut in, which is masked instead when longer than 4 KiB.` }) : null,
      ].filter(Boolean);
    }

    function timingView(r) {
      const { entry, row } = r;
      const t = entry.timings ?? {};
      const known = (v) => typeof v === 'number' && v >= 0;
      const phases = [];
      if (!row.timingNote) {
        // SSL happens within the connection; drawn inside it, as DevTools does.
        const connect = known(t.connect) ? t.connect - (known(t.ssl) ? t.ssl : 0) : -1;
        phases.push(['Queueing and stalled', t.blocked], ['DNS lookup', t.dns], ['Initial connection', connect], ['SSL', t.ssl],
          ['Request sent', t.send], ['Waiting for server response', t.wait], ['Content download', t.receive]);
      } else if (row.resp !== null) {
        phases.push(['Waiting for the response', row.resp - row.at]);
        if (row.end !== null) phases.push(['Response to end', row.end - row.resp]);
      } else if (row.end !== null) {
        phases.push(['Until it ended', row.end - row.at]);
      }
      const shown = phases.filter(([, v]) => known(v));
      const sum = shown.reduce((a, [, v]) => a + v, 0) || 1;
      let offset = 0;
      const rows = shown.map(([label, v]) => {
        const left = (offset / sum) * 100;
        offset += v;
        return el('tr', {},
          el('th', { scope: 'row', text: label }),
          el('td', { class: 'dt-timing-track' }, el('span', { class: 'dt-timing-bar', style: `left:${left.toFixed(2)}%;width:${Math.max(0.5, (v / sum) * 100).toFixed(2)}%` })),
          el('td', { class: 'num', text: duration(v) }));
      });
      const box = el('div', { class: 'dt-timing' },
        el('p', { class: 'dt-muted' }, 'Started at ', timeButton(row.at, false), ' in the recording', r.duration !== null ? ` and took ${duration(r.duration)}.` : ', and had not ended when the recording stopped.'));
      if (rows.length) {
        box.append(el('table', { class: 'dt-timing-table' }, el('tbody', {}, rows,
          el('tr', { class: 'dt-timing-total' }, el('th', { scope: 'row', text: 'Total' }), el('td'), el('td', { class: 'num', text: duration(shown.reduce((a, [, v]) => a + v, 0)) })))));
      }
      if (row.timingNote) box.append(el('p', { class: 'dt-note', text: row.timingNote }));
      return box;
    }

    showFilters();
    apply();
    playback = followPlayback(paneBox, rows, (r) => r.row.at, () => state.sort === 'at' && !state.desc);
    // A reload on the details' own entry shows them again, and Back still closes them.
    const reopened = typeof history.state?.details === 'string' && !/^#request-\d+$/.test(location.hash)
      ? requests.find((x) => x.row.id === history.state.details) : null;
    if (reopened) {
      select(reopened, { byAddress: true });
      openedBy = 'reader';
      pushed = true;
      history.scrollRestoration = 'manual';
    }
    return {
      reveal(id) {
        const r = requests.find((x) => x.row.id === id);
        if (!r) return false;
        if (rows.indexOf(r) < 0) {
          state.type = 'all';
          state.statuses.clear();
          state.query = '';
          state.ownSite = false;
          search.value = '';
          own.checked = false;
          showFilters();
          apply();
        }
        select(r, { byAddress: true });
        bringIntoView(paneBox);
        rows.scrollToIndex(rows.indexOf(r), 'center');
        rows.render();
        return true;
      },
      registerRows,
      saveParams,
    };
  }

  // ── Console ──

  const LEVELS = [['error', 'Errors'], ['warning', 'Warnings'], ['info', 'Info'], ['log', 'Logs'], ['debug', 'Debug']];
  const LEVEL_NAMES = { error: 'Error', warning: 'Warning', info: 'Info', log: 'Log', debug: 'Debug' };

  // <tail> (extension/test/long-strings.test.js)
  /** A long machine name (a hashed chunk) cut from the front, so its end shows: `…AYG3.js:1`. */
  function tail(text, max = 32) {
    const chars = Array.from(text);
    return chars.length > max ? `…${chars.slice(1 - max).join('')}` : text;
  }
  // </tail>

  function fileOf(url) {
    const parsed = parseUrl(url);
    if (!parsed) return url || '(anonymous)';
    return parsed.pathname.split('/').filter(Boolean).pop() || parsed.host || url;
  }

  /** A stack as DevTools lists it: `fn @ file:line`, the full URL on hover. */
  function stackView(frames, open) {
    const items = frames.map(([fn, url, line, column, asyncFrom]) => el('li', {},
      asyncFrom ? el('span', { class: 'dt-async', text: `(async) ${asyncFrom}` }) : null,
      el('span', { class: 'dt-fn', text: fn || '(anonymous)' }), ' @ ',
      el('span', { class: 'dt-loc', title: `${url}:${line + 1}:${column + 1}` }, masked(tail(`${fileOf(url)}:${line + 1}`)))));
    const node = expandable([el('span', { class: 'dt-summary', text: `Stack trace (${frames.length} ${frames.length === 1 ? 'frame' : 'frames'})` })],
      () => [el('ol', { class: 'dt-stack' }, items)], open);
    node.classList.add('dt-stack-node');
    return node;
  }

  function stackText(frames) {
    return frames.map(([fn, url, line, column]) => `    at ${fn || '(anonymous)'} (${url}:${line + 1}:${column + 1})`).join('\n');
  }

  /**
   * `console.table(data)` as a table, from the preview of `data`: a row per
   * item, a column per property of the items (or one Value column). Null
   * when the preview has no items.
   */
  function consoleTable(arg) {
    const items = arg?.preview?.properties;
    if (!Array.isArray(items) || items.length === 0) return null;
    const columns = [];
    for (const item of items) {
      for (const p of item.valuePreview?.properties ?? []) if (!columns.includes(p.name) && columns.length < 20) columns.push(p.name);
    }
    const valueColumn = items.some((item) => !item.valuePreview);
    const cell = (p) => el('td', {}, p ? previewValue(p) : '');
    return el('table', { class: 'dt-console-table' },
      el('thead', {}, el('tr', {}, el('th', { text: '(index)' }), columns.map((c) => el('th', {}, masked(c))), valueColumn ? el('th', { text: 'Value' }) : null)),
      el('tbody', {}, items.map((item) => el('tr', {},
        el('td', {}, masked(item.name)),
        columns.map((c) => cell(item.valuePreview?.properties?.find((p) => p.name === c))),
        valueColumn ? (item.valuePreview ? el('td') : cell(item)) : null))),
      arg.preview.overflow ? el('caption', { class: 'dt-note', text: 'More rows were not recorded.' }) : null);
  }

  /** A level's mark: an icon for errors, warnings, info and debug, a dot for logs. */
  function glyph(level, label) {
    const name = { error: 'error', warning: 'warning', info: 'info', debug: 'bug' }[level];
    const props = label ? { role: 'img', 'aria-label': label } : { 'aria-hidden': 'true' };
    if (name) return el('span', { ...props, class: `icon i-${name} dt-glyph-icon ${level}` });
    return el('span', { ...props, class: `dt-glyph ${level}` });
  }

  // <console-context> (extension/test/console-context.test.js)
  // What else happened, mixed in among the messages when its chip is on
  // (src/report/panels.rs, console_events): page changes, failed requests,
  // and the person's steps with the video's start. Failed requests are on
  // unless the address says otherwise: ?context=page,activity, or none.
  const CONTEXT = [['page', 'Page navigations'], ['failed', 'Network errors'], ['activity', 'User activity']];
  const CONTEXT_DEFAULT = 'failed';

  /** The chips the address's ?context= turns on: the default when it says nothing, or nothing it knows. */
  function contextKinds(value) {
    if (value === 'none') return new Set();
    const kinds = new Set(value.split(',').filter((key) => CONTEXT.some(([k]) => k === key)));
    return kinds.size ? kinds : new Set([CONTEXT_DEFAULT]);
  }

  /** The ?context= value for the chips on: empty for the default, `none` for none. */
  function contextParam(kinds) {
    const keys = CONTEXT.map(([key]) => key).filter((key) => kinds.has(key));
    if (keys.join(',') === CONTEXT_DEFAULT) return '';
    return keys.length ? keys.join(',') : 'none';
  }

  /** The chip an event comes under: the video's start goes with the steps. */
  const chipOf = (event) => (event.kind === 'video' ? 'activity' : event.kind);

  /**
   * Whether a console message only says again what failed requests' rows
   * show: Chrome's network message ("Failed to load resource"), not a
   * problem of the page's, every repeat of it naming a request whose row is
   * in the list (`shownRequests`), while no search runs (a search finds it).
   */
  function repeatsFailedRows(group, shownRequests, query) {
    const { row } = group;
    if (query !== '' || row.source !== 'network' || row.problem) return false;
    return group.repeats.every((r) => r.request && shownRequests.has(r.request));
  }

  /** Two lists, each in time order by `atOf`, as one; at the same moment `b`'s come first. */
  function mergeByTime(a, b, atOf) {
    const out = new Array(a.length + b.length);
    let i = 0;
    let j = 0;
    let k = 0;
    while (i < a.length && j < b.length) out[k++] = atOf(b[j]) <= atOf(a[i]) ? b[j++] : a[i++];
    while (i < a.length) out[k++] = a[i++];
    while (j < b.length) out[k++] = b[j++];
    return out;
  }
  // </console-context>

  // <fit-chips> (extension/test/fit-chips.test.js)
  /** Names, else names closer together, else icons, else more lines: whichever first fits the row's width. */
  function fitChips(row) {
    row.classList.remove('compact', 'icons', 'wrap');
    if (row.scrollWidth <= row.clientWidth) return 'names';
    row.classList.add('compact');
    if (row.scrollWidth <= row.clientWidth) return 'compact';
    row.classList.add('icons');
    if (row.scrollWidth <= row.clientWidth) return 'icons';
    row.classList.add('wrap');
    return 'wrap';
  }
  // </fit-chips>

  /** An event's mark: how the page changed, what the person did. */
  function eventIcon(event) {
    if (event.kind === 'page') return { back: 'i-arrow-back', forward: 'i-arrow-forward', reload: 'i-sync-alt' }[event.how] ?? 'i-link';
    if (event.kind === 'failed') return 'i-cloud-off';
    if (event.kind === 'video') return 'i-play';
    return { input: 'i-keyboard', submit: 'i-ads-click' }[event.act] ?? 'i-mouse';
  }
  const CONTEXT_ICONS = { page: 'i-link', failed: 'i-cloud-off', activity: 'i-mouse' };
  const EVENT_NAMES = { page: 'Page navigation', failed: 'Network error', activity: 'User activity', video: 'Video' };

  function consolePanel(root, data) {
    const rows = data.rows;
    // Messages logged again and again in a row show once, with a count.
    const groups = [];
    for (const row of rows) {
      const last = groups[groups.length - 1];
      const same = last && last.row.level === row.level && last.row.text === row.text && last.row.kind === row.kind
        && JSON.stringify(last.row.loc) === JSON.stringify(row.loc) && targetText(last.row.target) === targetText(row.target) && last.row.depth === row.depth && !row.kind.startsWith('startGroup');
      if (same) last.repeats.push(row);
      // A console.group starts open, groupCollapsed closed.
      else groups.push({ row, repeats: [row], open: row.kind === 'startGroup' ? true : row.kind === 'startGroupCollapsed' ? false : undefined });
    }
    // The events the chips can mix in, each a row of its own, in time order
    // with the messages.
    const events = (data.events ?? []).map((event) => ({ event, repeats: [] }));
    const all = mergeByTime(groups, events, (group) => (group.event ?? group.row).at);
    // Chrome's "Failed to load resource" says again what a failed request's
    // row says: while those rows show, it is left out.
    const failedShown = new Set(events.filter((g) => g.event.request).map((g) => g.event.request));
    // Errors are the page's own (row.problem), as the header and the tab
    // count them: Chrome's "Failed to load resource" for a request that
    // failed is the Network pane's to count, under no level here.
    const levelOf = (row) => (row.level === 'error' && !row.problem ? null : row.level);
    const counts = Object.fromEntries(LEVELS.map(([key]) => [key, 0]));
    for (const row of rows) {
      const level = levelOf(row);
      if (level) counts[level] = (counts[level] ?? 0) + 1;
    }
    // The filters the address asks for, of those that apply.
    const state = { levels: new Set(param('level').split(',').filter((key) => counts[key] > 0)), query: param('messages'), context: contextKinds(param('context')) };

    const search = el('input', { type: 'search', class: 'dt-input dt-input-bare', placeholder: 'Filter', title: 'By message, source or stack', 'aria-label': 'Filter console messages', value: state.query || null });
    // Only the levels this session has.
    const chips = LEVELS.filter(([key]) => counts[key] > 0).map(([key, label]) => el('button', {
      type: 'button', class: `dt-chip dt-level-${key}`, 'data-level': key, 'aria-pressed': String(state.levels.has(key)),
      title: `${label}: ${num(counts[key])}`,
    }, glyph(key), el('span', { class: 'dt-chip-label', text: label })));
    // Only the kinds of event this session has.
    const contextChips = CONTEXT.filter(([key]) => events.some((g) => chipOf(g.event) === key)).map(([key, label]) => el('button', {
      type: 'button', class: 'dt-chip', 'data-context': key, 'aria-pressed': String(state.context.has(key)), title: `Show ${label.toLowerCase()} among the messages`,
    }, el('span', { class: `icon ${CONTEXT_ICONS[key]} dt-glyph-icon`, 'aria-hidden': 'true' }), el('span', { class: 'dt-chip-label', text: label })));
    const shown = el('span', { class: 'dt-shown num', 'aria-live': 'polite' });
    // As the Network pane's: a grey band with the search, then a row with
    // what to mix in on the left and the levels on the right.
    const band = el('div', { class: 'dt-band' },
      el('span', { class: 'icon i-search dt-band-icon', 'aria-hidden': 'true' }),
      search,
      shown);
    const chipRow = chips.length || contextChips.length ? el('div', { class: 'dt-chip-row' },
      contextChips.length ? el('div', { class: 'dt-chips', role: 'group', 'aria-label': 'Show among the messages' }, contextChips) : null,
      chips.length ? el('div', { class: 'dt-chips dt-levels', role: 'group', 'aria-label': 'Levels' }, chips) : null) : null;
    const toolbar = el('div', { class: 'dt-toolbar dt-toolbar-stack' }, band, chipRow);
    // The chips with their names when they fit on one line, their icons
    // when only those fit, and on more lines when not even those do: no
    // chip is ever out of sight. Measured when the pane's width changes.
    // Measured at the next frame, not in the observer's callback: wrapping
    // changes the height of the box it watches.
    let chipWidth = -1;
    let chipFrame = 0;
    if (chipRow) {
      new ResizeObserver(() => {
        if (root.clientWidth === chipWidth || root.clientWidth === 0 || chipFrame) return;
        chipFrame = requestAnimationFrame(() => {
          chipFrame = 0;
          chipWidth = root.clientWidth;
          fitChips(chipRow);
        });
      }).observe(root);
    }
    // Only the messages in sight are in the page; heights are measured, as
    // a message can be several lines, and grows when an object or stack opens.
    const messages = virtualList({ build: (group) => (group.event ? buildEvent(group) : buildEntry(group)), estimate: () => 27, measure: true, keep: (group) => group.touched || group.selected, active: () => all.find((g) => g.selected) ?? null, covered: () => toolbar.offsetHeight });
    const log = el('div', { class: 'dt-log', role: 'grid', 'aria-label': 'Console messages', 'aria-readonly': 'true' }, messages.element);
    root.replaceChildren(toolbar, log);
    const byId = new Map();

    const buildEntry = (group) => {
      const { row } = group;
      const message = el('div', { class: 'dt-msg' });
      if (row.kind === 'exception') {
        // The text holds the message, and its stack when Chrome gave one as text.
        const [first, ...more] = row.text.split('\n');
        message.append(masked(first, 'dt-error-text'));
        if (!row.stack.length && more.length) message.append(el('pre', { class: 'dt-pre dt-error-text' }, masked(more.join('\n'))));
      } else if (row.source === 'browser' || row.source === 'network' || row.args.length === 0) {
        message.append(masked(row.text));
      } else if (row.kind === 'table' && consoleTable(row.args[0])) {
        message.append(consoleTable(row.args[0]));
      } else {
        if (row.kind === 'assert') message.append('Assertion failed: ');
        if (row.kind === 'trace') message.append('console.trace() ');
        message.append(formatArgs(row.args));
      }
      if (row.cut) message.append(el('span', { class: 'dt-note', text: ' (cut at 4,000 characters)' }));
      const isGroup = row.kind === 'startGroup' || row.kind === 'startGroupCollapsed';
      // Errors, warnings and traces show their stack; other messages on a
      // click on their source.
      const stackShown = row.level === 'error' || row.level === 'warning' || ['trace', 'assert', 'exception'].includes(row.kind);
      const stackOnDemand = !stackShown && row.stack.length > 0;
      const where = row.loc && row.loc[0] ? [`${row.loc[0]}:${row.loc[1] + 1}:${row.loc[2] + 1}`, `${fileOf(row.loc[0])}:${row.loc[1] + 1}`] : null;
      let loc = null;
      if (row.request) {
        loc = el('a', { class: 'jump dt-loc', href: `#${row.request}`, title: 'Show the request in Network' }, 'Show request');
      } else if (where && stackOnDemand) {
        loc = el('button', { type: 'button', class: 'dt-loc dt-loc-button', title: `${where[0]}. Show the stack`, 'aria-expanded': 'false' }, masked(tail(where[1])));
      } else if (where) {
        loc = el('span', { class: 'dt-loc', title: where[0] }, masked(tail(where[1])));
      }
      const entry = el('div', {
        // Chrome's "Failed to load resource" for a failed request is the
        // Network pane's problem: shown plainly, with a mark of its own.
        class: `dt-entry level-${levelOf(row) ?? 'request-failed'}${row.problem ? ' problem' : ''}${isGroup ? ' group' : ''}`,
        id: row.id,
        'data-at': row.at,
        role: 'listitem',
        'data-depth': row.depth,
        style: row.depth ? `--depth:${row.depth}` : null,
      },
      el('span', { role: 'gridcell', class: 'dt-cell' }, timeButton(row.at)),
      el('span', { role: 'gridcell', class: 'dt-cell' }, levelOf(row) ? glyph(row.level, LEVEL_NAMES[row.level] ?? row.level) : el('span', { role: 'img', 'aria-label': 'Failed request', class: 'icon i-cloud-off dt-glyph-icon request-failed' })),
      el('div', { class: 'dt-entry-main', role: 'gridcell' },
        el('div', { class: 'dt-entry-line' },
          group.repeats.length > 1 ? el('span', { class: 'dt-repeat num', title: `Logged ${group.repeats.length} times in a row, from ${clock(row.at)} to ${clock(group.repeats[group.repeats.length - 1].at)}`, text: String(group.repeats.length) }) : null,
          message),
        row.stack.length && stackShown ? stackView(row.stack, row.kind === 'exception' || row.kind === 'trace') : null),
      el('div', { class: 'dt-entry-side', role: 'gridcell' },
        row.source !== 'page' ? el('span', { class: 'dt-badge', text: row.kind === 'exception' ? 'uncaught' : row.kind }) : null,
        targetTag(row.target),
        loc,
        copyButton('', () => [row.text, stackText(row.stack)].filter(Boolean).join('\n'), 'Message copied', 'button ghost sm icon-only dt-copy')));
      if (isGroup) {
        const toggle = el('button', { type: 'button', class: 'dt-group-toggle', 'aria-expanded': String(Boolean(group.open)), 'aria-label': 'Show the messages in this group' });
        entry.querySelector('.dt-entry-line').prepend(toggle);
        toggle.addEventListener('click', () => {
          group.open = !group.open;
          toggle.setAttribute('aria-expanded', String(group.open));
          apply();
        });
      }
      if (loc?.classList.contains('dt-loc-button')) {
        let stack = null;
        loc.addEventListener('click', () => {
          if (!stack) {
            stack = stackView(row.stack, true);
            entry.querySelector('.dt-entry-main').append(stack);
          } else {
            stack.hidden = !stack.hidden;
          }
          loc.setAttribute('aria-expanded', String(!stack.hidden));
        });
      }
      entry.setAttribute('role', 'row');
      entry.tabIndex = group.selected ? 0 : -1;
      entry.classList.toggle('selected', Boolean(group.selected));
      // Something opened in it stays open while it is out of sight.
      entry.addEventListener('click', () => {
        group.touched = true;
      });
      return entry;
    };
    /**
     * An event's row: a failed request opens in the Network pane, a page
     * change or a step shows its moment in the player, as the Steps pane's
     * rows do.
     */
    const buildEvent = (group) => {
      const { event } = group;
      const opens = Boolean(event.request) || hasMedia();
      const entry = el('div', {
        class: `dt-entry dt-event event-${event.kind}${opens ? ' opens' : ''}`,
        'data-at': event.at,
        role: 'row',
      },
      el('span', { role: 'gridcell', class: 'dt-cell' }, timeButton(event.at)),
      el('span', { role: 'gridcell', class: 'dt-cell' }, el('span', { role: 'img', 'aria-label': EVENT_NAMES[event.kind] ?? event.kind, class: `icon ${eventIcon(event)} dt-glyph-icon event-${event.kind}` })),
      el('div', { class: 'dt-entry-main', role: 'gridcell' }, el('div', { class: 'dt-entry-line' }, el('div', { class: 'dt-msg' }, masked(event.text)))),
      el('div', { class: 'dt-entry-side', role: 'gridcell' },
        event.request ? el('a', { class: 'jump dt-loc', href: `#${event.request}`, title: 'Show the request in Network' }, 'Show request') : null));
      entry.tabIndex = group.selected ? 0 : -1;
      entry.classList.toggle('selected', Boolean(group.selected));
      entry.addEventListener('click', (click) => {
        // The time seeks by itself (templates/report.js).
        if (click.target.closest('button')) return;
        choose(group, 'nearest');
        if (event.request) {
          click.preventDefault();
          openRequest(event.request);
        } else if (hasMedia()) {
          window.stepcast?.seek(event.at, { row: entry });
        }
      });
      return entry;
    };
    for (const group of groups) for (const r of group.repeats) byId.set(r.id, group);

    const haystack = (group) => {
      if (group.haystack === undefined && group.event) {
        group.haystack = group.event.text.toLowerCase();
      } else if (group.haystack === undefined) {
        const row = group.row;
        group.haystack = [row.text, row.loc?.[0] ?? '', targetText(row.target), ...row.stack.map((f) => `${f[0]} ${f[1]}`)].join('\n').toLowerCase();
      }
      return group.haystack;
    };

    let view = all;
    /** The filters as the query keeps them; `dropHash` when the reader set them. */
    const saveParams = (dropHash = false) => setParams({ level: [...state.levels].join(','), messages: state.query.trim(), context: contextParam(state.context) }, dropHash);
    /** Filters and draws the list; `byUser` when the reader changed a filter. */
    const apply = (byUser = false) => {
      const q = state.query.trim().toLowerCase();
      let count = 0;
      let total = rows.length;
      const list = [];
      // Closed groups hide what is nested deeper than them, until a message at their depth or above.
      let hiddenBelow = Infinity;
      const shownRequests = state.context.has('failed') ? failedShown : new Set();
      for (const group of all) {
        // An event shows with its chip, whatever the levels, and leaves the
        // console's groups be; with its chip on it counts among the rows.
        if (group.event) {
          if (!state.context.has(chipOf(group.event))) continue;
          total += 1;
          if (q === '' || haystack(group).includes(q)) {
            list.push(group);
            count += 1;
          }
          continue;
        }
        const { row } = group;
        if (row.depth <= hiddenBelow) hiddenBelow = Infinity;
        const inClosed = row.depth > hiddenBelow;
        const repeated = repeatsFailedRows(group, shownRequests, q);
        const show = !inClosed && !repeated && (state.levels.size === 0 || state.levels.has(levelOf(row))) && (q === '' || haystack(group).includes(q));
        if (show) {
          list.push(group);
          count += group.repeats.length;
        }
        if ((group.open === false) && hiddenBelow === Infinity && !inClosed) hiddenBelow = row.depth;
      }
      view = list;
      // A count only when it says something: a filter is on, or the list is cut short.
      const filtered = state.levels.size > 0 || q !== '';
      shown.textContent = filtered ? `Showing ${num(count)} of ${num(total)}` : data.total > rows.length ? `Listing ${num(rows.length)} of ${num(data.total)}` : '';
      saveParams(byUser);
      messages.setItems(view);
      playback?.refresh();
    };
    const paneBox = root.closest('.panel') ?? root;
    // When the pane box scrolls itself (beside the player), the details are
    // as tall as it; otherwise as the window (panels.css).
    new ResizeObserver(() => {
      // Beside the player, or widened under it, the panel has the window's
      // height and its pane scrolls (templates/report.html).
      // Narrower, the list has a box as high as the window (panels.css).
      const bound = parseFloat(getComputedStyle(paneBox).maxHeight);
      const scrolls = paneBox.matches('.with-media > .devtools > .panel') && matchMedia('(min-width: 1100px)').matches && paneBox.clientHeight > 0;
      if (scrolls) root.style.setProperty('--dt-view-h', `${paneBox.clientHeight}px`);
      else if (bound > 0) root.style.setProperty('--dt-view-h', `${bound}px`);
      else root.style.removeProperty('--dt-view-h');
    }).observe(paneBox);
    const registerRows = () => window.stepcast?.registerPanel(paneBox.id, paneBox, []);
    let playback = null;

    /** Marks `group` as the message chosen, and brings it into sight. */
    const choose = (group, align) => {
      for (const g of all) {
        if (!g.selected) continue;
        g.selected = false;
        const node = messages.nodeOf(g);
        if (node) {
          node.classList.remove('selected');
          node.tabIndex = -1;
        }
      }
      group.selected = true;
      messages.scrollToIndex(messages.indexOf(group), align);
      messages.render();
      const node = messages.nodeOf(group);
      if (node) {
        node.classList.add('selected');
        node.tabIndex = 0;
      }
      return node;
    };
    log.addEventListener('keydown', (event) => {
      const moves = { ArrowDown: 1, ArrowUp: -1, Home: -Infinity, End: Infinity };
      if (!(event.key in moves) || event.target.closest('input, select, textarea, button, a') || view.length === 0) return;
      const at = view.findIndex((g) => g.selected);
      const step = moves[event.key];
      const next = Math.min(view.length - 1, Math.max(0, Number.isFinite(step) ? at + step : step > 0 ? view.length - 1 : 0));
      event.preventDefault();
      choose(view[next], 'nearest')?.focus({ preventScroll: true });
    });

    toolbar.addEventListener('click', (event) => {
      const chip = event.target.closest('.dt-chip');
      if (!chip) return;
      if (chip.dataset.context) {
        const kind = chip.dataset.context;
        if (state.context.has(kind)) state.context.delete(kind);
        else state.context.add(kind);
        chip.setAttribute('aria-pressed', String(state.context.has(kind)));
        apply(true);
        return;
      }
      const key = chip.dataset.level;
      if (state.levels.has(key)) state.levels.delete(key);
      else state.levels.add(key);
      chip.setAttribute('aria-pressed', String(state.levels.has(key)));
      apply(true);
    });
    search.addEventListener('input', debounced(() => {
      state.query = search.value;
      apply(true);
    }, rows.length));
    apply();
    playback = followPlayback(paneBox, messages, (group) => (group.event ?? group.row).at, () => true);

    return {
      reveal(id) {
        const group = byId.get(id);
        if (!group) return false;
        if (messages.indexOf(group) < 0) {
          state.levels.clear();
          state.query = '';
          search.value = '';
          for (const c of chips) c.setAttribute('aria-pressed', 'false');
          for (const g of groups) {
            if (g.open !== false) continue;
            g.open = true;
            g.node?.querySelector('.dt-group-toggle')?.setAttribute('aria-expanded', 'true');
          }
          apply();
        }
        // Chrome's message for a failed request, left out for the request's own row.
        if (messages.indexOf(group) < 0 && state.context.delete('failed')) {
          for (const c of contextChips) c.setAttribute('aria-pressed', String(state.context.has(c.dataset.context)));
          apply();
        }
        bringIntoView(paneBox);
        choose(group, 'center');
        return true;
      },
      registerRows,
      saveParams,
    };
  }

  // ── Mounting ──

  /** The data the report packed for a panel: gzip-compressed JSON in base64. */
  async function unpack(source) {
    const packed = source.textContent.trim();
    let bytes;
    if (typeof Uint8Array.fromBase64 === 'function') {
      bytes = Uint8Array.fromBase64(packed);
    } else {
      const text = atob(packed);
      bytes = new Uint8Array(text.length);
      for (let i = 0; i < text.length; i += 1) bytes[i] = text.charCodeAt(i);
    }
    const stream = new Blob([bytes]).stream().pipeThrough(new DecompressionStream('gzip'));
    return JSON.parse(await new Response(stream).text());
  }

  /** Response bodies the report wrote once each go back into their entries. */
  function restoreBodies(data) {
    const bodies = data.bodies ?? [];
    for (const entry of data.har?.log?.entries ?? []) {
      const content = entry.response?.content;
      if (content && content._bodyRef !== undefined) {
        content.text = bodies[content._bodyRef] ?? '';
        delete content._bodyRef;
      }
    }
    delete data.bodies;
    return data;
  }

  /**
   * Each panel is unpacked and drawn the first time its pane shows, or when
   * the page is idle, whichever comes first: opening a report waits for
   * neither. One that cannot be read says so and leaves the other be.
   */
  const panels = new Map();
  const roots = Array.from(document.querySelectorAll('[data-stepcast-panel]'));
  const mountOf = new Map();
  const mount = (root) => {
    if (!mountOf.has(root)) {
      mountOf.set(root, (async () => {
        const source = document.getElementById(root.dataset.source);
        if (!source) return null;
        const kind = root.dataset.stepcastPanel;
        const started = performance.now();
        try {
          const data = restoreBodies(await unpack(source));
          // The packed text is not needed again.
          source.textContent = '';
          const panel = kind === 'network' ? networkPanel(root, data) : kind === 'console' ? consolePanel(root, data) : null;
          if (!panel) return null;
          panels.set(kind, { kind, root, panel });
          performance.measure(`stepcast ${kind}`, { start: started, end: performance.now() });
          whenReady(() => panel.registerRows());
          return panels.get(kind);
        } catch (error) {
          console.error(`stepcast: the ${kind} pane could not be drawn`, error);
          root.textContent = 'The report data could not be read: this browser may be too old to open it.';
          return null;
        }
      })());
    }
    return mountOf.get(root);
  };
  const rootOf = (kind) => roots.find((root) => root.dataset.stepcastPanel === kind);
  for (const root of roots) {
    const pane = root.closest('.panel');
    // Shown now (no tabs, or its tab open), or the moment its tab opens.
    if (!pane || !pane.hidden) {
      mount(root);
      continue;
    }
    const watch = new MutationObserver(() => {
      if (!pane.hidden) {
        watch.disconnect();
        mount(root);
      }
    });
    watch.observe(pane, { attributes: true, attributeFilter: ['hidden'] });
    (window.requestIdleCallback ?? ((fn) => setTimeout(fn, 200)))(() => mount(root), { timeout: 3000 });
  }

  /** Opens a request in the Network pane, as a link to it does. */
  const openRequest = (id) => {
    if (location.hash === `#${id}`) reveal();
    else location.hash = id;
  };

  /** Opens the request or console message the address points to, in its pane. */
  const reveal = async () => {
    const id = location.hash.slice(1);
    if (!/^(request|console)-\d+$/.test(id)) return;
    const root = rootOf(id.startsWith('request') ? 'network' : 'console');
    const mounted = root && (await mount(root));
    if (!mounted) return;
    const section = root.closest('.panel');
    if (section) window.stepcast?.selectPane(section.id);
    mounted.panel.reveal(id);
  };

  whenReady(() => {
    // Back may bring an older query with its hash: write the filters shown
    // into it again.
    const followHistory = async () => {
      await reveal();
      for (const { panel } of panels.values()) panel.saveParams();
    };
    window.addEventListener('hashchange', followHistory);
    window.addEventListener('popstate', followHistory);
    reveal();
  });
})();
