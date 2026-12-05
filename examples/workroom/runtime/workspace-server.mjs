import { execFile } from 'node:child_process';
import { Server } from '@modelcontextprotocol/sdk/server/index.js';
import { StdioServerTransport } from '@modelcontextprotocol/sdk/server/stdio.js';
import { CallToolRequestSchema, ListToolsRequestSchema } from '@modelcontextprotocol/sdk/types.js';
import { workspaceTools } from './catalog.mjs';
import { runGuest } from './unkernel.mjs';

function fileRequest(name, args, signal) {
  const { COWORK_ENGINE, COWORK_WORKSPACE } = process.env;
  if (!COWORK_ENGINE || !COWORK_WORKSPACE) throw new Error('Open a workspace folder in Workroom first.');
  return new Promise((resolve, reject) => {
    const child = execFile(COWORK_ENGINE, ['--workspace-files'], {
      env: { COWORK_WORKSPACE }, timeout: 5_000, maxBuffer: 512 * 1024, signal,
    }, (error, stdout, stderr) => {
      if (error) return reject(new Error(stderr.trim() || 'Could not open the workspace file helper.'));
      try { resolve(JSON.parse(stdout)); } catch (cause) { reject(cause); }
    });
    child.stdin.on('error', reject);
    child.stdin.end(JSON.stringify({ name, arguments: args }) + '\n');
  });
}

const server = new Server({ name: 'workroom', version: '0.1.0' }, { capabilities: { tools: {} } });
server.setRequestHandler(ListToolsRequestSchema, async () => ({ tools: workspaceTools }));
server.setRequestHandler(CallToolRequestSchema, async ({ params }, { signal }) => {
  const { name, arguments: args = {} } = params;
  try {
    const schema = workspaceTools.find(tool => tool.name === name)?.inputSchema;
    if (!schema) throw new Error('Unknown workspace tool.');
    if (Object.keys(args).some(key => !Object.hasOwn(schema.properties, key)) ||
        schema.required.some(key => !Object.hasOwn(args, key)) ||
        Object.values(args).some(value => typeof value !== 'string')) {
      throw new Error('Invalid arguments for ' + name);
    }
    const value = name === 'guest_shell' ? await runGuest(args, { signal }) : await fileRequest(name, args, signal);
    return { content: [{ type: 'text', text: JSON.stringify(value) }] };
  } catch (error) {
    return { isError: true, content: [{ type: 'text', text: error.message }] };
  }
});
await server.connect(new StdioServerTransport());
