# Explicit authorization in hook chains

**Draft for discussion.** This proposal changes no runtime behavior.

## Problem statement

A pre-hook runs before an operation. It might log a request, normalize arguments,
reject invalid input or decide whether the caller has permission. When a logger
returns `true`, it means the chain can continue. It says nothing about whether
the requested action is permitted.

The [hooks framework](../../site-docs/concepts/hooks.md) already evaluates a
configured policy chain as the final pre-hook. We need a way to identify which
hooks have authority to grant permission and require a decision for each
protected execution. The motivating cases are [subprocess execution](https://github.com/r33drichards/mcp-js/pull/442)
and [run_js_file](https://github.com/r33drichards/mcp-js/pull/455).

## Goal

Keep authorization inside [HookChain](../../server/src/engine/hooks.rs).
For operations that require authorization, only explicitly designated
authorizers can grant permission. Ordinary hooks retain their ability to stop
a request. Preserve existing operation-specific restrictions and leave unrelated
operations unchanged.

## Proposed solution

### Separate timing from authority

Use the existing `policies` field for policy chains. Add an optional
`authorize` list for custom decision hooks, using the existing hook source
format. Both feed the same final authorization step. Keep `capabilities`
for host APIs a hook may call. Only trusted configuration assigns authority.

The following example illustrates the proposed schema.

```json
{
  "subprocess": {
    "pre": [
      { "url": "file:///etc/hooks/audit.js" },
      { "url": "file:///etc/hooks/normalize.js" }
    ],
    "authorize": [
      { "url": "file:///etc/hooks/permissions.js", "rule": "decide" }
    ]
  }
}
```

The audit hook may allow processing to continue. The normalizer may rewrite
arguments where supported. Only the permission check can approve the resulting
request. A refusal from any earlier hook still stops the chain.

### Validate configuration, then decide per execution

1. **Build the chain.** Each operation declares whether it requires authorization.
   Reject a protected configuration without a valid policy or explicit authorizer.
   An executor, post-hook or ordinary pre-hook cannot satisfy that requirement.
   Report the operation and the missing configuration field.
2. **Prepare the request.** Apply supported rewrites, normalization and any
   required injection before evaluating the final input. Preserve the trusted
   caller context separately from hook-provided fields.
3. **Decide.** Preserve the existing policy chain's internal decision rules.
   Require that chain, when present, and every custom authorizer to approve.
   A custom authorizer must return `true` or an explicit `allow: true` decision.
   Denial, abstention, missing decisions, invalid results, attempted rewrites,
   timeouts and errors stop execution. Preserve ordinary hooks' existing
   continuation semantics.
4. **Execute once per approval.** Pass the approved input unchanged to the
   executor. In a layered stack, reuse the final policy position and evaluate
   each execution reached through `next()` independently, including retries.
   Preserve gate mode's single terminal call. Post-hooks may filter results
   but cannot grant permission retroactively.

### Migrate without guessing intent

Start with shared contract tests and a fake executor that records its calls.
Integrate subprocess and `run_js_file` separately, using each operation's
supported configuration forms. Publish migration examples before enforcing
the new requirement. Leave loggers and transformations in `pre`. Move decision
logic into `authorize` or `policies`. Split hooks that both rewrite and approve.
Never silently promote an existing pre-hook. Keep the existing configuration
active if validation of a replacement fails.

## Success criteria

- [ ] A logger returning `true`, a validator, a rewrite, a post-hook or an
      executor alone cannot enable a protected operation.
- [ ] The authorizer sees the same effective input as the executor. An earlier
      veto prevents execution even when a later policy would allow it.
- [ ] A missing or invalid decision, timeout, error or denial produces zero
      executor calls for that attempt. Tests cover mixed policy and custom decisions.
- [ ] A retry with changed input gets a fresh decision. A denied retry leaves
      the executor call count unchanged.
- [ ] Existing policy-only configurations retain their decisions. Tests cover
      both supported configuration styles and migration of pre-only setups.
- [ ] Both initial integrations pass the shared contract tests. The hooks
      reference documents the role, return values, ordering and migration.

## Decisions for the next revision

1. **Configuration.** Prefer a dedicated `authorize` list for a visible decision
   boundary. Would an explicit role on a pre-hook be easier to migrate while
   still enforcing final ordering?
2. **Virtual executors.** Should an entirely virtual implementation require its
   own approval even when it never invokes a host operation? Provisionally
   keep the operation's authorization requirement for both executor types.
3. **Composition.** Start with unanimous approval across configured authorizers.
   Is there a use case for abstention when another authorizer explicitly allows?
