if (!globalThis.fs) throw new Error("Filesystem access is disabled");
export const { readFile, writeFile, readdir, stat, mkdir } = globalThis.fs.promises;
export default globalThis.fs.promises;
