importScripts('/frames/context.js');
self.addEventListener('install', () => self.skipWaiting());
self.addEventListener('activate', (event) => event.waitUntil(self.clients.claim()));
const poke = self.stepcastBench('SW');
self.addEventListener('message', poke);
