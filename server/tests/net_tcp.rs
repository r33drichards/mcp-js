//! Loopback-only TCP capability: node:net / node:http servers and clients.
//!
//! Off by default — without a NetTcpConfig the shims keep their inert,
//! capability-model-explaining behavior. With it, traffic works but only
//! over the loopback interface.

#[path = "support/approval.rs"]
mod approval;

use std::sync::Once;

use server::engine::{ExecutionConfig, execute_stateless, initialize_v8, net_tcp::NetTcpConfig};

static INIT: Once = Once::new();

fn run_with_net(code: &str) -> Result<String, String> {
    INIT.call_once(initialize_v8);
    let (result, _) = execute_stateless(
        code,
        ExecutionConfig::new(64 * 1024 * 1024)
            .io_hooks(approval::network())
            .maybe_net_tcp_config(Some(NetTcpConfig::default())),
    );
    result
}

fn run_without_net(code: &str) -> Result<String, String> {
    INIT.call_once(initialize_v8);
    let (result, _) = execute_stateless(code, ExecutionConfig::new(64 * 1024 * 1024));
    result
}

#[test]
fn net_disabled_by_default() {
    let result = run_without_net(
        r#"
        const net = await import('node:net');
        const http = await import('node:http');
        let threw = 0;
        try { net.createServer(); } catch (e) {
            if (/not supported/.test(e.message)) threw++;
        }
        try { http.createServer(); } catch (e) {
            if (/not supported/.test(e.message)) threw++;
        }
        if (threw !== 2) throw new Error('expected capability errors, got ' + threw);
        "#,
    );
    assert!(result.is_ok(), "disabled-mode contract failed: {result:?}");
}

#[test]
fn net_echo_round_trip() {
    let result = run_with_net(
        r#"
        const net = await import('node:net');
        const echoed = await new Promise((resolve, reject) => {
            const server = net.createServer((socket) => {
                socket.on('data', (data) => socket.end(data));
            });
            server.listen(0, () => {
                const port = server.address().port;
                if (!(port > 0)) return reject(new Error('bad port'));
                const client = net.connect(port, '127.0.0.1', () => {
                    client.write('ping');
                });
                let received = '';
                client.on('data', (data) => { received += data; });
                client.on('close', () => server.close(() => resolve(received)));
                client.on('error', reject);
            });
        });
        if (echoed !== 'ping') throw new Error('echo mismatch: ' + echoed);
        "#,
    );
    assert!(result.is_ok(), "echo round trip failed: {result:?}");
}

#[test]
fn http_server_and_client_round_trip() {
    let result = run_with_net(
        r#"
        const http = await import('node:http');
        const outcome = await new Promise((resolve, reject) => {
            const server = http.createServer((req, res) => {
                let body = '';
                req.on('data', (chunk) => { body += chunk; });
                req.on('end', () => {
                    res.writeHead(201, { 'X-Echo': req.headers['x-probe'] });
                    res.end('got:' + req.method + ':' + req.url + ':' + body);
                });
            });
            server.listen(0, () => {
                const request = http.request({
                    port: server.address().port,
                    method: 'POST',
                    path: '/target',
                    headers: { 'X-Probe': 'v1' },
                }, (res) => {
                    let body = '';
                    res.on('data', (chunk) => { body += chunk; });
                    res.on('end', () => server.close(() => resolve({
                        status: res.statusCode,
                        echo: res.headers['x-echo'],
                        body,
                    })));
                });
                request.on('error', reject);
                request.end('payload');
            });
        });
        if (outcome.status !== 201) throw new Error('status: ' + outcome.status);
        if (outcome.echo !== 'v1') throw new Error('header echo: ' + outcome.echo);
        if (outcome.body !== 'got:POST:/target:payload') {
            throw new Error('body: ' + outcome.body);
        }
        "#,
    );
    assert!(result.is_ok(), "http round trip failed: {result:?}");
}

#[test]
fn dgram_round_trip() {
    let result = run_with_net(
        r#"
        const dgram = await import('node:dgram');
        const { Buffer } = await import('node:buffer');
        const got = await new Promise((resolve, reject) => {
            const receiver = dgram.createSocket('udp4');
            const sender = dgram.createSocket('udp4');
            receiver.on('error', reject);
            sender.on('error', reject);
            receiver.on('message', (msg, rinfo) => {
                receiver.close(() => sender.close(() => resolve({
                    text: msg.toString(),
                    isBuffer: Buffer.isBuffer(msg),
                    family: rinfo.family,
                    hasPort: rinfo.port > 0,
                })));
            });
            receiver.bind(0, () => {
                sender.send('datagram', receiver.address().port, '127.0.0.1');
            });
        });
        if (got.text !== 'datagram' || !got.isBuffer || got.family !== 'IPv4' || !got.hasPort) {
            throw new Error('dgram round trip mismatch: ' + JSON.stringify(got));
        }
        "#,
    );
    assert!(result.is_ok(), "dgram round trip failed: {result:?}");
}

