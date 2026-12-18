# Tutorials

Learning-oriented, end-to-end walkthroughs that build something real with
mcp-v8. Each tutorial takes you from nothing to a working result you can run.

For task-focused recipes ("how do I do X?") see the
[How-to guides](../how-to/overview.md); for the underlying model see
[Concepts](../concepts/overview.md). If you haven't installed the server yet,
start with [Install](../install/overview.md).

Current native server builds need a [service policy](../install/overview.md#start-a-local-server)
for startup, and independent grants for guest actions such as console output.
Tutorials pinned to older releases describe the behavior of those versions.

## Embedded libraries

These projects run entirely inside your application. No server is required.
Use the [library comparison](../install/embedded-libraries.md) to pick a host.

- Install the embedded engine with npm and call a Node.js host tool from guest
  JavaScript. [Use mcp-js in a Node.js app](node-package.md)
- [Run JavaScript in Python](python-sdk.md) and handle an invalid input.
- [Link a Swift app with the static UniFFI library](static-uniffi.md) and decode the guest's output.
- [Embed QuickJS in Rust](wasm-server.md#embed-quickjs-in-rust) and call a local stock service from the host and the script.

## Available server tutorials

- [Call your first downstream MCP tool with Wasmer](wasm-server.md).
  Run the WASIX server locally and total two stock counts in TypeScript.
- [Read and verify your first MCP skill](first-skill.md) with a local Python
  client. Check the instructions and a reference file against their manifest.
- [Deploy on Lambda with DynamoDB and S3](lambda-dynamodb.md) — package the
  HTTP server with Lambda Web Adapter, configure durable metadata and virtual
  filesystem storage, and verify recovery in another function.
- [Run SQLite in WebAssembly](sqlite-wasm.md) — build the bundled SQLite `.wasm`
  module, load it into the server, and query an in-memory database from
  JavaScript.
- [Build a Linux VM tool with Docker Compose](unkernel-docker-compose.md) — build
  an image, configure policies and a pre-run script, then use `curl` to run
  JavaScript and recover a file from a Linux guest.
- [Render charts with Chart.js](chartjs.md) — run Chart.js in the isolate with a
  pure-JS canvas, and rasterize the result to PNG with WebAssembly.
- [Call Modal (serverless GPUs and sandboxes)](modal.md) — drive the stock Modal
  JS SDK over gRPC from the sandbox, deploy it to Railway behind Keycloak auth,
  and connect Claude Code.

- [Run a stateful JavaScript interpreter on Modal](modal-code-interpreter.md) —
  deploy the published image as a scale-to-zero Modal Server and run snippets
  that share state through a named session.

_More end-to-end use cases are on the way._

## Scheduler and HTTP functions

- [Schedule your first run](first-schedule.md) — start a local runner and actual Engine worker.
- [Create your first HTTP function](first-http-function.md) — register, invoke, and delete a handler.
