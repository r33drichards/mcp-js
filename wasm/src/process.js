// Minimal virtual process used by Node's generated path and events modules.
// Never read host variables, command-line arguments or WASI descriptors.
export const platform = 'wasi';
export const env = Object.freeze(Object.create(null));
export const cwd = () => '/';
export const nextTick = (callback, ...args) => queueMicrotask(() => callback(...args));
export const emitWarning = warning => console.warn(String(warning));
export default Object.freeze({ platform, env, cwd, nextTick, emitWarning });
