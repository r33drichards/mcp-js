# Filesystem access

An explanation of how `mcp-v8` gates host filesystem operations, how snapshot overlays remain isolated, and what the security implications are.

## The capability model

`mcp-v8` follows an opt-in capability model for filesystem access. Filesystem access is **entirely disabled by default** when neither snapshot storage nor a `filesystem` policy is configured. Snapshot storage does not grant authority by itself: startup rejects `--fs-store dir|s3` unless `--policies-json` contains a validated nonempty `filesystem` policy. An explicitly empty policy or a stack containing only `@execute` is also rejected.

With that policy and `--fs-store`, the `fs` global operates against a content-addressed overlay. Every authorized execution gets a mount: an omitted or empty `fs` handle without a saved session snapshot creates a fresh empty overlay, and missing files return `ENOENT` instead of falling through to the host. `--fs-passthrough` is the explicit exception for read-only lower-layer host access and still requires the same nonempty policy.

When a validated `filesystem` policy chain is configured the server calls `inject_fs()` at runtime setup, which installs `globalThis.fs` as a collection of async methods backed by native Rust ops. The JS global is thin — it validates argument types and dispatches to `deno_core` ops; the actual I/O and policy evaluation happen on the Rust side. Without snapshot storage, the policy preserves ordinary policy-gated host filesystem mode.

## Per-operation policy evaluation

When a filesystem policy is configured, every `fs.*` call — not just the first one — is individually evaluated by the policy chain before any I/O is performed. The evaluation input is a JSON object with these fields:

| Field | Type | Present for |
|---|---|---|
| `operation` | string | all calls |
| `path` | string | all calls; resolved absolute host path for host I/O |
| `requested_path` | string | host calls; the path submitted by the caller |
| `destination` | string | `rename`, `copyFile`, `symlink`; resolved for host I/O |
| `requested_destination` | string | host two-path calls; the submitted destination or symlink target |
| `resolved_requested_destination` | string | host `symlink`; resolved form paired with the preserved target string |
| `recursive` | boolean | `mkdir`, `rm` |
| `encoding` | string | `readFile` text (`"utf8"`) and buffer (`"buffer"`) |
| `mcp_headers` | object | all calls when MCP session headers are forwarded |

The policy chain evaluates to `true` (allow) or `false` (deny). Denial throws a JavaScript error with the message `fs.<operation> denied by policy: <path> is not allowed`. The I/O syscall is never invoked when a call is denied.

The chain supports multiple evaluators. In `"all"` mode (the default) every evaluator must allow; in `"any"` mode a single allow is sufficient.

## Call flow for a gated `fs.readFile`

```mermaid
sequenceDiagram
    participant JS as JS code (V8)
    participant Ops as Rust ops layer
    participant Policy as Policy chain (Rego / OPA)
    participant Host as Host filesystem

    JS->>Ops: op_fs_read_file_text(path)
    Ops->>Host: resolve path to effective object
    Ops->>Policy: evaluate({operation:"readFile", path:resolved, requested_path:..., encoding:"utf8"})
    alt policy denies
        Policy-->>Ops: false
        Ops-->>JS: Error: denied by policy
    else policy allows
        Policy-->>Ops: true
        Ops->>Host: read from the verified descriptor
        Host-->>Ops: bytes
        Ops-->>JS: UTF-8 string
    end
```

## Sandboxing and security considerations

**Application policy and optional OS isolation.** Without `--sandbox-manifest`,
there is no additional OS-level confinement beyond process permissions — `mcp-v8` runs with whatever filesystem permissions the host process has. The Rego policy is therefore the critical control point; a permissive `default allow = true` policy grants access to every file the process user can read or write.

**Host paths are resolved and descriptor-bound.** Before a host-backed operation reaches policy, `path` and `destination` are made absolute, `..` is resolved, and existing symlinks are resolved. The operation then uses the same verified file descriptor, or a verified parent-directory descriptor plus a non-followed final name for creation and removal. A symlink or directory replacement after policy therefore fails closed or affects only the object already bound to the authorized descriptor. `requested_path` and `requested_destination` retain the submitted strings for logging or additional policy checks.

Snapshot-overlay operations continue to use their virtual paths because they never traverse the host namespace. When read-only passthrough is enabled, an overlay miss performs a second policy evaluation with the resolved host path before opening the lower-layer descriptor. An optional [OS sandbox](os-sandbox.md) adds Landlock/Seatbelt confinement for the entire server process as defense in depth.

**Two-path operations.** `rename`, `copyFile`, and `symlink` supply both `path` and `destination` in the policy input. Both host operands are resolved before policy and bound independently for use. A policy that checks only `input.path` still leaves the destination unconstrained, so validate both fields as shown in the example policy.

**`fs.unlink` shares the `rm` policy operation.** Internally `fs.unlink(path)` delegates to the same Rust op as `fs.rm(path)` with `recursive = false`. Policies see `operation = "rm"` for both, not `"unlink"`.

**Encoding.** Following Node semantics, `fs.readFile` returns a `Uint8Array` by default; pass a text encoding (e.g. `"utf8"`) to get a string instead. In text mode the content is validated as UTF-8 and the read throws if it is not valid UTF-8.

**MCP session headers.** When the server is configured to forward MCP session headers, the header map is included as `mcp_headers` in the policy input. This lets a policy tie filesystem access to the authenticated session identity — for example, confining each session to its own directory subtree (see `policies/filesystem.rego`).

## See also

- [How-to: Filesystem access](../how-to/filesystem.md)
- [Concepts: Security policies](../concepts/policies.md)
- [How-to: Subprocess execution](../how-to/subprocess.md)
