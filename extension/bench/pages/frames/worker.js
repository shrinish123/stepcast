importScripts('/frames/context.js');
const poke = self.stepcastBench('WORKER');
self.onmessage = poke;
