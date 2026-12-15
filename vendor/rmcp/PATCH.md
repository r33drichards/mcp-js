# MCP subscription filter support

This is the published `rmcp` 3.14.0 source. The crates.io archive has
SHA-256 `a06d302d2b11ffd3eba944bad952c2acf98cc0b94bbe4f892fec3400bacd109b`.
The server uses a direct path dependency so standalone test workspaces also use the same SDK.
The scheduler workspace and the legacy HTTP+SSE SDK use their own versions.

The local changes extend `SubscriptionFilter` in `src/model.rs` with
`taskIds` and `eventsListChanged`, including intersection, subset and
capability checks. The sender and receiver in `src/service/{server,client}.rs`
enforce the acknowledged task IDs and accept exactly the Events catalog
notification under its corresponding flag. The vendored manifest excludes
upstream test targets and the Git hook installer.

To review the patch, extract the crates.io archive and run
`diff -ru rmcp-3.14.0/src vendor/rmcp/src`. Remove this patch once
an upstream release supports both filters and passes the wire tests in
`server/tests/mcp_proxy_e2e/extended_filters.rs`.
