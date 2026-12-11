import promises from 'node:timers/promises';

const g = globalThis;

export const setTimeout = g.setTimeout;
export const clearTimeout = g.clearTimeout;
export const setInterval = g.setInterval;
export const clearInterval = g.clearInterval;
export const setImmediate = g.setImmediate;
export const clearImmediate = g.clearImmediate;
export { promises };

export default {
    setTimeout,
    clearTimeout,
    setInterval,
    clearInterval,
    setImmediate,
    clearImmediate,
    promises,
};
