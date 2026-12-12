# Require an explicit policy for every I/O operation

**Draft for discussion.** This plan changes no runtime behavior.

## Problem statement

A pre-hook might log a request, normalize arguments or reject invalid input.
A logger returning `true` means processing can continue. It grants no
permission to read, write or call a host service.

[Subprocess execution](https://github.com/r33drichards/mcp-js/pull/442) and
[run_js_file](https://github.com/r33drichards/mcp-js/pull/455) motivate a
shared rule across all I/O. Adding an operation should never require its
author to remember to opt into authorization.

## Goal

**No applicable policy, no I/O.** Every I/O attempt mediated by mcp-js
requires an explicit allow decision on the final request. Pure computation
can run without a policy. Apply the same rule in embedded and server modes.

Cover reads as well as writes, including filesystem access, module loading,
network traffic, process execution, standard streams, artifacts, persistent
heaps, MCP tools and host callbacks. Include I/O initiated by hooks, virtual
executors, background jobs and the runtime itself. Treat unknown operation
types as denied until classified.

## Proposed solution

### Use the existing policy step

Keep the decision inside [HookChain](../../server/src/engine/hooks.rs).
Use the existing `policies` configuration and final policy step described in
the [hooks reference](../../site-docs/concepts/hooks.md). A separate
`authorize` list is unnecessary. Ordinary pre-hooks may veto or transform a
request. A hook capability makes an API available, but only the applicable
policy can authorize its use.

For example, the audit hook can observe a request. The policy decides
whether the operation may proceed.

```json
{
  "fetch": {
    "pre": [{ "url": "file:///etc/hooks/audit.js" }],
    "policies": [{ "url": "file:///etc/policies/fetch.rego" }]
  }
}
```

### Enforce the decision at execution

1. **Configure.** Leave unconfigured I/O disabled. Reject attempts to enable
   I/O with an empty, invalid or missing policy. Identify the operation in the
   error and retain the last valid configuration on a failed reload.
2. **Prepare.** Apply supported rewrites, normalization and injection. Keep
   the caller identity and origin under host control. Any I/O needed during
   preparation requires its own decision before it occurs.
3. **Decide.** Evaluate the policy chain on the effective request. Proceed
   only on an explicit allow. Denial, no matching rule, an absent or malformed
   result, evaluation errors and timeouts all stop the operation.
4. **Execute.** Pass the approved input unchanged to the real or virtual
   executor. Recheck each retry, redirect and execution through `next()`.
   Post-hooks can filter a result but cannot authorize an earlier effect.

### Account for nested I/O and startup

A hook that writes an audit record needs its own write policy, even when
the parent request has been approved. Evaluate nested effects through the
policy step without re-entering the same user hooks. Deny evaluation cycles.
A host callback requires approval at dispatch. The host remains responsible
for effects it performs outside the runtime's control.

Start from an explicit policy supplied in memory by the host or launcher.
Use it to authorize bootstrap I/O such as loading a policy file or contacting
a remote evaluator. A remote evaluator cannot authorize its own initial
connection. If the required decision cannot be made locally, deny the I/O.

### Roll out the contract

Inventory I/O operations and record each operation's policy, caller context,
executor and tests. Start with subprocess and `run_js_file`, then cover the
remaining categories before declaring the requirement met. Document the
breaking change for hook-only configurations. Keep observers and transformers
in `pre` and add an explicit policy for each intended effect.

## Success criteria

- [ ] Without policies, pure computation succeeds and all attempted I/O is denied.
- [ ] Every registered I/O operation in both modes passes shared allow and
      deny tests. New unclassified operations fail closed.
- [ ] A pre-hook returning true, an executor or a capability alone cannot
      enable I/O. An earlier veto still stops an otherwise allowed request.
- [ ] Missing, invalid, undefined, timed-out and denied decisions produce zero
      calls to the corresponding executor, verified with a recording fake.
- [ ] Each real or virtual execution uses the exact approved input. Retries,
      redirects and nested hook I/O receive independent decisions.
- [ ] Tests cover bootstrap policy loading, remote evaluator access, cycles
      and failed reloads. No startup path grants implicit permission.
- [ ] Migration examples cover the server and embedded APIs, including
      policy-only configurations and hooks that perform their own I/O.

## Next design decision

How should CLI and embedded callers supply the initial in-memory policy?
Compare an inline policy document with a typed host configuration using the
same startup and denial tests.
