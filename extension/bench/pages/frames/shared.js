importScripts('/frames/context.js');
const poke = self.stepcastBench('SHARED');
self.onconnect = (event) => {
  event.ports[0].onmessage = poke;
};
