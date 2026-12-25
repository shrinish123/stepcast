(() => {
  // Plays the page replay with rrweb's replayer, and keeps it in step with
  // the steps list through report.js: a step's time plays the replay from
  // just before it, and the step the replay is at is marked while it plays.
  const panel = document.getElementById('replay');
  const packed = document.getElementById('replay-events');
  if (!panel || !packed || typeof rrwebReplay === 'undefined') {
    return;
  }
  const stage = panel.querySelector('.replay-stage');
  const controls = panel.querySelector('.replay-controls');
  const status = panel.querySelector('.replay-status');
  const playButton = panel.querySelector('.replay-play');
  const playLabel = playButton.querySelector('.replay-play-label');
  const playIcon = playButton.querySelector('.icon');
  const seek = panel.querySelector('.replay-seek');
  const clock = panel.querySelector('.replay-time');
  const speed = panel.querySelector('.replay-speed');
  const marks = panel.querySelector('.replay-marks');
  // When recording started, in ms since the epoch, as rrweb times its events;
  // the steps are timed from it.
  const recordingStart = Number(panel.dataset.start) || 0;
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
    // Fitted in the next frame, not in the observer's callback: the stage's
    // new height changes the boxes around it, which have observers too.
    let fitting = 0;
    new ResizeObserver(() => {
      cancelAnimationFrame(fitting);
      fitting = requestAnimationFrame(fit);
    }).observe(stage);

    // Where the replay is, and where a step is in it, in ms from its start.
    const toReplay = (at) => at + recordingStart - startTime;
    const fromReplay = (offset) => offset + startTime - recordingStart;
    const rows = Array.from(document.querySelectorAll('.timeline li[data-at]'), (row) => ({
      row,
      offset: toReplay(Number(row.dataset.at)),
    })).filter(({ offset }) => Number.isFinite(offset));
    // report.js marks the step the replay is at; until it takes the player, nothing does.
    const player = { moved: () => {} };

    // A mark under the position bar for each step, note and problem.
    const problems = [];
    /** The row with the details of a problem step (a request, an error), if any. */
    const linkedRow = (row) => {
      const hash = row.querySelector('a.jump')?.hash;
      return hash ? document.getElementById(hash.slice(1)) : null;
    };
    /**
     * A click on a mark shows its row and plays it: in the pane in sight
     * when a problem's details are there (the failed request in Network,
     * the error in Console), else in the steps. Problems at the same spot
     * share one mark to click, so any of them whose details are in the pane
     * in sight is taken.
     */
    const choose = (row, offset) => {
      const api = window.stepcast;
      if (!api) {
        return;
      }
      const pane = api.pane();
      const box = pane && pane !== 'steps' ? document.getElementById(pane) : null;
      if (box && row.classList.contains('problem')) {
        const near = Math.max(totalTime, 1) / 200;
        // The clicked mark's own problem first, then the others at its spot.
        const candidates = [{ row, offset }, ...problems.filter((other) => other.row !== row)];
        for (const other of candidates) {
          const linked = Math.abs(other.offset - offset) <= near ? linkedRow(other.row) : null;
          if (linked && box.contains(linked)) {
            api.selectRow(linked);
            if (linked.dataset.at === undefined) {
              api.seek(Number(other.row.dataset.at), { row: other.row });
            }
            return;
          }
        }
      }
      api.selectRow(row);
    };
    for (const { row, offset } of rows) {
      if (!row.matches('.step, .note, .problem') || offset < 0 || offset > totalTime) {
        continue;
      }
      // A problem's mark is a button, so it can be reached from the
      // keyboard; a step's is only drawn (the step's row does the same).
      const problem = row.classList.contains('problem');
      const mark = document.createElement(problem ? 'button' : 'span');
      mark.className = problem ? 'replay-mark problem' : 'replay-mark';
      mark.style.left = `${(offset / Math.max(totalTime, 1)) * 100}%`;
      mark.title = row.querySelector('.row-title')?.textContent ?? '';
      if (problem) {
        mark.type = 'button';
        mark.setAttribute('aria-label', `Show ${mark.title || 'the problem'} at ${format(offset)}`);
      } else {
        mark.setAttribute('aria-hidden', 'true');
      }
      mark.addEventListener('click', () => choose(row, offset));
      if (problem) {
        problems.push({ row, offset });
      }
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
      const now = playing();
      playLabel.textContent = now ? 'Pause' : 'Play';
      playIcon.classList.toggle('i-play', !now);
      playIcon.classList.toggle('i-pause', now);
    };
    let frame = 0;
    const follow = () => {
      const offset = replayer.getCurrentTime();
      show(offset);
      player.moved(fromReplay(offset), playing());
      frame = playing() ? requestAnimationFrame(follow) : 0;
    };
    const play = (offset) => {
      replayer.play(Math.min(Math.max(offset, 0), totalTime));
      setButton();
      cancelAnimationFrame(frame);
      frame = requestAnimationFrame(follow);
    };
    const pauseAt = (offset) => {
      const at = Math.min(Math.max(offset, 0), totalTime);
      replayer.pause(at);
      setButton();
      show(at);
      player.moved(fromReplay(at), false);
    };

    replayer.on('finish', () => {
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

    // A step plays the replay from just before it, so it shows the step
    // happen; out of sight, the replay waits at the step's moment.
    player.show = (at, inSight) => {
      const offset = toReplay(at);
      if (inSight) {
        play(offset - LEAD_MS);
      } else {
        pauseAt(offset);
      }
    };
    player.now = () => fromReplay(replayer.getCurrentTime());
    player.pause = () => {
      replayer.pause();
      setButton();
    };

    status.textContent = '';
    controls.hidden = false;
    pauseAt(0);
    panel.dispatchEvent(new CustomEvent('stepcast:player', { bubbles: true, detail: player }));
  };

  unpack(packed.textContent).then(start).catch((error) => {
    status.textContent = `The replay could not be played: ${error.message}`;
  });
})();
