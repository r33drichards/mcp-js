# Plan for sandboxed V8 buffers in the embedded library

This document records the original opt-in implementation in #459. See the
[current build and upgrade guide](README.md) for the Linux defaults and
legacy heap recovery.

## Problem statement

An application that embeds mcp-js needs to run JavaScript in its own process,
keep native callbacks and persistent heaps, and ship without a worker executable.
[PR #447](https://github.com/r33drichards/mcp-js/pull/447) proposes disposable
workers for crash isolation. That model does not meet the single-process requirement.

Today the [engine](../../server/src/engine/mod.rs) counts ArrayBuffer backing
memory separately from V8's managed heap. Its Rust allocator can return memory
anywhere in the host address space. The V8 Sandbox requires buffer data inside
its reserved region. Enabling it removes the Rust allocator API and several
ways Deno currently transfers Rust-owned bytes to JavaScript. Switching to
V8's default allocator alone would lose the existing per-isolate budget.

## Goal

Offer an opt-in embedded build that keeps JavaScript in the host process,
places buffer data inside the V8 Sandbox and enforces the existing ArrayBuffer
budget on fresh and restored isolates. A routine budget refusal should produce
a handled error and leave the host able to run another script.

The sandbox limits the effects of some memory corruption. A fatal V8 error can
still terminate the host. The buffer budget does not cap total process memory,
WebAssembly linear memory or temporary snapshot copies. The standalone server's
worker policy stays unchanged.

## Proposed solution

The linked Linux x86-64 build now passes the in-process smoke tests
and the typed-array snapshot round trip. The CI workflow compares the
lockfiles from direct preparation and the Nix development shell.

### 1. Keep the patches in mcp-js

Start from [rusty_v8 152.2.0](https://github.com/denoland/rusty_v8/releases/tag/v152.2.0)
and the [pinned Deno fork](https://github.com/r33drichards/deno_core/tree/986c8b20c87024cc335cf18f6d14d55c0719a394).
Keep ordered diffs under `patches/rusty_v8/` and `patches/deno_core/`. Use one
manifest of revisions, checksums and patch order for Nix `applyPatches` and
a non-Nix preparation script. Verify inputs and apply patches to clean sources
before Cargo resolves dependencies. Fail on drift. No new fork is required.

Use Cargo path overrides in the prepared workspace. Override crates.io `v8`
and the Git source for `deno_core`. Keep Deno's workspace intact so its local
`serde_v8` and `deno_ops` resolve together. Exclude generated trees from the
outer workspace and keep ordinary builds usable from a clean checkout.

### 2. Make buffer allocation fallible

Wrap V8's sandbox-aware default allocator in the native bindings. Reserve
bytes atomically per isolate, undo failed reservations and release the charge
when V8 frees the backing store. Delegate page allocation to V8. Expose a
Rust allocation API that can return failure using V8's `kReturnNull` mode.

In `deno_core` and `serde_v8`, copy Rust-owned data into V8-owned buffers
for typed arrays, `BytesMut`, encoding, binary modules and serialization.
Reuse compatible V8-owned storage. Update `deno_ops` to propagate allocation
errors for owned buffer returns. Preserve byte lengths, element counts and
empty buffers.

### 3. Integrate the embedded build and persistent heaps

Forward a `v8-sandbox` feature to `v8_enable_sandbox`, which enables pointer
compression. Build the patched native archive and matching bindings together.
Align the Python Cargo override, Nix inputs and release jobs. Cache by target,
build flags, source revisions and patch hashes. Verify the linked runtime's
sandbox status before publishing an artifact.

Use the same allocator configuration for ordinary execution and SnapshotCreator.
Record the runtime version, sandbox and compression settings, extension set and
snapshot format alongside persisted heaps. Check compatibility before V8 loads
a snapshot. Record the backing-store bytes needed for restore so an
over-budget heap can be rejected before deserialization. Keep legacy heaps readable with the original build and return a
clear error for incompatible restores. Never overwrite the original on failure.

## Success criteria

- [ ] Clean Nix and non-Nix builds resolve the same patched crate versions.
      CI detects a changed source checksum or a patch that no longer applies.
- [x] Native tests confirm the sandbox is active in the opt-in build. The
      default build still passes its existing tests without generated sources.
- [x] Python and Node embedding tests run JavaScript without a worker binary
      or child process. Node host callbacks and existing WASM tests pass.
- [x] Tests cover allocations below, at and above the remaining buffer budget,
      including concurrent isolates. Refused requests leave accounting unchanged.
      The host completes a subsequent execution and freed buffers release their charge.
- [x] Rust-to-JavaScript conversions preserve binary data and return a handled
      error on budget refusal. Test empty buffers and multi-byte typed arrays.
- [x] Save, restore and resave a heap containing a known typed array. Verify
      its bytes and restored charge, then check that all charges clear after
      teardown. Reject incompatible or over-budget heaps before deserialization.
- [x] Compare peak resident memory and latency against the default build for
      binary transfers and repeated snapshot cycles. Record the copy overhead
      and any growth across cycles before considering a default change.
