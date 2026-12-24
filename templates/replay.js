(() => {
  // Plays the page replay with rrweb's replayer, and keeps it in step with
  // the steps list: a step's time plays the replay from just before it, and
  // the step the replay is at is marked while it plays.
  const panel = document.getElementById('replay');
  const packed = document.getElementById('replay-events');
  if (!panel || !packed || typeof rrwebReplay === 'undefined') {
    return;
  }
  const stage = panel.querySelector('.replay-stage');
  const controls = panel.querySelector('.replay-controls');
  const status = panel.querySelector('.replay-status');
  const playButton = panel.querySelector('.replay-play');
  const seek = panel.querySelector('.replay-seek');
  const clock = panel.querySelector('.replay-time');
  const speed = panel.querySelector('.replay-speed');
  const marks = panel.querySelector('.replay-marks');
  const steps = document.getElementById('steps');
  // A step plays from a moment before it, so the replay shows it happen.
  const LEAD_MS = 1000;

  /** `ms` as `1:05`, or `1:02:05` past an hour. */
  const format = (ms) => {
    const total = Math.max(0, Math.floor(ms / 1000));
    const [h, m, s] = [Math.floor(total / 3600), Math.floor(total / 60) % 60, total % 60];
    const ss = String(s).padStart(2, '0');
    return h > 0 ? `${h}:${String(m).padStart(2, '0')}:${ss}` : `${m}:${ss}`;
  };

  /** The events, from base64 of gzip-compressed JSON. */
  const unpack = async (base64) => {
    const binary = atob(base64.trim());
    const bytes = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i += 1) {
      bytes[i] = binary.charCodeAt(i);
    }
    const stream = new Blob([bytes]).stream().pipeThrough(new DecompressionStream('gzip'));
    return JSON.parse(await new Response(stream).text());
  };

  const start = (events) => {
    const replayer = new rrwebReplay.Replayer(events, {
      root: stage,
      showWarning: false,
      triggerFocus: false,
      pauseAnimation: true,
      mouseTail: false,
    });
    const { startTime, totalTime } = replayer.getMetaData();
    let viewport = { width: 0, height: 0 };

    // The recorded page keeps its own size, scaled down to fit the panel.
    const fit = () => {
      if (!viewport.width) {
        return;
      }
      const scale = Math.min(1, stage.clientWidth / viewport.width);
      replayer.wrapper.style.transform = `scale(${scale})`;
      stage.style.height = `${Math.ceil(viewport.height * scale)}px`;
    };
    replayer.on('resize', (size) => {
      viewport = size;
      fit();
    });
    new ResizeObserver(fit).observe(stage);

    const rows = steps
      ? Array.from(steps.querySelectorAll('ol.timeline li[data-t]'), (row) => ({
        row,
        offset: Number(row.dataset.t) - startTime,
      })).filter(({ offset }) => Number.isFinite(offset))
      : [];
    let current = null;

    /** Marks the last step at or before `offset`, and keeps it in sight while the replay plays. */
    const markStep = (offset, follow) => {
      let found = null;
      for (const entry of rows) {
        if (entry.offset > offset) {
          break;
        }
        found = entry.row;
      }
      if (found === current) {
        return;
      }
      current?.classList.remove('current');
      current?.removeAttribute('aria-current');
      current = found;
      if (!current) {
        return;
      }
      current.classList.add('current');
      current.setAttribute('aria-current', 'step');
      // Only inside the steps list when it scrolls on its own, beside the replay.
      if (follow && steps.scrollHeight > steps.clientHeight) {
        const top = current.offsetTop - steps.offsetTop;
        if (top < steps.scrollTop || top + current.offsetHeight > steps.scrollTop + steps.clientHeight) {
          steps.scrollTo({ top: top - steps.clientHeight / 3, behavior: 'smooth' });
        }
      }
    };

    // A mark under the position bar for each step, note and problem.
    for (const { row, offset } of rows) {
      if (!row.matches('.step, .note, .problem') || offset < 0 || offset > totalTime) {
        continue;
      }
      const mark = document.createElement('span');
      mark.className = row.classList.contains('problem') ? 'replay-mark problem' : 'replay-mark';
      mark.style.left = `${(offset / Math.max(totalTime, 1)) * 100}%`;
      marks.append(mark);
    }

    let scrubbing = false;
    const show = (offset) => {
      const at = Math.min(Math.max(offset, 0), totalTime);
      if (!scrubbing) {
        seek.value = String(at);
      }
      seek.setAttribute('aria-valuetext', format(at));
      clock.textContent = `${format(at)} / ${format(totalTime)}`;
    };

    const playing = () => replayer.isPlaying();
    const setButton = () => {
      playButton.textContent = playing() ? 'Pause' : 'Play';
    };
    let frame = 0;
    // A step chosen from the list stays marked while the replay plays up to it.
    let pinnedUntil = null;
    const follow = () => {
      const offset = replayer.getCurrentTime();
      show(offset);
      if (pinnedUntil === null || offset >= pinnedUntil) {
        pinnedUntil = null;
        markStep(offset, true);
      }
      frame = playing() ? requestAnimationFrame(follow) : 0;
    };
    const play = (offset) => {
      replayer.play(Math.min(Math.max(offset, 0), totalTime));
      setButton();
      cancelAnimationFrame(frame);
      frame = requestAnimationFrame(follow);
    };
    const pauseAt = (offset) => {
      pinnedUntil = null;
      replayer.pause(Math.min(Math.max(offset, 0), totalTime));
      setButton();
      show(offset);
      markStep(offset, false);
    };

    replayer.on('finish', () => {
      pinnedUntil = null;
      setButton();
      show(totalTime);
    });
    playButton.addEventListener('click', () => {
      if (playing()) {
        replayer.pause();
        setButton();
        return;
      }
      const offset = replayer.getCurrentTime();
      pinnedUntil = null;
      play(offset >= totalTime ? 0 : offset);
    });
    seek.max = String(totalTime);
    let resume = false;
    seek.addEventListener('input', () => {
      if (!scrubbing) {
        resume = playing();
        scrubbing = true;
      }
      pauseAt(Number(seek.value));
    });
    seek.addEventListener('change', () => {
      scrubbing = false;
      if (resume) {
        play(Number(seek.value));
      }
    });
    speed.addEventListener('change', () => replayer.setConfig({ speed: Number(speed.value) }));

    // A step's time plays the replay from just before the step.
    document.addEventListener('click', (event) => {
      const button = event.target.closest('.seek-to');
      const row = button?.closest('li[data-t]');
      if (!row) {
        return;
      }
      const offset = Number(row.dataset.t) - startTime;
      play(offset - LEAD_MS);
      markStep(offset, false);
      pinnedUntil = Math.min(offset, totalTime);
      // Stacked, the replay is above the list: bring it into sight.
      const box = panel.getBoundingClientRect();
      if (box.bottom < 0 || box.top > window.innerHeight) {
        panel.scrollIntoView({ block: 'start', behavior: 'smooth' });
      }
    });

    status.textContent = '';
    controls.hidden = false;
    pauseAt(0);
  };

  unpack(packed.textContent).then(start).catch((error) => {
    status.textContent = `The replay could not be played: ${error.message}`;
  });
})();
