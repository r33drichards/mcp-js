# Release upgrade notes

This guide describes the current `main` implementation. Check the selected
release's notes and assets before upgrading; a merged feature is not proof that
a particular platform artifact has finished publishing.

## Explicit approval required

On current `main`, the standalone server can start without a
[service policy](../concepts/policies.md#service-operations). The v0.24.0
release required this entry. Existing configurations continue to enforce
all their service checks. Keep the entry if you rely on restrictions such
as a loopback-only listener, approved storage backends or upstream origins.
Omitting it lets the server use the configured infrastructure directly.
Review the bind address and authentication settings before deploying.
Embedded SDK service permissions are unchanged.

Guest operations still require approval, including console output, timers,
entropy and credential refresh.

Remove empty I/O categories before upgrading. [Startup validation](../concepts/policies.md#startup-validation)
also rejects post-only and executor-only chains. If you use
`--allow-external-modules`, configure a `modules` chain or remove the flag.

Observer-only configurations now deny I/O. Follow the [migration](../how-to/policies.md#observer-migration)
to add a final policy and authorize audit writes separately. The legacy
`--allow-run-js-file` flag requires a policy. External modules still require
`--allow-external-modules`. Rebuild native bindings for the new configuration field.

## Move MCP source restrictions into hooks

If you used the per-source `proxy` field, replace it with
[`policies.mcp_proxy` pre hooks](../how-to/mcp-client.md#control-proxy-access-with-hooks).
The server rejects the former field, including an empty array. Translate
each restriction into a decision on the source alias, method and surface
before deleting the field. For a previously excluded source, veto every
proxy request for its alias. Test both a known approved request and a
request that should be denied.

Without `policies.mcp_proxy`, existing tool and stub configurations keep
their original behavior. Remove any source `webhooks` and `compatibility`
entries if you omit the chain. When proxying, keep separate service
approvals, tool grants, Apps trust and approved webhook destinations.

## Persistence is opt-in

Heap and filesystem snapshots are separate selectors, both defaulting to `none`.
Use `--heap-store dir|s3` and `--fs-store dir|s3` explicitly. The old
`--stateless` and `--directory-path` flags are removed. Replace them with
`--heap-store none` and `--heap-store dir --heap-dir PATH`, respectively.
`--s3-bucket` alone does not enable either snapshot axis. Filesystem snapshot
startup now also requires a validated nonempty `filesystem` policy, even when
`--fs-passthrough` is off.

WASM modules require `--heap-store none`. Filesystem persistence can remain on;
it does not automatically preserve a guest WASM database's linear memory.

## Coordinate runtime storage readers

Server artifact/console bytes now live in S3 or local files, with typed,
content-addressed references in versioned database indexes. New code reads
mainline legacy inline records and old explicit DynamoDB blob envelopes. Old
binaries cannot read the new indexes. Upgrade all readers before permitting
new-format writes; rollback requires compatible metadata/object formats.

Preserve the metadata and its selected blob store together. Neither changing
`--sqlite-path`/`--dynamodb-table` nor changing the bucket/path performs migration.
There is no size-based offload fallback for oversized metadata. See
[metadata configuration](../how-to/metadata-backends.md) and
[runtime storage](../concepts/runtime-storage.md).

## Match heap snapshots to the runtime

The runtime uses `rusty_v8` 152.2.0. V8 startup snapshots are runtime-specific;
a valid payload checksum does not establish compatibility with another V8
version, flags, or extensions. Keep a compatible runtime and tested restore
procedure for retained heaps. Incompatible snapshots fail validation. Fresh
execution module URLs avoid reusing a saved module's identity after restoration.

The MCP proxy adds guest operations and changes the extension order for
MCP-enabled heaps. Test a copy of each retained heap against the new runtime
before upgrading. If a heap needs the previous runtime, export its application
state there and start a fresh heap on the new release. Within this release,
restoring a heap checks the current MCP grants again.

## Keep scheduler deployment boundaries explicit

The scheduler is merged but experimental. It uses checkpoint schema v2 and
worker protocol v1, dedicated workers, fixed voters, and preserved local/consensus
stores. Unsupported old checkpoints fail closed; there is no automatic migration.
Already admitted work can outlive takeover. `Unknown` is not automatically
replayed, and cancellation is confirmed only after the work stops.

Use the [deployment guide](../how-to/scheduler-http-nixos.md),
[recovery guide](../how-to/stop-scheduled-work.md), and
[production-readiness tracker](https://github.com/r33drichards/mcp-js/issues/348).
MCP Events delivery and exactly-once external effects are not implemented promises.

## Upgrade embedded libraries

The default [Node.js, Python and static UniFFI builds](../install/embedded-libraries.md)
on Linux x86-64 require a full V8 Sandbox reservation. Match the host libc
and use the bindings from the same release. Check the
[runtime overhead](embedded-runtime.md) for applications that supply binary
data to the guest. The standalone server and HTTP client keep their existing
execution paths.

Back up the original runtime and store before changing heap profiles.
The new runtime rejects incompatible heaps without modifying them.
[Export and import the application state](../how-to/embedded-runtime.md#migrate-legacy-heaps)
with the matching runtimes in separate processes.

## Select the native SDK artifact separately

The native JavaScript SDK's glibc and musl assets target Linux x64. The standard
asset requires glibc 2.39+; Alpine uses the explicit musl tarball. These are
separate from server binaries and the HTTP client. Use the
[native SDK guide](../how-to/native-javascript-sdk.md) for host tools, lifecycle,
installation, and the current pinned-V8 build recipe.

## Release preparation checks

Build the docs with strict warnings, run generated-reference drift checks, check
links and browser rendering, and run the relevant storage/scheduler/SDK suites.
The [development guide](../how-to/development-validation.md) links reproducible
build and performance checks. Treat historical PR test counts as historical;
record the exact revision and outcomes used for the release decision.
