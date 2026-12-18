// Describe the WebAssembly guest. No host OS, machine or user details.
export const EOL = '\n';
export const platform = () => 'wasi';
export const type = () => 'WASI';
export const arch = () => 'wasm32';
export const machine = arch;
export const endianness = () => 'LE';
export const availableParallelism = () => 1;
export default { EOL, platform, type, arch, machine, endianness, availableParallelism };
