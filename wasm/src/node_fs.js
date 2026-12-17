// Only synchronous calls and the promises namespace. Node callback APIs
// have different semantics from the project's async fs global.
if (!globalThis.fs) throw new Error("Filesystem access is disabled");
export const { readFileSync, writeFileSync, readdirSync, statSync, mkdirSync, promises } = globalThis.fs;
export default { readFileSync, writeFileSync, readdirSync, statSync, mkdirSync, promises };
