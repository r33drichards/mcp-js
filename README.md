# Rust line coverage

Measured [`883af65b`](https://github.com/r33drichards/mcp-js/commit/883af65b58a86854f24a2dcfb22ff5839c560ba8) · [Browse the latest main report](https://r33drichards.github.io/mcp-js/coverage/)

| Test suite | Lines covered | Missed | Coverage |
| --- | ---: | ---: | ---: |
| Main workspace | 49,198 / 59,559 | 10,361 | 82.60% |
| Scheduler core | 674 / 745 | 71 | 90.47% |
| Scheduler runner | 1,718 / 1,925 | 207 | 89.25% |
| Cluster DST (turmoil) | 2,459 / 2,821 | 362 | 87.17% |
| **All** | 52,110 / 62,756 | 10,646 | **83.04%** |

DST suites recompile production sources by path; the All row unions per-line hits across suites, so suite rows overlap and are not additive.

## Files with the most uncovered lines

| File | Missed | Coverage |
| --- | ---: | ---: |
| [`server/src/mcp_proxy/events/webhooks.rs`](https://github.com/r33drichards/mcp-js/blob/883af65b58a86854f24a2dcfb22ff5839c560ba8/server/src/mcp_proxy/events/webhooks.rs) | 568 | 6.27% |
| [`server/src/engine/mod.rs`](https://github.com/r33drichards/mcp-js/blob/883af65b58a86854f24a2dcfb22ff5839c560ba8/server/src/engine/mod.rs) | 453 | 83.38% |
| [`server/src/engine/module_loader.rs`](https://github.com/r33drichards/mcp-js/blob/883af65b58a86854f24a2dcfb22ff5839c560ba8/server/src/engine/module_loader.rs) | 435 | 73.18% |
| [`server/src/mcp_sse/proxy.rs`](https://github.com/r33drichards/mcp-js/blob/883af65b58a86854f24a2dcfb22ff5839c560ba8/server/src/mcp_sse/proxy.rs) | 397 | 0.00% |
| [`server/src/main.rs`](https://github.com/r33drichards/mcp-js/blob/883af65b58a86854f24a2dcfb22ff5839c560ba8/server/src/main.rs) | 361 | 82.08% |
| [`server/src/scheduled_worker.rs`](https://github.com/r33drichards/mcp-js/blob/883af65b58a86854f24a2dcfb22ff5839c560ba8/server/src/scheduled_worker.rs) | 340 | 24.44% |
| [`server/src/api.rs`](https://github.com/r33drichards/mcp-js/blob/883af65b58a86854f24a2dcfb22ff5839c560ba8/server/src/api.rs) | 328 | 66.19% |
| [`server/src/mcp_proxy/apps.rs`](https://github.com/r33drichards/mcp-js/blob/883af65b58a86854f24a2dcfb22ff5839c560ba8/server/src/mcp_proxy/apps.rs) | 314 | 37.45% |
| [`server/src/engine/ffi.rs`](https://github.com/r33drichards/mcp-js/blob/883af65b58a86854f24a2dcfb22ff5839c560ba8/server/src/engine/ffi.rs) | 306 | 87.74% |
| [`server/src/mcp.rs`](https://github.com/r33drichards/mcp-js/blob/883af65b58a86854f24a2dcfb22ff5839c560ba8/server/src/mcp.rs) | 288 | 76.72% |
| [`server/src/cluster.rs`](https://github.com/r33drichards/mcp-js/blob/883af65b58a86854f24a2dcfb22ff5839c560ba8/server/src/cluster.rs) | 282 | 86.88% |
| [`server/src/engine/hooks.rs`](https://github.com/r33drichards/mcp-js/blob/883af65b58a86854f24a2dcfb22ff5839c560ba8/server/src/engine/hooks.rs) | 257 | 91.93% |
| [`server/src/mcp_proxy/events/webhooks/worker.rs`](https://github.com/r33drichards/mcp-js/blob/883af65b58a86854f24a2dcfb22ff5839c560ba8/server/src/mcp_proxy/events/webhooks/worker.rs) | 248 | 0.00% |
| [`server/src/engine/heap_storage.rs`](https://github.com/r33drichards/mcp-js/blob/883af65b58a86854f24a2dcfb22ff5839c560ba8/server/src/engine/heap_storage.rs) | 247 | 77.48% |
| [`server/src/engine/fs.rs`](https://github.com/r33drichards/mcp-js/blob/883af65b58a86854f24a2dcfb22ff5839c560ba8/server/src/engine/fs.rs) | 244 | 86.31% |
