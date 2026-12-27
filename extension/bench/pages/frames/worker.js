importScripts('/frames/context.js');
// Named by the page that starts it: WORKER for the page's own, FRAMEWORKER for the frame's.
const who = new URLSearchParams(self.location.search).get('who') ?? 'WORKER';
const poke = self.stepcastBench(who.replace(/[^A-Z]/g, ''));
self.onmessage = poke;