#[test]
fn non_loopback_addresses_are_refused() {
    let result = run_with_net(
        r#"
        const net = await import('node:net');
        // Wildcard binds are rewritten to loopback rather than exposed.
        const server = net.createServer();
        const bound = await new Promise((resolve, reject) => {
            server.on('error', reject);
            server.listen(0, '0.0.0.0', () => resolve(server.address().address));
        });
        if (bound !== '127.0.0.1') throw new Error('wildcard bind not pinned: ' + bound);
        await new Promise((resolve) => server.close(resolve));

        // Outbound connections to non-loopback addresses are refused.
        const error = await new Promise((resolve) => {
            const socket = net.connect(80, '93.184.216.34');
            socket.on('error', resolve);
        });
        if (!/loopback/.test(String(error.message))) {
            throw new Error('expected loopback refusal, got: ' + error.message);
        }
        "#,
    );
    assert!(
        result.is_ok(),
        "loopback pinning contract failed: {result:?}"
    );
}

// The post hook reports the allocated port or id in its denial so the test
// can check the resource while the same isolate and registry are still live.
fn run_with_denied_handles(code: &str) -> Result<String, String> {
    use serde_json::{Value, json};
    use server::engine::hooks::{Hook, HookBuilder, HookCaps};
    use std::sync::Arc;

    let chain = |protocol: &str| {
        let hooks = HookBuilder::new(
            protocol,
            HookCaps {
                input_mutation: false,
                post: true,
            },
        )
        .pre(Hook::native(|_| Ok(Some(json!({"allow":true})))))
        .post(Hook::native(|payload| {
            let input = &payload["input"];
            let key = match input["operation"].as_str() {
                Some("listen" | "bind") if input["host"] == "localhost" => {
                    return Ok(Some(json!({"output":{"result":"{}"}})));
                }
                Some("listen" | "bind") if input["host"] == "127.0.0.1" && input["port"] == 0 => {
                    "port"
                }
                Some("connect" | "accept") => "rid",
                _ => return Ok(None),
            };
            let raw = payload["output"]["result"]
                .as_str()
                .ok_or("missing socket metadata")?;
            let result: Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
            Ok(Some(json!({
                "allow": false,
                "reason": format!("withheld {key} {}", result[key]),
            })))
        }))
        .build()
        .unwrap();
        Some(Arc::new(hooks))
    };
    let mut hooks = approval::network();
    hooks.tcp = chain("tcp");
    hooks.udp = chain("udp");
    INIT.call_once(initialize_v8);
    let (result, _) = execute_stateless(
        code,
        ExecutionConfig::new(64 * 1024 * 1024)
            .io_hooks(hooks)
            .maybe_net_tcp_config(Some(NetTcpConfig::default())),
    );
    result
}

#[test]
fn rejected_listener_and_datagram_socket_release_their_ports() {
    let result = run_with_denied_handles(
        r#"
        const ops = globalThis.__mcpV8NetOps;
        for (const [bind, close] of [[ops.listen, ops.closeListener], [ops.udpBind, ops.udpClose]]) {
            let port;
            try { bind('127.0.0.1', 0); } catch (e) {
                const match = /withheld port (\d+)/.exec(e.message);
                if (!match) throw e;
                port = Number(match[1]);
            }
            if (!port) throw new Error('missing post denial');
            const rebound = JSON.parse(bind('127.0.0.1', port));
            close(rebound.rid);

            try { bind('localhost', 0); } catch (e) {
                if (!/cannot replace a live handle/.test(e.message)) throw e;
                continue;
            }
            throw new Error('allowed a replacement handle');
        }
        "#,
    );
    assert!(result.is_ok(), "bind post gate failed: {result:?}");
}

#[test]
fn rejected_tcp_connect_and_accept_never_publish_streams() {
    let result = run_with_denied_handles(
        r#"
        const ops = globalThis.__mcpV8NetOps;
        const listener = JSON.parse(ops.listen('0.0.0.0', 0));
        async function withheld(promise) {
            try { await promise; } catch (e) {
                const match = /withheld rid (\d+)/.exec(e.message);
                if (!match) throw e;
                return Number(match[1]);
            }
            throw new Error('missing stream post denial');
        }
        const ids = await Promise.all([
            withheld(ops.accept(listener.rid)),
            withheld(ops.connect('127.0.0.1', listener.port, '', 0)),
        ]);
        ops.closeListener(listener.rid);
        if (ids[0] === ids[1]) throw new Error('reservation collision');
        for (const id of ids) {
            try { await ops.shutdown(id); } catch (e) {
                if (!/unknown socket id/.test(e.message)) throw e;
                continue;
            }
            throw new Error('denied stream remained registered');
        }
        "#,
    );
    assert!(result.is_ok(), "stream post gate failed: {result:?}");
}
