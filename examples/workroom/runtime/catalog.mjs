const text = { type: 'string' };
function tool(name, description, properties, required = []) {
  return { name, description, inputSchema: { type: 'object', properties, required, additionalProperties: false } };
}

export const workspaceTools = [
  tool('list_files', 'List up to 200 entries in a directory in the chosen workspace. Paths are relative to the chosen folder.', { path: text }),
  tool('read_file', 'Read a UTF-8 text file from the chosen workspace, up to 64 KiB.', { path: text }, ['path']),
  tool('write_file', 'Create a new UTF-8 file in an existing workspace directory. Existing files are preserved. Limit 64 KiB.', { path: text, content: text }, ['path', 'content']),
  tool('guest_shell', 'Run a Linux command inside a fresh, offline BusyBox guest. Supply text via stdin to process it. The guest has no workspace mount and discards its files after each call. Returns stdout, stderr and exitCode.', { command: text, stdin: text }, ['command']),
];
