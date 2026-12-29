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
  const SPEEDS = [1, 2, 4, 8];
  const marks = panel.querySelector('.replay-marks');
  // When recording started, in ms since the epoch, as rrweb times its events;
  // the steps are timed from it.
  const recordingStart = Number(panel.dataset.start) || 0;
  // When recording stopped: the player runs to it, holding the page as it
  // last changed, so a step after the page went quiet can be shown.
  const recordingEnd = Number(panel.dataset.end) || 0;
  // When the replay stopped at its size limit, if it did.
  const stoppedAt = Number(panel.dataset.stopped) || null;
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

  // The page's images, fonts and stylesheets came with the replay as
  // `stepcast-asset` events (extension/content/replay-assets.js), by URL.
  // Before rrweb sees the events, each URL the page loaded something from
  // is swapped for its asset, or emptied when there is none, so the report
  // never reaches for the network (its Content-Security-Policy would refuse,
  // and say so in the console, for each one). Each asset becomes one blob:
  // URL, made once: a page that uses an image a thousand times names it a
  // thousand times, and a data: URL there would copy the image each time.
  const ASSET_TAG = 'stepcast-asset';
  // A page whose first snapshot was too large to send (content/replay.js).
  const TOO_LARGE_TAG = 'stepcast-too-large';
  // A transparent pixel, for an image that did not come with the replay: an
  // empty box of its size rather than a broken image and its alt text.
  const BLANK_IMAGE = 'data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7';
  // `url(…)`, quoted or not, escapes included; one of groups 1 to 3 is the URL.
  const CSS_URL = /url\(\s*(?:"((?:[^"\\\n]|\\[0-9A-Fa-f]{1,6}[ \t\r\n\f]?|\\[^\n0-9A-Fa-f])*)"|'((?:[^'\\\n]|\\[0-9A-Fa-f]{1,6}[ \t\r\n\f]?|\\[^\n0-9A-Fa-f])*)'|((?:[^)"'\s\\]|\\[0-9A-Fa-f]{1,6}[ \t\r\n\f]?|\\[^\n0-9A-Fa-f])*))\s*\)/gi;
  const CSS_IMPORT =
    /@import\s+(?:url\(\s*(?:"((?:[^"\\\n]|\\.)*)"|'((?:[^'\\\n]|\\.)*)'|((?:[^)"'\s\\]|\\.)*))\s*\)|"((?:[^"\\\n]|\\.)*)"|'((?:[^'\\\n]|\\.)*)')[^;]*;?/gi;
  const IMAGE_SET = /(?:-webkit-)?image-set\(((?:[^()]|\([^()]*\))*)\)/gi;
  const CSS_STRING = /"((?:[^"\\\n]|\\.)*)"|'((?:[^'\\\n]|\\.)*)'/g;
  const FONT_FACE = /@font-face\s*\{[^}]*\}/gi;
  /** The blob: URLs made for the assets; a blob: URL of the page's is long gone. */
  const ours = new Set();
  /** A URL that loads nothing from elsewhere: a data: URL, an asset's blob: URL, a fragment, or none. */
  const isLocal = (url) => /^\s*(data:|#|$)/i.test(url) || ours.has(url.trim());
  /** A CSS string or URL token's text, its escapes undone (`a\).png` is `a).png`). */
  /** A CSS escape: a hex code point and the space that may end it, or another character. */
  const CSS_ESCAPE = /\\(?:([0-9A-Fa-f]{1,6})[ \t\r\n\f]?|([^\n0-9A-Fa-f]))/g;
  const decodeEscape = (_, hex, c) => {
    if (!hex) {
      return c;
    }
    const code = Number.parseInt(hex, 16);
    return String.fromCodePoint(code === 0 || code > 0x10ffff ? 0xfffd : code);
  };
  const unescape = (text) => text.replace(CSS_ESCAPE, decodeEscape);

  /**
   * The candidates of a srcset, as content/replay-assets.js reads them: a
   * URL ends at whitespace, and commas at its end end the candidate.
   */
  const srcsetCandidates = (srcset) => {
    const candidates = [];
    let i = 0;
    while (i < srcset.length) {
      while (i < srcset.length && /[\s,]/.test(srcset[i])) {
        i += 1;
      }
      let end = i;
      while (end < srcset.length && !/\s/.test(srcset[end])) {
        end += 1;
      }
      let url = srcset.slice(i, end);
      i = end;
      let descriptors = '';
      if (url.endsWith(',')) {
        url = url.replace(/,+$/, '');
      } else {
        let depth = 0;
        const from = i;
        while (i < srcset.length && !(srcset[i] === ',' && depth === 0)) {
          depth += srcset[i] === '(' ? 1 : srcset[i] === ')' ? -1 : 0;
          i += 1;
        }
        descriptors = srcset.slice(from, i).trim();
      }
      if (url) {
        candidates.push({ url, descriptors });
      }
    }
    return candidates;
  };

  /** A blob: URL for base64 `data` of `type`, made once per asset. */
  const blobUrl = (type, data) => {
    const binary = atob(data);
    const bytes = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i += 1) {
      bytes[i] = binary.charCodeAt(i);
    }
    const url = URL.createObjectURL(new Blob([bytes], { type }));
    ours.add(url);
    return url;
  };

  /** The events without the assets, and a rewriter of URLs to the assets. */
  const prepare = (all) => {
    const assets = new Map();
    const events = [];
    for (const event of all) {
      const payload = event?.type === 5 && event.data?.tag === ASSET_TAG ? event.data.payload : null;
      if (!payload) {
        events.push(event);
      } else if (payload.type === 'text/css') {
        assets.set(payload.url, { css: payload.text });
      } else if (!assets.has(payload.url)) {
        try {
          assets.set(payload.url, { data: blobUrl(payload.type, payload.data) });
        } catch {
          // Not base64: left out.
        }
      }
    }
    const dataUrl = (url) => assets.get(url)?.data ?? null;

    /** CSS with each URL embedded or emptied, and imports inlined or dropped. */
    const css = (text, depth = 0) => {
      if (typeof text !== 'string' || !/url\(|@import|image-set\(/i.test(text)) {
        return text;
      }
      let out = text.replace(CSS_IMPORT, (_whole, ...groups) => {
        const url = groups.slice(0, 5).find((group) => group !== undefined);
        const sheet = url === undefined ? undefined : assets.get(unescape(url))?.css;
        return sheet !== undefined && depth < 4 ? css(sheet, depth + 1) : '';
      });
      // A web font with none of its files embedded goes, so the text falls
      // back to the next font, as it does when a font fails to load.
      out = out.replace(FONT_FACE, (block) => {
        const urls = Array.from(block.matchAll(CSS_URL), (m) => unescape(m[1] ?? m[2] ?? m[3])).filter((url) => !isLocal(url));
        return urls.length > 0 && !urls.some(dataUrl) ? '' : block;
      });
      out = out.replace(CSS_URL, (whole, double, single, bare) => {
        const url = unescape(double ?? single ?? bare ?? '');
        if (isLocal(url)) {
          return whole;
        }
        const data = dataUrl(url);
        return data ? `url("${data}")` : 'url("")';
      });
      // The plain strings of an image-set() are images too.
      return out.replace(IMAGE_SET, (whole, inside) =>
        whole.replace(
          inside,
          inside.replace(CSS_STRING, (string, double, single) => {
            const url = unescape(double ?? single);
            return isLocal(url) ? string : `"${dataUrl(url) ?? ''}"`;
          }),
        ),
      );
    };

    /** A srcset with only its embedded candidates, and the first of them. */
    const srcset = (value) => {
      const kept = [];
      let first = null;
      for (const { url, descriptors } of srcsetCandidates(String(value))) {
        const data = isLocal(url) ? url : dataUrl(url);
        if (data) {
          kept.push(descriptors ? `${data} ${descriptors}` : data);
          first ??= data;
        }
      }
      return { value: kept.join(', '), first };
    };

    /** The tag names of the document's elements, by id, for attribute changes. */
    let tags = new Map();
    /** The text nodes that hold CSS, by id, for text changes. */
    let styleTexts = new Set();

    /** An element's attributes, in place: what it would load is embedded or emptied. */
    const attributes = (tag, attrs, added) => {
      if (!attrs || typeof attrs !== 'object') {
        return;
      }
      // An image whose src did not come shows the first of its srcset that did.
      let srcsetImage = null;
      let missingSrc = null;
      for (const [name, value] of Object.entries(attrs)) {
        const lower = name.toLowerCase();
        if (lower === 'style' && value && typeof value === 'object') {
          for (const [property, declared] of Object.entries(value)) {
            if (typeof declared === 'string') {
              value[property] = css(declared);
            } else if (Array.isArray(declared) && typeof declared[0] === 'string') {
              declared[0] = css(declared[0]);
            }
          }
          continue;
        }
        if (typeof value !== 'string') {
          continue;
        }
        if (lower === 'style' || lower === '_csstext') {
          attrs[name] = css(value);
        } else if (lower === 'srcset' && (tag === 'img' || tag === 'source')) {
          const { value: kept, first } = srcset(value);
          attrs[name] = kept;
          srcsetImage = first;
        } else if (lower === 'href' && tag === 'link' && !isLocal(value)) {
          const sheet = assets.get(value)?.css;
          delete attrs[name];
          // rrweb builds a <link> with `_cssText` as a <style>.
          if (sheet !== undefined) {
            attrs._cssText = css(sheet);
            delete attrs.rel;
          }
        } else if (isLocal(value)) {
          continue;
        } else if (lower === 'src' && (tag === 'img' || tag === 'input')) {
          // The page's address follows as the fragment, which loads nothing,
          // for the page's styles that pick images by it (`img[src$=".svg"]`).
          const data = dataUrl(value);
          attrs[name] = data ? `${data}#${value}` : BLANK_IMAGE;
          missingSrc = data ? null : value;
        } else if (
          (lower === 'poster' && tag === 'video') ||
          (lower === 'background' && /^(body|table|thead|tbody|tfoot|tr|td|th)$/.test(tag)) ||
          ((lower === 'href' || lower === 'xlink:href') && (tag === 'image' || tag === 'feimage'))
        ) {
          const data = dataUrl(value);
          if (data) {
            attrs[name] = data;
          } else {
            delete attrs[name];
          }
        } else if (
          // Media, frames, scripts and objects are not replayed from their
          // files, and an SVG <use> cannot take a data: URL.
          (lower === 'src' && ['video', 'audio', 'source', 'track', 'iframe', 'frame', 'embed', 'script'].includes(tag)) ||
          (lower === 'data' && tag === 'object') ||
          ((lower === 'href' || lower === 'xlink:href') && tag === 'use')
        ) {
          delete attrs[name];
        }
      }
      if (tag === 'img' && srcsetImage && (missingSrc !== null || !attrs.src)) {
        attrs.src = missingSrc ? `${srcsetImage}#${missingSrc}` : srcsetImage;
      }
      // An image the masked parts of the page or a lost asset left without
      // a source shows an empty box, not its alt text.
      if (added && tag === 'img' && !attrs.src && !attrs.srcset) {
        attrs.src = BLANK_IMAGE;
      }
    };

    const node = (serialized) => {
      if (!serialized || typeof serialized !== 'object') {
        return;
      }
      if (serialized.type === 2) {
        const tag = String(serialized.tagName).toLowerCase();
        tags.set(serialized.id, tag);
        attributes(tag, serialized.attributes, true);
      } else if (serialized.type === 3 && serialized.isStyle) {
        styleTexts.add(serialized.id);
        serialized.textContent = css(serialized.textContent);
      }
      if (Array.isArray(serialized.childNodes)) {
        serialized.childNodes.forEach(node);
      }
    };
    const rules = (list) => {
      for (const rule of Array.isArray(list) ? list : []) {
        if (rule && typeof rule.rule === 'string') {
          rule.rule = css(rule.rule);
        }
      }
    };

    for (const event of events) {
      const data = event?.data;
      if (!data) {
        continue;
      }
      if (event.type === 2) {
        tags = new Map();
        styleTexts = new Set();
        node(data.node);
      } else if (event.type === 3 && data.source === 0) {
        (data.adds ?? []).forEach((add) => node(add?.node));
        for (const change of data.attributes ?? []) {
          attributes(tags.get(change?.id) ?? '', change?.attributes, false);
        }
        for (const change of data.texts ?? []) {
          if (typeof change?.value === 'string' && styleTexts.has(change.id)) {
            change.value = css(change.value);
          }
        }
      } else if (event.type === 3 && data.source === 8) {
        rules(data.adds);
        for (const field of ['replace', 'replaceSync']) {
          if (typeof data[field] === 'string') {
            data[field] = css(data[field]);
          }
        }
      } else if (event.type === 3 && data.source === 13 && typeof data.set?.value === 'string') {
        data.set.value = css(data.set.value);
      } else if (event.type === 3 && data.source === 15) {
        (data.styles ?? []).forEach((style) => rules(style?.rules));
      }
    }
    return events;
  };

  const start = (events) => {
    const last = events.reduce((latest, event) => Math.max(latest, Number(event.timestamp) || 0), 0);
    if (recordingEnd > last && events.length > 0) {
      events.push({ type: 5, timestamp: recordingEnd, data: { tag: 'stepcast-end', payload: {} } });
    }
    const replayer = new rrwebReplay.Replayer(events, {
      root: stage,
      showWarning: false,
      triggerFocus: false,
      pauseAnimation: true,
      mouseTail: false,
    });
    const { startTime, totalTime } = replayer.getMetaData();
    // Where each page starts, in ms from the replay's start, and whether it
    // was too large to record (content/replay.js says so in its place).
    const pageStarts = events
      .filter((event) => event?.type === 2 || (event?.type === 5 && event.data?.tag === TOO_LARGE_TAG))
      .map((event) => ({ offset: Number(event.timestamp) - startTime, tooLarge: event.type === 5 }))
      .sort((a, b) => a.offset - b.offset);
    // What else in the report shows such a page.
    const shownElsewhere = document.getElementById('video')
      ? ' The video shows it.'
      : document.querySelector?.('.shots-stage img')
        ? ' The screenshots show it.'
        : '';
    const TOO_LARGE_LABEL = `This page was too large to replay.${shownElsewhere}`;
    /** Whether the page at `offset` is one too large to record. */
    const tooLargeAt = (offset) => {
      // Before the first page starts (its meta event), rrweb shows the first
      // snapshot it has: the first page's state stands.
      let last = pageStarts[0] ?? null;
      for (const page of pageStarts) {
        if (page.offset > offset) break;
        last = page;
      }
      return Boolean(last?.tooLarge);
    };
    let viewport = { width: 0, height: 0 };

    // The recorded page keeps its own size, scaled down to fit the panel.
    // A stage the report gave a shape (an aspect-ratio, from the tallest
    // viewport recorded) keeps it, from before the replay loaded and when
    // the page changed size, so nothing around it moves: the page fits
    // inside it. Without one, the stage takes the page's height.
    const shaped = Boolean(stage.style.aspectRatio);
    const fit = () => {
      if (!viewport.width) {
        return;
      }
      const tall = shaped ? stage.clientHeight / viewport.height : Infinity;
      const scale = Math.min(1, stage.clientWidth / viewport.width, tall);
      // Centred in the stage, which its height cap may make wider or taller than the page.
      const x = Math.max(0, (stage.clientWidth - viewport.width * scale) / 2);
      const y = shaped ? Math.max(0, (stage.clientHeight - viewport.height * scale) / 2) : 0;
      replayer.wrapper.style.transform = `translate(${Math.round(x)}px, ${Math.round(y)}px) scale(${scale})`;
      if (!shaped) {
        stage.style.height = `${Math.ceil(viewport.height * scale)}px`;
      }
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
    // The position bar and the clock run on the steps' clock, from when
    // recording started (the replay may start a little later) to its end.
    const lead = Math.max(0, startTime - recordingStart);
    const span = Math.max(totalTime + lead, 1);
    // The steps' rows, and the problems the report lists in the panel for
    // their marks (failed requests and console errors are not steps).
    const rows = Array.from(document.querySelectorAll('.timeline li[data-at]:not(.event), .replay-problems > li[data-at]'), (row) => ({
      row,
      offset: toReplay(Number(row.dataset.at)),
    })).filter(({ offset }) => Number.isFinite(offset));
    // report.js marks the step the replay is at; until it takes the player, nothing does.
    const player = { moved: () => {} };

    // A mark under the position bar for each step, note and problem.
    /**
     * A click on a mark shows its moment: a step's row in the steps, or a
     * problem's details in its pane (the failed request in Network, the
     * error in Console), by the address, as a link to it would.
     */
    const problems = [];
    const choose = (row, offset) => {
      const api = window.stepcast;
      if (!api) {
        return;
      }
      if (row.dataset.target === undefined) {
        api.selectRow(row);
        return;
      }
      // Problems at one spot share it (a failed request and the console
      // error it caused): the one whose details are in the pane in sight.
      const near = Math.max(totalTime, 1) / 200;
      const kind = { network: 'request-', console: 'console-' }[api.pane()];
      const close = problems.filter((other) => Math.abs(other.offset - offset) <= near);
      const picked = (kind && close.find((other) => other.row.dataset.target.startsWith(kind))) ?? { row };
      row = picked.row;
      const target = row.dataset.target;
      api.seek(Number(row.dataset.at), { play: false });
      if (location.hash === `#${target}`) {
        window.dispatchEvent(new HashChangeEvent('hashchange'));
      } else {
        location.hash = target;
      }
    };
    for (const { row, offset } of rows) {
      const problem = row.dataset.target !== undefined;
      const at = offset + lead;
      if (!(problem || row.matches('.step, .note')) || at < 0 || at > span) {
        continue;
      }
      // A problem's mark is a button, so it can be reached from the
      // keyboard; a step's is only drawn (the step's row does the same).
      const mark = document.createElement(problem ? 'button' : 'span');
      mark.className = problem ? 'replay-mark problem' : 'replay-mark';
      mark.style.left = `${(at / span) * 100}%`;
      mark.title = (problem ? row.textContent : row.querySelector('.row-title')?.textContent) ?? '';
      if (problem) {
        mark.type = 'button';
        mark.setAttribute('aria-label', `Show ${mark.title || 'the problem'} at ${format(at)}`);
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
      const at = Math.min(Math.max(offset, 0), totalTime) + lead;
      if (!scrubbing) {
        seek.value = String(at);
      }
      seek.setAttribute('aria-valuetext', format(at));
      clock.textContent = `${format(at)} / ${format(span)}`;
      // Past the replay's end at its size limit, the page shown is stale;
      // so is the one before a page too large to record.
      const stopped = stoppedAt !== null && at > stoppedAt - recordingStart;
      if (stopped) {
        stage.dataset.stoppedLabel = `Replay stopped at ${format(stoppedAt - recordingStart)}`;
      } else if (tooLargeAt(offset)) {
        stage.dataset.stoppedLabel = TOO_LARGE_LABEL;
      } else {
        delete stage.dataset.stoppedLabel;
      }
      // What rrweb shows then is another page: hidden, not dimmed.
      stage.toggleAttribute?.('data-too-large', !stopped && tooLargeAt(offset));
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
    seek.max = String(span);
    let resume = false;
    seek.addEventListener('input', () => {
      if (!scrubbing) {
        resume = playing();
        scrubbing = true;
      }
      pauseAt(Number(seek.value) - lead);
    });
    seek.addEventListener('change', () => {
      scrubbing = false;
      if (resume) {
        play(Number(seek.value) - lead);
      }
    });
    // The speed button steps 1×, 2×, 4×, 8× and back to 1×.
    speed.addEventListener('click', () => {
      const next = SPEEDS[(SPEEDS.indexOf(Number(speed.value)) + 1) % SPEEDS.length];
      speed.value = String(next);
      speed.textContent = `${next}×`;
      speed.setAttribute('aria-label', `Playback speed ${next}×, click to change`);
      replayer.setConfig({ speed: next });
    });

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

  unpack(packed.textContent)
    .then((events) => start(prepare(events)))
    .catch((error) => {
      status.textContent = `The replay could not be played: ${error.message}`;
    });
})();
