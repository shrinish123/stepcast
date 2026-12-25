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

  // Marks the tab of the section the address points into.
  const tabs = Array.from(document.querySelectorAll('.tabs a'));
  const markTab = () => {
    const target = location.hash ? document.getElementById(location.hash.slice(1)) : null;
    // The replay and the video are under one link.
    const section = target?.closest('#media') ?? target?.closest('section');
    for (const tab of tabs) {
      if (section && tab.hash === `#${section.id}`) {
        tab.setAttribute('aria-current', 'true');
      } else {
        tab.removeAttribute('aria-current');
      }
    }
  };

  // Opens the row the address points to, even if a filter hid it. A
  // timeline row (a screenshot an unchanged one links to) is only shown.
  const reveal = () => {
    markTab();
    const row = location.hash ? document.getElementById(location.hash.slice(1)) : null;
    if (!row || (row.tagName !== 'TR' && row.tagName !== 'LI')) {
      return;
    }
    if (row.hidden) {
      filterOf(row)?.set(false);
    }
    const details = row.querySelector('details');
    if (details) {
      details.open = true;
    }
    row.scrollIntoView({ block: 'center' });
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
    }
  });
  window.addEventListener('hashchange', reveal);
  reveal();

  // The replay and the video beside the steps. A click on a step's row, or
  // on its time, shows that moment in each of them, and the step on screen
  // is marked as the one in sight plays. With both, a switch above them
  // shows one at a time, at the moment the other was at. Each is a player
  // the panel holds: show(at, inSight), now() and pause(), with `at` in ms
  // after the recording started; it tells where it is with moved(). The
  // video's player is below; the replay's comes from replay.js, with a
  // `stepcast:player` event, once its events are unpacked.
  const media = document.getElementById('media');
  if (media) {
    const steps = document.getElementById('steps');
    const rows = Array.from(document.querySelectorAll('.timeline li[data-at]'));
    const times = rows.map((row) => Number(row.dataset.at));
    const panels = Array.from(media.querySelectorAll(':scope > .panel'));
    const mediaTabs = Array.from(media.querySelectorAll('.media-tab'));
    const players = new Map();
    // The panel in sight; without the switch, every panel is.
    let shown = panels[0]?.id ?? null;
    // The moment a step asked for, for a player that comes later.
    let wanted = null;
    let current = null;
    // A step chosen from the list stays marked until the player gets to it,
    // as the replay plays from a moment before it.
    let pinnedUntil = null;

    // The last step at or before `at`.
    const rowAt = (at) => {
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
      return rows[low - 1] ?? null;
    };

    /** Marks `row`, keeping it in sight in the steps list when that scrolls on its own. */
    const mark = (row, follow) => {
      if (row === current) {
        return;
      }
      current?.classList.remove('current');
      current?.removeAttribute('aria-current');
      current = row;
      if (!current) {
        return;
      }
      current.classList.add('current');
      current.setAttribute('aria-current', 'step');
      if (follow && steps && steps.scrollHeight > steps.clientHeight) {
        const top = current.offsetTop - steps.offsetTop;
        if (top < steps.scrollTop || top + current.offsetHeight > steps.scrollTop + steps.clientHeight) {
          steps.scrollTo({ top: top - steps.clientHeight / 3, behavior: 'smooth' });
        }
      }
    };

    /**
     * A player is at `at`, `playing` or not (it was moved, or paused). Only
     * the one in sight moves the mark, and it keeps the step in sight as it
     * plays. A pinned step stays marked while the player plays up to it, or
     * stands at its moment (another step may share it).
     */
    const moved = (id, at, playing) => {
      if (id !== shown || !Number.isFinite(at)) {
        return;
      }
      if (pinnedUntil !== null) {
        const before = playing ? at < pinnedUntil : Math.abs(at - pinnedUntil) <= 0.5;
        if (before) {
          return;
        }
        pinnedUntil = null;
      }
      mark(rowAt(at), playing);
    };

    const register = (id, player) => {
      if (!id || players.has(id)) {
        return;
      }
      players.set(id, player);
      player.moved = (at, playing) => moved(id, at, playing);
      // A step chosen before this player came is shown, paused.
      if (wanted !== null) {
        player.show(wanted, false);
      } else {
        moved(id, player.now() ?? NaN, false);
      }
    };

    /** Shows the panel `id`, at the moment the one in sight was at. */
    const select = (id) => {
      if (id === shown) {
        return;
      }
      const from = players.get(shown);
      const at = from?.now() ?? null;
      from?.pause();
      shown = id;
      for (const tab of mediaTabs) {
        const selected = tab.getAttribute('aria-controls') === id;
        tab.setAttribute('aria-selected', String(selected));
        tab.tabIndex = selected ? 0 : -1;
      }
      for (const panel of panels) {
        panel.hidden = panel.id !== id;
      }
      if (at !== null) {
        // Also for a player still on its way.
        wanted = at;
        pinnedUntil = null;
        players.get(id)?.show(at, false);
        mark(rowAt(at), false);
      }
    };

    if (mediaTabs.length > 1) {
      for (const panel of panels) {
        panel.setAttribute('role', 'tabpanel');
        const tab = mediaTabs.find((t) => t.getAttribute('aria-controls') === panel.id);
        if (tab) {
          panel.setAttribute('aria-labelledby', tab.id);
        }
        panel.hidden = panel.id !== shown;
      }
      media.querySelector('.media-switch').hidden = false;
      media.addEventListener('click', (event) => {
        const tab = event.target.closest('.media-tab');
        if (tab) {
          select(tab.getAttribute('aria-controls'));
        }
      });
      media.querySelector('.media-switch').addEventListener('keydown', (event) => {
        const at = mediaTabs.findIndex((tab) => tab.getAttribute('aria-controls') === shown);
        const step = { ArrowLeft: mediaTabs.length - 1, ArrowRight: 1 }[event.key];
        let next;
        if (step !== undefined) {
          next = mediaTabs[(at + step) % mediaTabs.length];
        } else if (event.key === 'Home' || event.key === 'End') {
          next = event.key === 'Home' ? mediaTabs[0] : mediaTabs[mediaTabs.length - 1];
        } else {
          return;
        }
        select(next.getAttribute('aria-controls'));
        next.focus();
        event.preventDefault();
      });
    }

    // A section link to a panel the switch hides shows it.
    const showLinked = () => {
      const target = location.hash ? document.getElementById(location.hash.slice(1)) : null;
      if (target && panels.includes(target)) {
        select(target.id);
      }
    };
    window.addEventListener('hashchange', showLinked);
    showLinked();

    media.addEventListener('stepcast:player', (event) => {
      register(event.target.closest('.panel')?.id, event.detail);
    });

    document.querySelector('.timeline')?.addEventListener('click', (event) => {
      const row = event.target.closest('li[data-at]');
      // Links and the screenshot buttons do their own thing.
      if (!row || (event.target.closest('a, button') && !event.target.closest('.seek'))) {
        return;
      }
      const at = Number(row.dataset.at);
      wanted = at;
      pinnedUntil = at;
      mark(row, false);
      for (const [id, player] of players) {
        player.show(at, id === shown);
      }
      // Stacked, the panels are above the list: bring them into sight.
      const box = media.getBoundingClientRect();
      if (box.bottom < 0 || box.top > window.innerHeight) {
        media.scrollIntoView({ block: 'start', behavior: 'smooth' });
      }
    });

    const video = document.getElementById('session-video');
    if (video) {
      // When the video's first frame was recorded, in ms after the recording started.
      const offset = Number(video.dataset.offset) || 0;

      // The recorder writes no length into the file, so the browser learns it
      // only once it has read to the end. A seek far past the end makes it
      // look; a seek asked for meanwhile waits for that.
      let measuring = false;
      let seekTo = null;
      const measure = () => {
        if (video.duration === Infinity && !measuring) {
          measuring = true;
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
