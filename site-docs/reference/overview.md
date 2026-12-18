# Reference

Complete, factual reference material: flags, configuration keys, tool parameters, and
endpoints. For learning and tasks, see the [Tutorials](../tutorials/overview.md)
and [How-to guides](../how-to/overview.md).

Generated reference pages are rebuilt from their source of truth and must not be
edited by hand:

- [CLI flags](cli-flags.md) — every command-line flag (from the Clap definition).
- [Configuration file](config-file.md) — every `--config` file key (from the Clap definition and the config loader's tables).
- [HTTP API](http-api.md) — the REST surface (from `openapi.json` via Widdershins).
- [MCP tools](mcp-tools.md) — the built-in MCP tools (from the tool registry).

## Platform

- [WASI and WASIX server](wasm-server.md) covers packages, HTTP routes, environment variables, managed tools, policy inputs and limits.
- [Release upgrade notes](release-upgrade.md) — selectors, format compatibility, SDK targets, and experimental boundaries.
- [Skills over MCP](skills.md) — source configuration, methods, manifests, policy inputs, authoring tools and limits.

## Embedded libraries

- [Runtime limits and overhead](embedded-runtime.md) covers supported builds, memory budgets, measured latency and fatal errors.
- [Node.js SDK](node-sdk.md) lists engine methods and host-tool limits.
- [Python SDK](python-sdk.md) lists constructor arguments, results and exceptions.
- [Rust runtime](uniffi-bindings.md#quickjs-in-a-rust-host) lists the native crate's constructors, tool descriptors and call results.
- [Static UniFFI library](uniffi-bindings.md) lists native artifacts, generated wrappers and the [QuickJS and V8 tool interface](uniffi-bindings.md#embedded-tool-interface).

For feature-level explanations and behaviour, see the
[Concepts](../concepts/overview.md) section; for task recipes, see the
[How-to guides](../how-to/overview.md).

## Scheduler and HTTP functions

- [Scheduler and HTTP feature status](scheduler-http-status.md) — implemented behavior and production-readiness limits.
- [Scheduler](scheduler.md) — configuration, calendar policies, commands, and limits.
- [HTTP functions](http-functions.md) — routes, definitions, handler contract, and bounds.
