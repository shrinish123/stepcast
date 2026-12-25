// Time limits for calls into Chrome that wait on a page or a device.

export class TimeoutError extends Error {}

/** `promise`, or a TimeoutError with the message `what` after `ms`. */
export function withTimeout(promise, ms, what) {
  let timer;
  const timeout = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new TimeoutError(what)), ms);
  });
  return Promise.race([promise, timeout]).finally(() => clearTimeout(timer));
}
