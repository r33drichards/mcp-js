# mcp-v8 UniFFI library

This crate packages the canonical `server::engine::Engine` API as a Rust
`staticlib` with UniFFI metadata. The CLI, HTTP API, stdio and Streamable HTTP
MCP servers, and legacy SSE server use the same library facade.

The foreign-language boundary uses typed records for fixed configuration and
lifecycle data. Arbitrary JavaScript code, tool arguments, tool results, JSON
Schema, and session snapshots remain JSON strings.

Use `EngineConfigBuilder` to set the host's `policies_json` field. It accepts
the same per-operation policy map as the server's `--policies-json`. Without
a grant, a fresh stateless engine can run pure computation. Guest I/O needs
explicit approval on each attempt. Regenerate the bindings and matching
native library together whenever the configuration record changes.

## Generate bindings

```bash
cargo install uniffi --version 0.32.0 --locked --features cli
./scripts/generate-uniffi-bindings.sh swift
./scripts/check-uniffi-bindings.sh
```

See the documentation site for:

- [the binding generation how-to](../site-docs/how-to/generate-uniffi-bindings.md)
- [the native binding and platform reference](../site-docs/reference/uniffi-bindings.md)

The crate currently builds `staticlib` and `rlib` artifacts. A Linux `cdylib`
using the repository's prebuilt V8 archive is not supported because that archive
uses V8's executable-only TLS model.
