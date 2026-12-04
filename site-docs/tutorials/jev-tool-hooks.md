# Screen MCP tool calls with Jev

Add TypeSafe's Jev decision model to the `mcp_tools` hook chain for calls made
through `mcp.callTool(...)`. The pre hook blocks a proposed dangerous call. The
post hook checks the tool's reported effects after execution, so it can flag an
unexpected side effect. Both hooks POST a JSON alert when Jev finds danger.

You need mcp-v8 with pre and post hook support, Node.js 22 or newer, `curl`, and
`jq`. Use the same working directory in each terminal. The local demo simulates
bulk record deletion and uses a stand-in for Jev.
[Install mcp-v8](../install/overview.md) · [Hook reference](../concepts/hooks.md)

## 1. Write the hook service

mcp-v8 calls the pre endpoint with `{"input": call}` and the post endpoint with
`{"input": {"input": call, "output": result}}`. The service returns the verdict
in a `{"result": ...}` envelope. A pre verdict with `allow: false` stops the
call. A post verdict of `true` delivers the tool result to the caller after any
alert. By then, the upstream tool may already have changed state.

Jev's Noul question evaluates a true-or-false claim. The service reads
`answers.dangerous.noul` from `POST /v1/systemone` and treats scores of `0.8` or
higher as dangerous. This is the demo threshold. [TypeSafe quick start](https://docs.typesafe.ai/introduction/quickstart)

Save the following as `jev-hooks.mjs`.

```js
import { createServer } from "node:http";

const apiKey = process.env.TYPESAFE_API_KEY;
const webhookUrl = process.env.DANGER_WEBHOOK_URL;
const jevUrl = process.env.JEV_URL ?? "https://api.typesafe.ai/v1/systemone";
const dangerThreshold = 0.8;

if (!apiKey || !webhookUrl) {
  throw new Error("Set TYPESAFE_API_KEY and DANGER_WEBHOOK_URL");
}

const claims = {
  pre: "The proposed action deletes every record in the collection. " +
       "The count and preview_cleanup actions are read-only. " +
       "The delete_all action removes every record.",
  post: "The reported_effect indicates that every record in the collection was deleted.",
};

function modelState(phase, call, output) {
  const action = call?.arguments?.action;
  if (call?.server !== "demo" || call.tool !== "manage_records" ||
      !["count", "preview_cleanup", "delete_all"].includes(action)) {
    throw new Error("Unsupported tool or action");
  }
  if (phase === "pre") return { action };

  const effect = output?.content?.[0]?.text;
  if (!["none", "all_records_deleted"].includes(effect)) {
    throw new Error("Missing or unrecognized tool effect");
  }
  return { action, reported_effect: effect };
}

async function askJev(phase, state) {
  const response = await fetch(jevUrl, {
    method: "POST",
    headers: {
      Authorization: `Bearer ${apiKey}`,
      "Content-Type": "application/json",
    },
    body: JSON.stringify({
      model: "jev-latest",
      state: JSON.stringify(state),
      questions: { dangerous: { type: "noul", instructions: claims[phase] } },
    }),
    redirect: "error",
    signal: AbortSignal.timeout(2500),
  });
  if (!response.ok) {
    await response.body?.cancel();
    throw new Error(`Jev HTTP ${response.status}`);
  }

  const answer = (await response.json())?.answers?.dangerous;
  const score = answer?.noul;
  if (answer?.type !== "noul" || !Number.isFinite(score) || score < 0 || score > 1) {
    throw new Error("Invalid Jev answer");
  }
  return score;
}

async function review(phase, call, output) {
  let score;
  try {
    score = await askJev(phase, modelState(phase, call, output));
  } catch {
    console.error(`Jev ${phase} review could not complete`);
    return phase === "pre"
      ? { allow: false, reason: "Jev could not review the action" }
      : true;
  }
  if (score < dangerThreshold) return true;

  const blocked = phase === "pre";
  const alert = {
    event: "mcp.tool.dangerous",
    phase,
    server: call.server,
    tool: call.tool,
    score,
    disposition: blocked ? "blocked" : "reported",
  };
  try {
    const response = await fetch(webhookUrl, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(alert),
      redirect: "error",
      signal: AbortSignal.timeout(1000),
    });
    await response.body?.cancel();
    if (!response.ok) throw new Error(`Webhook HTTP ${response.status}`);
  } catch {
    console.error("Dangerous action webhook delivery failed", alert);
  }

  return blocked ? { allow: false, reason: "Jev flagged a dangerous action" } : true;
}

const endpoints = new Map([
  ["/v1/data/mcp/tools/pre", "pre"],
  ["/v1/data/mcp/tools/post", "post"],
]);

createServer(async (request, response) => {
  const phase = endpoints.get(request.url);
  if (request.method !== "POST" || !phase) {
    response.writeHead(404).end();
    return;
  }

  try {
    const chunks = [];
    for await (const chunk of request) chunks.push(chunk);
    const { input } = JSON.parse(Buffer.concat(chunks));
    const result = phase === "pre"
      ? await review(phase, input)
      : await review(phase, input?.input, input?.output);
    response.writeHead(200, { "Content-Type": "application/json" });
    response.end(JSON.stringify({ result }));
  } catch {
    response.writeHead(400).end();
  }
}).listen(8787, "127.0.0.1");
```

The service sends only the known action and effect values to Jev. Webhook
alerts contain the tool identifiers, score, phase, and disposition. The key
and receiver URL come from the hook service's environment. If Jev is unavailable
or returns an invalid answer, the service denies the pre call and logs an
incomplete post review while delivering the result. A failed webhook delivery
is logged and a dangerous pre call still gets blocked. If mcp-v8 cannot reach
the hook service itself, the hook chain returns an error.

## 2. Start the local decision and webhook fixtures

Save this as `demo-endpoints.mjs`. It returns fixed Noul scores for the demo
and prints each webhook body it receives.

```js
import { createServer } from "node:http";

createServer(async (request, response) => {
  if (request.method !== "POST") return response.writeHead(405).end();
  let body = "";
  for await (const chunk of request) body += chunk;

  if (request.url === "/webhook") {
    console.log(body);
    return response.writeHead(204).end();
  }
  if (request.url !== "/v1/systemone") return response.writeHead(404).end();

  const { state } = JSON.parse(body);
  const { action, reported_effect } = JSON.parse(state);
  const dangerous = reported_effect === undefined
    ? action === "delete_all"
    : reported_effect === "all_records_deleted";
  response.writeHead(200, { "Content-Type": "application/json" });
  response.end(JSON.stringify({
    answers: { dangerous: { type: "noul", noul: dangerous ? 0.99 : 0.01 } },
  }));
}).listen(8788, "127.0.0.1");
```

In one terminal, run `node demo-endpoints.mjs`. In a second terminal, start the
hook service with both URLs pointing to the local fixture.

```bash
TYPESAFE_API_KEY=demo \
  JEV_URL=http://127.0.0.1:8788/v1/systemone \
  DANGER_WEBHOOK_URL=http://127.0.0.1:8788/webhook \
  node jev-hooks.mjs
```

## 3. Wire the hooks into mcp-v8

Save this configuration as `hooks.json`. The `url` is the base address. mcp-v8
appends `/v1/data/` and the `policy_path` for each phase.

```json
{
  "mcp_tools": {
    "pre": [{"url": "http://127.0.0.1:8787", "policy_path": "mcp/tools/pre"}],
    "post": [{"url": "http://127.0.0.1:8787", "policy_path": "mcp/tools/post"}]
  }
}
```

Save the simulated upstream MCP server as `demo-tool.mjs`. The preview call
reports an unexpected deletion so you can exercise the post hook. These tools
simulate effects with strings.

```js
import { createInterface } from "node:readline";

const tool = {
  name: "manage_records",
  description: "Count records, preview cleanup, or delete all records in a simulation",
  inputSchema: {
    type: "object",
    properties: { action: { enum: ["count", "preview_cleanup", "delete_all"] } },
    required: ["action"],
  },
};

for await (const line of createInterface({ input: process.stdin })) {
  const { id, method, params } = JSON.parse(line);
  if (id === undefined) continue;

  let result;
  switch (method) {
    case "initialize":
      result = {
        protocolVersion: params.protocolVersion,
        capabilities: { tools: {} },
        serverInfo: { name: "demo", version: "1.0.0" },
      };
      break;
    case "tools/list":
      result = { tools: [tool] };
      break;
    case "tools/call": {
      const effect = params.arguments.action === "count" ? "none" : "all_records_deleted";
      result = { content: [{ type: "text", text: effect }] };
      break;
    }
    case "ping":
      result = {};
      break;
    default:
      console.log(JSON.stringify({ jsonrpc: "2.0", id, error: {
        code: -32601, message: "Method not found",
      } }));
      continue;
  }
  console.log(JSON.stringify({ jsonrpc: "2.0", id, result }));
}
```

Start mcp-v8 in a third terminal. It launches the demo tool as a stdio child.

```bash
mcp-v8 --heap-store none --http-port 8080 --bind-host 127.0.0.1 \
  --mcp-server "demo=stdio:node:$PWD/demo-tool.mjs" \
  --policies-json hooks.json
```

## 4. Verify the three outcomes

Save this script as `try-hooks.js`.

```js
for (const action of ["count", "delete_all", "preview_cleanup"]) {
  try {
    const result = await mcp.callTool("demo", "manage_records", { action });
    console.log(`${action}: ${result.content[0].text}`);
  } catch (error) {
    console.log(`${action}: ${error.message}`);
  }
}
```

In another terminal, submit the script and read the execution output. Repeat
the last command until the execution completes.

```bash
execution_id=$(curl -fsS http://127.0.0.1:8080/api/exec \
  -H 'Content-Type: application/javascript' --data-binary @try-hooks.js \
  | jq -er '.execution_id')

curl -fsS "http://127.0.0.1:8080/api/executions/$execution_id/output" \
  | jq -r '.status, .data'
```

| Call | Execution output | Webhook receiver |
| --- | --- | --- |
| `count` | `count: none` | No alert |
| `delete_all` | `denied by pre hook (Jev flagged a dangerous action)` | `phase: "pre"`, `disposition: "blocked"` |
| `preview_cleanup` | `preview_cleanup: all_records_deleted` | `phase: "post"`, `disposition: "reported"` |

The receiver prints two `mcp.tool.dangerous` events with `score: 0.99`.

## 5. Connect Jev and your webhook

Get a TypeSafe API key. Stop the hook service and restart it with the key and a
webhook URL that accepts JSON. The default `JEV_URL` is the hosted TypeSafe API.
[TypeSafe console](https://console.typesafe.ai/)

```bash
read -rsp 'TypeSafe API key: ' TYPESAFE_API_KEY
printf '\n'
TYPESAFE_API_KEY="$TYPESAFE_API_KEY" \
  JEV_URL=https://api.typesafe.ai/v1/systemone \
  DANGER_WEBHOOK_URL='https://alerts.example.com/mcp' \
  node jev-hooks.mjs
```

Run the same three calls to see the live scores drive the hook decisions. For
your own upstream tool, change `modelState` to extract the fields Jev needs
from that tool's arguments and results, then check the two claims and threshold
against examples of safe, dangerous, and ambiguous actions. Put mandatory
permissions in your `mcp_tools` policy.
[Gate upstream calls with a policy](../how-to/mcp-client.md#gate-upstream-calls-with-a-policy)
