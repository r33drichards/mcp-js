# Schedule your first JavaScript run

This lesson starts one experimental runner and one dedicated worker on loopback,
then observes a minute-based occurrence. You need a current `main` checkout,
Rust, Python 3, OpenSSL, curl, and three terminals in the repository root. Allow up to two minutes.
Read [feature status](../reference/scheduler-http-status.md): this is a local
lesson for the current runtime, not a production deployment recipe.

## Prepare an isolated configuration

In terminal 1:

```sh
cargo build --locked -p server --bin server
cargo build --locked --manifest-path scheduler-runner/Cargo.toml
export MCP_SCHEDULER_WORKER_TOKEN=local-tutorial-worker
export MCP_SCHEDULER_ADMISSION_TOKEN=local-tutorial-admission
export MCP_SCHEDULER_OPERATOR_TOKEN=local-tutorial-operator
export MCP_SCHEDULER_CLUSTER_TOKEN=local-tutorial-cluster
export MCP_SCHEDULE_LESSON="$(mktemp -d)"
openssl genpkey -algorithm ED25519 -out "$MCP_SCHEDULE_LESSON/runner-key.pem"
export MCP_SCHEDULER_RUNNER_SIGNING_KEY="$(openssl pkey -in "$MCP_SCHEDULE_LESSON/runner-key.pem" -outform DER | base64 | tr -d '=\n')"
export MCP_SCHEDULER_RUNNER_PUBLIC_KEY="$(openssl pkey -in "$MCP_SCHEDULE_LESSON/runner-key.pem" -pubout -outform DER | tail -c 32 | base64 | tr -d '=\n')"
python3 - <<'PYTHON'
import datetime, json, os
from pathlib import Path
root = Path(os.environ['MCP_SCHEDULE_LESSON'])
worker_ops = [
    'scheduler_reserve', 'scheduler_submit', 'scheduler_admit', 'scheduler_cancel',
    'scheduler_status', 'scheduler_read', 'scheduler_write', 'scheduler_flush',
    'scheduler_open', 'scheduler_secret', 'scheduler_entropy'
]
service = root / 'service.rego'
service.write_text(Path('policies/service.rego').read_text() +
    '\nallow if { input.caller == "service"; input.operation in ' + json.dumps(worker_ops) + ' }\n')
policies = {
    'service': {'policies': [{'url': service.as_uri()}]},
    'console': {'pre': [{'url': 'inline:js:function pre(i){return {allow:i.level===0}}'}]},
    'runtime': {'pre': [{'url': 'inline:js:function pre(i){return {allow:i.session==="lesson"}}'}]}
}
(root / 'policies.json').write_text(json.dumps(policies))
worker = {
    'namespace': 'lesson', 'worker_id': 'lesson-worker',
    'data_dir': str(root / 'worker-store'),
    'bearer_env': 'MCP_SCHEDULER_WORKER_TOKEN',
    'admission_bearer_env': 'MCP_SCHEDULER_ADMISSION_TOKEN',
    'admission_urls': ['http://127.0.0.1:4501']
}
runner = {
    'service_operations': worker_ops + [
        'cluster_open', 'cluster_read', 'cluster_scan', 'cluster_write', 'cluster_flush',
        'cluster_bind', 'cluster_accept', 'cluster_receive', 'cluster_respond', 'cluster_rpc',
        'cluster_entropy', 'scheduler_bind', 'runtime.environment', 'runtime.signal', 'diagnostics.log'
    ],
    'node_id': 'lesson-runner', 'advertise_addr': '127.0.0.1:4401',
    'cluster_port': 4401, 'peers': [], 'data_dir': str(root / 'runner-store'),
    'cluster_bearer_env': 'MCP_SCHEDULER_CLUSTER_TOKEN',
    'cluster_signing_key_env': 'MCP_SCHEDULER_RUNNER_SIGNING_KEY',
    'cluster_public_key_envs': {
        'lesson-runner': 'MCP_SCHEDULER_RUNNER_PUBLIC_KEY'
    },
    'admission_addr': '127.0.0.1:4501',
    'admission_bearer_env': 'MCP_SCHEDULER_ADMISSION_TOKEN',
    'management': {
        'addr': '127.0.0.1:4601',
        'bearer_env': 'MCP_SCHEDULER_OPERATOR_TOKEN'
    },
    'schedules': [],
    'remote': {
        'url': 'http://127.0.0.1:8080',
        'bearer_env': 'MCP_SCHEDULER_WORKER_TOKEN',
        'expires_at': (datetime.datetime.now(datetime.timezone.utc) +
                       datetime.timedelta(hours=1)).isoformat(),
        'session': 'lesson', 'timeout_seconds': 5, 'heap_mb': 32,
        'namespace': 'lesson', 'worker_id': 'lesson-worker'
    }
}
for name, value in [('worker', worker), ('runner', runner)]:
    (root / (name + '.json')).write_text(json.dumps(value))
print(root)
PYTHON
MCP_SCHEDULED_WORKER_CONFIG="$MCP_SCHEDULE_LESSON/worker.json" \
  ./target/debug/server --heap-store none --http-port 8080 --bind-host 127.0.0.1 \
  --policies-json "$MCP_SCHEDULE_LESSON/policies.json"
```

