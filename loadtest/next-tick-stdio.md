# nextTick burst latency over MCP stdio

Measured on December 4, 2026 with the released mcp-v8 0.23.2 binary. Both
revisions of `server/src/engine/node_compat/process.js` were supplied as JS
to the same stateless `run_js` server, with empty host ops. This compares the
queue implementations, not two independently built server binaries.

| Callbacks | Before (`c33a7a2`) | After (`ec2c738`) | Speedup |
| ---: | ---: | ---: | ---: |
| 1,000 | 53.154 ms | 52.882 ms | 1.01× |
| 10,000 | 97.327 ms | 53.014 ms | 1.84× |
| 100,000 | 1,737.695 ms | 53.653 ms | 32.39× |

Each request queued one increment per callback, awaited a microtask, then
printed the count for the client to verify. Times are client-side round trips
excluding server startup. Each cell is the median of five requests after one
warm-up, alternating revision order between trials. Both revisions used a
128 MiB heap limit; a separate attempt at the default limit hit an OOM at
100,000 callbacks. A Cargo build was running during the measurements, so
small differences should not be treated as meaningful.
