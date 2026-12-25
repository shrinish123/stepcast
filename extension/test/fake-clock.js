// A clock whose time moves only when a test moves it, for src/settle.js.

export class FakeClock {
  constructor(start = 1_000_000) {
    this.time = start;
    /** @type {Map<number, {at: number, fn: Function}>} */
    this.timers = new Map();
    this.nextId = 1;
    this.now = () => this.time;
    this.setTimeout = (fn, ms) => {
      const id = this.nextId++;
      this.timers.set(id, { at: this.time + Math.max(0, ms), fn });
      return id;
    };
    this.clearTimeout = (id) => {
      this.timers.delete(id);
    };
  }

  /** Moves time on by `ms`, running each timer due on the way at its own time, in time order. */
  advance(ms) {
    const end = this.time + ms;
    for (;;) {
      let next = null;
      for (const [id, timer] of this.timers) {
        if (timer.at <= end && (next === null || timer.at < next[1].at)) next = [id, timer];
      }
      if (next === null) break;
      const [id, timer] = next;
      this.timers.delete(id);
      this.time = timer.at;
      timer.fn();
    }
    this.time = end;
  }

  /** How many timers are pending. */
  get pending() {
    return this.timers.size;
  }
}