These four bearer values and the generated voter key are disposable lesson
credentials. Keep this experiment on loopback; use existing managed credentials in a real installation. The worker
exposes only scheduled routes, so `/api/exec` and HTTP functions are absent. The
runner management listener has a distinct operator credential. This lesson leaves
remote recovery disabled by omitting `recovery_bearer_env`.

## Start the timer runner

In terminal 2, set `MCP_SCHEDULE_LESSON` to the directory printed above:

```sh
export MCP_SCHEDULE_LESSON=/tmp/REPLACE_WITH_PRINTED_DIRECTORY
export MCP_SCHEDULER_WORKER_TOKEN=local-tutorial-worker
export MCP_SCHEDULER_ADMISSION_TOKEN=local-tutorial-admission
export MCP_SCHEDULER_OPERATOR_TOKEN=local-tutorial-operator
export MCP_SCHEDULER_CLUSTER_TOKEN=local-tutorial-cluster
export MCP_SCHEDULER_RUNNER_SIGNING_KEY="$(openssl pkey -in "$MCP_SCHEDULE_LESSON/runner-key.pem" -outform DER | base64 | tr -d '=\n')"
export MCP_SCHEDULER_RUNNER_PUBLIC_KEY="$(openssl pkey -in "$MCP_SCHEDULE_LESSON/runner-key.pem" -pubout -outform DER | tail -c 32 | base64 | tr -d '=\n')"
scheduler-runner/target/debug/mcp-js-scheduler-runner "$MCP_SCHEDULE_LESSON/runner.json"
```

Type this line into the running runner process:

```json
{"action":"status"}
```

Repeat until the response reports `owner_acquired: true`. Election alone is not
ownership; the runner must commit acquisition before it can schedule work.

## Create and observe one schedule

Type each command into the runner, one line at a time:

```json
{"action":"create","definition":{"name":"lesson","code":"console.log('scheduled hello')","cron":"* * * * *","timezone":"UTC","policy":{"missed":"Skip","overlap":"Skip","retry":{"max_retries":0,"delay_seconds":0}}}}
{"action":"list"}
```

Creation returns a schedule `id`. The list shows its next calendar due time.
After the next minute boundary, type `list` again. An occurrence should reach
`Succeeded`; `Running` is an intermediate state. The worker executes actual
JavaScript, and the runner observes completion rather than treating HTTP 202 as
success. The worker policy grants `console.log` independently of the runner’s service operations.

## Inspect the same runner through HTTP and MCP

In terminal 3, set the disposable operator token and inspect the runner:

```sh
export MCP_SCHEDULER_OPERATOR_TOKEN=local-tutorial-operator
curl --fail-with-body http://127.0.0.1:4601/scheduler/v1/status \
  -H "Authorization: Bearer $MCP_SCHEDULER_OPERATOR_TOKEN"
curl --fail-with-body http://127.0.0.1:4601/scheduler/v1/schedules \
  -H "Authorization: Bearer $MCP_SCHEDULER_OPERATOR_TOKEN"
```

The responses contain the ownership and schedule state you inspected through
stdin. The list identifies itself as a stale local view. Now request the same
list over the runner's MCP endpoint:

```sh
curl --fail-with-body http://127.0.0.1:4601/mcp \
  -H "Authorization: Bearer $MCP_SCHEDULER_OPERATOR_TOKEN" \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -H 'MCP-Protocol-Version: 2026-07-28' \
  -H 'Mcp-Method: tools/call' \
  -H 'Mcp-Name: scheduler_list' \
  --data-binary '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"scheduler_list","arguments":{},"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientInfo":{"name":"management-lesson","version":"1"},"io.modelcontextprotocol/clientCapabilities":{}}}}'
```

The MCP content contains the same list shape. A request without the management
bearer returns 401, and the worker/admission tokens cannot authorize these calls.

## Stop future occurrences

Use the returned schedule ID (1 in fresh lesson storage):

```json
{"action":"disable","id":1}
{"action":"list"}
```

The schedule is disabled. A run already admitted may finish. Stop both processes
with Ctrl-C after observing the result. Next, learn to
[cancel a specific occurrence](../how-to/stop-scheduled-work.md) and read why
[admission does not guarantee exactly-once effects](../concepts/scheduler-admission.md).
