// The loader supplies names from its built-in registry. Imports still run
// through the normal policy checks, including for dependencies.
const builtins = new Set(names);
export const builtinModules = Object.freeze(names);
export const isBuiltin = name =>
    typeof name === 'string' && builtins.has(name.replace(/^node:/, ''));
export default { builtinModules, isBuiltin };
