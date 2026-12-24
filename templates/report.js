(() => {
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
    const section = target?.closest('section');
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

  // The video beside the steps. A step's time, or a click on its row, shows
  // that moment, and the step on screen is marked while the video plays.
  const video = document.getElementById('session-video');
  if (video) {
    // When the video's first frame was recorded, in ms after the recording started.
    const offset = Number(video.dataset.offset) || 0;
    const rows = Array.from(document.querySelectorAll('.timeline li[data-at]'));
    const times = rows.map((row) => Number(row.dataset.at));

    // The recorder writes no length into the file, so the browser learns it
    // only once it has read to the end. A seek far past the end makes it
    // look; a seek asked for meanwhile waits for that.
    let measuring = false;
    let wanted = null;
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
    const seek = (at) => {
      const time = Math.max(0, (at - offset) / 1000);
      if (measuring) {
        wanted = time;
      } else {
        video.currentTime = time;
      }
    };

    // The last step at or before the moment on screen.
    const shownAt = () => {
      const now = offset + video.currentTime * 1000;
      let low = 0;
      let high = times.length;
      while (low < high) {
        const middle = (low + high) >> 1;
        if (times[middle] <= now) {
          low = middle + 1;
        } else {
          high = middle;
        }
      }
      return rows[low - 1] ?? null;
    };
    let current = null;
    const mark = () => {
      const row = measuring ? null : shownAt();
      if (row === current) {
        return;
      }
      current?.classList.remove('current');
      current?.removeAttribute('aria-current');
      current = row;
      current?.classList.add('current');
      current?.setAttribute('aria-current', 'step');
    };
    video.addEventListener('seeked', () => {
      if (measuring) {
        measuring = false;
        video.currentTime = wanted ?? 0;
        wanted = null;
      }
      mark();
    });
    video.addEventListener('timeupdate', mark);

    document.querySelector('.timeline')?.addEventListener('click', (event) => {
      const row = event.target.closest('li[data-at]');
      // Links and the screenshot buttons do their own thing.
      if (!row || (event.target.closest('a, button') && !event.target.closest('.seek'))) {
        return;
      }
      seek(Number(row.dataset.at));
    });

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
})();
