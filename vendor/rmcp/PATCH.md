# Local rmcp changes

This is the published `rmcp` 3.14.0 source. The crates.io archive has
SHA-256 `a06d302d2b11ffd3eba944bad952c2acf98cc0b94bbe4f892fec3400bacd109b`.
The server uses a direct path dependency so standalone test workspaces also use the same SDK.
The scheduler workspace and the legacy HTTP+SSE SDK use their own versions.

To review the patches, extract the crates.io archive and run
`diff -ru rmcp-3.14.0/src vendor/rmcp/src`.

## MCP subscription filter support

The local changes extend `SubscriptionFilter` in `src/model.rs` with
`taskIds` and `eventsListChanged`, including intersection, subset and
capability checks. The sender and receiver in `src/service/{server,client}.rs`
enforce the acknowledged task IDs and accept exactly the Events catalog
notification under its corresponding flag. The vendored manifest excludes
upstream test targets and the Git hook installer.

Remove the subscription changes once
an upstream release supports both filters and passes the wire tests in
`server/tests/mcp_proxy_e2e/extended_filters.rs`.

## OAuth response limits

`AuthorizationManager::new_with_max_response_bytes` in `src/transport/auth.rs`
lets the server apply its response limit to the authorization-code exchange.
It requires a positive size and uses the same address resolver and redirect
rules as `AuthorizationManager::new`. The client checks each chunk before
appending it. Existing SDK constructors keep the 1 MiB default.

Remove this change when upstream supports configurable response limits
on its standard address-filtering client.
