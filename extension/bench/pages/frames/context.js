// What each context (the frame, each worker) does: every 500 ms, a GET
// with a token in its query and a bearer token, a POST of a password, a
// fetch of a token in a response body, and console messages with secrets;
// now and then an uncaught error with a key in it. `who` names the context
// in the secrets, so a leak says which context it came from.
// Loaded with importScripts in workers and as a script in the frame.
function stepcastBench(who) {
  const secret = (what) => `SECRET_${who}_${what}_7f3a9c21`;
  let n = 0;
  async function round() {
    n += 1;
    const headers = { Authorization: `Bearer ${secret('BEARER')}` };
    // Each answer is read, as an app reads them: Chrome ends a request only once its body is.
    const read = (response) => response.text();
    await fetch(`/api/items?n=3&i=${n}&token=${secret('QUERY')}`, { headers })
      .then(read)
      .catch(() => {});
    await fetch('/api/items?n=1', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ user: 'ana', password: secret('BODY') }),
    })
      .then(read)
      .catch(() => {});
    await fetch(`/api/token?who=${who}`)
      .then(read)
      .catch(() => {});
    console.log('password', secret('CONSOLE'));
    console.info(`${who} round ${n}: Authorization: Bearer ${secret('LOGTEXT')}`);
    console.warn({ api_key: secret('OBJECT'), round: n });
    if (n % 4 === 0) {
      setTimeout(() => {
        throw new Error(`${who} failed with api_key=${secret('THROW')}`);
      });
    }
  }
  setInterval(round, 500);
  round();
  return round;
}
self.stepcastBench = stepcastBench;
