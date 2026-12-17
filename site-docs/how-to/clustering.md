# Clustering & replication (Raft)

This guide covers the common tasks for running mcp-v8 in a multi-node Raft cluster: configuring individual nodes, joining an existing cluster, fronting the cluster with a load balancer, and tuning timing parameters.

## Authorize cluster and scheduled-worker operations

To restrict cluster infrastructure, set `MCP_V8_POLICIES_JSON` or pass
`--policies-json` on each server. This policy is optional for the CLI.
The local `service` chain evaluates each internal operation separately.
The cluster token authenticates peers. The chain decides which peers a
node may contact and which local effects it may perform. For a metadata
voter, start with this entry in the policies file.

```json
{"service":{"policies":[{"url":"file:///etc/mcp/cluster.rego"}]}}
```

The following example permits outbound Raft calls to two specific peers.
Inbound requests still require the cluster token. Change the peer addresses
for each voter. Add the storage and transport operations required by your
deployment if the same node also serves guest code.

```rego
package mcp.service
default allow = false
allow if {
    input.operation in {
        "cluster_open", "cluster_read", "cluster_scan", "cluster_write",
        "cluster_flush", "cluster_bind", "cluster_accept", "cluster_receive",
        "cluster_respond", "cluster_entropy", "runtime.signal", "diagnostics.log"
    }
}
allow if {
    input.operation == "cluster_rpc"
    input.metadata.peer in {"node2:4000", "node3:4000"}
}
```

```bash
export MCP_V8_POLICIES_JSON=/etc/mcp/policies.json
```

Each election, heartbeat, forwarded request and retry checks `cluster_rpc`
with the peer and action. The policy sees neither bearer tokens nor message
bodies. Persistence checks include the store name. A denied durable write
or flush stops the voter before it can acknowledge uncommitted state.

| Caller | Additional service operations |
|---|---|
| Scheduled worker startup | `runtime.environment`, `scheduler_secret` with the reference name, `scheduler_open`, `scheduler_entropy` |
| Worker admission and execution | `scheduler_reserve`, `scheduler_admit` per origin, `scheduler_submit`, `scheduler_status`, `scheduler_cancel` |
| Worker ledger and admission receipts | `scheduler_read`, `scheduler_write`, `scheduler_flush` |
| Disposable execution process | `worker_prepare`, `worker_launch`, `worker_request`, `worker_response`, `worker_read`, `worker_write` and the corresponding MCP operations |

The standalone scheduler runner has no V8 dependency. Its configuration
accepts a `service_operations` array of exact operation names. Include
`runtime.signal` for shutdown, `scheduler_bind` for its admission and
management listeners and `diagnostics.log` for stderr. List
each required scheduler and cluster operation above. Missing grants deny
the operation. Host-supplied native callbacks can further restrict each
attempt by metadata.

## Configure a node with cluster flags

Every node needs the same `MCP_V8_CLUSTER_TOKEN`. Generate it once with
`openssl rand -hex 32` and provision it through the environment on each node.
Set `MCP_V8_CLUSTER_BIND_HOST` to the node's private interface address when
peers run on different hosts. The listener defaults to loopback.
Raft traffic carries the bearer credential over HTTP, so keep it on a
trusted private network or an encrypted tunnel.

Use `--cluster-port` to start Raft networking. A node can also serve MCP over
HTTP, SSE or stdio. A metadata-only node serves only Raft.

```bash
mcp-v8 --heap-store s3 --s3-bucket my-mcp-blobs \
  --http-port=3000 \
  --cluster-port=4000 \
  --node-id=node1 \
  --peers=node2@node2:4000,node3@node3:4000
```

Key flags:

| Flag | Purpose |
|------|---------|
| `--cluster-port` | Port the Raft HTTP server listens on (required to enable cluster mode) |
| `--node-id` | Unique identifier for this node (default `node1`) |
| `--peers` | Comma-separated list of peer addresses in `id@host:port` format |

Each peer entry in `--peers` gives the node a name and a Raft address. A node does not need to list itself — only the other members.

For a three-node heap-enabled cluster, use an existing shared bucket and AWS
credentials on every host, then run processes with symmetric peer lists:

```bash
# node1
mcp-v8 --heap-store s3 --s3-bucket my-mcp-blobs --http-port=3000 --cluster-port=4000 --node-id=node1 \
       --peers=node2@node2:4000,node3@node3:4000

# node2
mcp-v8 --heap-store s3 --s3-bucket my-mcp-blobs --http-port=3000 --cluster-port=4000 --node-id=node2 \
       --peers=node1@node1:4000,node3@node3:4000

# node3
mcp-v8 --heap-store s3 --s3-bucket my-mcp-blobs --http-port=3000 --cluster-port=4000 --node-id=node3 \
       --peers=node1@node1:4000,node2@node2:4000
```

## Set the advertise address

By default each node advertises itself as `{node_id}:{cluster_port}` to its peers. If that name is not resolvable from peer machines — for example when running on bare metal with IP addresses — override it with `--advertise-addr`:

```bash
mcp-v8 --http-port=3000 --cluster-port=4000 --node-id=node1 \
       --advertise-addr=10.0.0.1:4000 \
       --peers=node2@10.0.0.2:4000,node3@10.0.0.3:4000
```

The advertise address is stored in the Raft metadata and propagated to followers via heartbeats, so all members stay in sync about peer locations.

## Join an existing cluster

Use `--join` to add a new node to a running cluster. The `--join` value is the `host:port` of any existing cluster member (the request is forwarded to the leader automatically):

```bash
mcp-v8 --http-port=3000 --cluster-port=4000 --node-id=node4 \
       --advertise-addr=node4:4000 \
       --join=node1:4000
```

At startup the node sends a `POST /raft/join` to the seed address. The leader registers the new peer and begins replicating the log to it. There is no need to restart the existing nodes.

## Run a metadata-only node

Pass `--metadata-only` to participate only in Raft metadata replication.
Any configured service policy still applies. Guest execution, MCP and the REST sidecar
are disabled. The node serves Raft HTTP routes on `--cluster-port`.

```bash
mcp-v8 --metadata-only --cluster-port=4000 --node-id=meta1 \
       --advertise-addr=meta1:4000 \
       --peers=meta2@meta2:4000,meta3@meta3:4000
```

`--metadata-only` requires `--cluster-port` and rejects `--http-port`, `--sse-port`, and all JS-execution configuration (`--wasm-module`, `--mcp-server`, `--allow-run-js-file`, and so on) at startup — whether set on the command line, via `MCP_V8_*` environment variables, or in a `--config` file — so a metadata node cannot be misconfigured into executing code.

A typical topology anchors the metadata quorum on a small set of stable metadata-only voters and lets the JS-executing nodes join and leave as non-voting learners, so worker churn never affects availability:

```bash
# Three stable metadata-only voters hold the quorum.
mcp-v8 --metadata-only --cluster-port=4000 --node-id=meta1 \
       --advertise-addr=meta1:4000 --peers=meta2@meta2:4000,meta3@meta3:4000

# Ephemeral workers execute JS and replicate metadata as learners.
mcp-v8 --http-port=3000 --heap-store=s3 --s3-bucket=my-heaps \
       --cluster-port=4000 --node-id=worker1 --advertise-addr=worker1:4000 \
       --join=meta1:4000 --join-as-learner
```

A metadata-only node is a full Raft member: it can be elected leader or serve as a replica, and it exposes the same `/raft/*` and `/data/*` endpoints as any other node. Remember that heap snapshot and fs blob *content* is not replicated by Raft — pair this topology with a shared storage backend (`--heap-store s3` / `--fs-store s3`) so workers can resolve the snapshots the replicated metadata refers to.

## Put a load balancer in front

Point the load balancer at each node's MCP port (not the cluster port). The cluster port is for inter-node Raft traffic only and should not be exposed to clients.

The following nginx snippet matches the setup in `nginx-cluster.conf`:

```nginx
upstream mcp_cluster {
    server node1:3000;
    server node2:3000;
    server node3:3000;
}

server {
    listen 8080;

    location /mcp {
        proxy_pass         http://mcp_cluster;
        proxy_http_version 1.1;
        proxy_set_header   Host $host;
        proxy_set_header   Connection '';
        proxy_buffering    off;
        proxy_cache        off;
        proxy_read_timeout 3600s;
        proxy_send_timeout 3600s;
    }

    location /health {
        proxy_pass         http://mcp_cluster/raft/status;
        proxy_http_version 1.1;
    }
}
```

`proxy_buffering off` and `proxy_set_header Connection ''` are required to keep SSE streams and Streamable HTTP responses intact. The `/health` location provides a convenient readiness check that returns the Raft status of whichever backend node nginx selects.

## Tune heartbeat and election timeouts

The defaults (100 ms heartbeat, 300–500 ms election window) suit low-latency local networks. For containers or cloud environments with variable latency, increase all three values as shown in `docker-compose.cluster.yml`:

```bash
mcp-v8 --http-port=3000 --cluster-port=4000 --node-id=node1 \
       --peers=node2@node2:4000,node3@node3:4000 \
       --heartbeat-interval=200 \
       --election-timeout-min=1000 \
       --election-timeout-max=2000
```

Guidelines:

- `--heartbeat-interval` should be well below `--election-timeout-min` so followers receive heartbeats before their timers fire. A ratio of 1:5 or greater is recommended.
- `--election-timeout-min` and `--election-timeout-max` define the random window from which each follower picks its timer. A wider window reduces split-vote collisions.
- All three values are in milliseconds.

## Check cluster status

Query the Raft status of any node directly on its cluster port:

```bash
curl -fsS -H "Authorization: Bearer $MCP_V8_CLUSTER_TOKEN" http://node1:4000/raft/status | jq '{role, leader_id, term, commit_index}'
```

A healthy cluster has exactly one node with `"role": "Leader"`. All nodes should converge on the same `commit_index` within a few heartbeat intervals.

## Persist the cluster database

Each node stores its Raft metadata (current term, voted-for, log, peer list) in a sled database at `{session-db-path}/cluster-{node-id}`. With the default `--session-db-path=/tmp/mcp-v8-sessions`, node1's cluster DB is at `/tmp/mcp-v8-sessions/cluster-node1`.

Mount a persistent volume at `--session-db-path` so a restarting node can rejoin the cluster without losing its log:

```bash
mcp-v8 --http-port=3000 --cluster-port=4000 --node-id=node1 \
       --session-db-path=/var/lib/mcp-v8/sessions \
       --peers=node2@node2:4000,node3@node3:4000
```

## See also

- [Concepts: Clustering & replication (Raft)](../concepts/clustering.md)
- [Concepts: Heap storage backends](../concepts/storage-backends.md)
- [Concepts: Transports](../concepts/transports.md)
- [Concepts: Stateful sessions & heap snapshots](../concepts/sessions-and-heaps.md)
- [Reference: CLI flags](../reference/cli-flags.md)
