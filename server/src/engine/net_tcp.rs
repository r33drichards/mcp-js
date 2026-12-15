//! Loopback-only TCP ops backing `node:net` servers and client sockets.
//!
//! Raw TCP is deliberately absent from the default sandbox: outbound
//! networking goes through the policy-gated fetch / WebSocket / node:http2
//! capabilities (see the header of `node_compat/net.js`). These ops exist
//! for Node-compatibility harnesses whose tests talk to themselves over
//! 127.0.0.1 — the capability is off unless a `NetTcpConfig` is placed in
//! OpState, and every bind and connect is pinned to the loopback interface
//! regardless of the address JS asks for, so an enabled isolate still
//! cannot reach the network or accept remote connections.

use std::cell::RefCell;
use std::rc::Rc;

use super::hooks::{inventory as ops, io::Request};
use deno_core::{OpState, op2};
use deno_error::JsErrorBox;
use tokio_util::sync::CancellationToken;

mod backend;

// ── Configuration ────────────────────────────────────────────────────────

/// Presence of this config in OpState is what turns the TCP ops on.
/// All traffic is loopback-pinned; there is no wider mode.
///
/// `shutdown` matters for harnesses with a watchdog: a pending accept or
/// read op keeps the deno_core event loop alive, and
/// `terminate_execution` cannot wake it — cancelling this token resolves
/// every pending TCP op so the event loop can drain.
#[derive(Clone, Debug, Default)]
pub struct NetTcpConfig {
    pub shutdown: CancellationToken,
}

// ── Ops ──────────────────────────────────────────────────────────────────

/// Sync op: bind a loopback listener. Returns `{rid, address, port, family}`.
#[op2]
#[string]
fn op_tcp_listen(
    state: &mut OpState,
    #[string] host: String,
    #[smi] port: u32,
) -> Result<String, JsErrorBox> {
    let input = serde_json::json!({"host": host, "port": port});
    let request = Request::new(state, ops::TcpListen, input);
    backend::tcp_listen(state, request)
}

/// Async op: accept one connection. Returns the stream's address JSON, or
/// `{"closed": true}` once the listener is closed.
#[op2]
#[string]
async fn op_tcp_accept(state: Rc<RefCell<OpState>>, #[smi] rid: u32) -> Result<String, JsErrorBox> {
    let input = serde_json::json!({"rid": rid});
    let request = Request::new(&state.borrow(), ops::TcpAccept, input);
    let (grant, attempt) = request.begin().await?;
    backend::tcp_accept(state, grant, attempt).await
}

/// Async op: connect to a loopback address. Returns the stream's address JSON.
#[op2]
#[string]
async fn op_tcp_connect(
    state: Rc<RefCell<OpState>>,
    #[string] host: String,
    #[smi] port: u32,
    #[string] local_host: String,
    #[smi] local_port: u32,
) -> Result<String, JsErrorBox> {
    let input = serde_json::json!({"host": host, "port": port, "local_host": local_host, "local_port": local_port});
    let request = Request::new(&state.borrow(), ops::TcpConnect, input);
    let (grant, attempt) = request.begin().await?;
    backend::tcp_connect(state, grant, attempt).await
}

/// Async op: read up to 64KB. Returns `{"data": <b64>}`, `{"eof": true}`
/// at end of stream, or `{"closed": true}` if the socket was dropped
/// mid-read.
#[op2]
#[string]
async fn op_tcp_read(state: Rc<RefCell<OpState>>, #[smi] rid: u32) -> Result<String, JsErrorBox> {
    let input = serde_json::json!({"rid": rid});
    let request = Request::new(&state.borrow(), ops::TcpRead, input);
    request
        .run(async move |grant| backend::tcp_read(state, grant).await)
        .await
}

/// Async op: write all bytes (base64 payload).
#[op2]
async fn op_tcp_write(
    state: Rc<RefCell<OpState>>,
    #[smi] rid: u32,
    #[string] data: String,
) -> Result<(), JsErrorBox> {
    let input = serde_json::json!({"rid": rid, "data_length": data.len()});
    let request = Request::new(&state.borrow(), ops::TcpWrite, input);
    request
        .run(async move |grant| backend::tcp_write(state, grant, data).await)
        .await
}

/// Async op: half-close the write side (FIN), as `socket.end()` does.
#[op2]
async fn op_tcp_shutdown(state: Rc<RefCell<OpState>>, #[smi] rid: u32) -> Result<(), JsErrorBox> {
    let input = serde_json::json!({"rid": rid});
    let request = Request::new(&state.borrow(), ops::TcpShutdown, input);
    request
        .run(async move |grant| backend::tcp_shutdown(state, grant).await)
        .await
}

/// Fast op: drop a stream, waking any pending read.
#[op2(fast)]
fn op_tcp_close_stream(state: &mut OpState, #[smi] rid: u32) -> Result<(), JsErrorBox> {
    let input = serde_json::json!({"rid": rid});
    let request = Request::new(state, ops::TcpCloseStream, input);
    request.run_sync(|grant| backend::tcp_close_stream(state, grant))
}

/// Fast op: drop a listener, waking any pending accept.
#[op2(fast)]
fn op_tcp_close_listener(state: &mut OpState, #[smi] rid: u32) -> Result<(), JsErrorBox> {
    let input = serde_json::json!({"rid": rid});
    let request = Request::new(state, ops::TcpCloseListener, input);
    request.run_sync(|grant| backend::tcp_close_listener(state, grant))
}

/// Sync op: bind a loopback UDP socket. Returns `{rid, address, port, family}`.
#[op2]
#[string]
fn op_udp_bind(
    state: &mut OpState,
    #[string] host: String,
    #[smi] port: u32,
) -> Result<String, JsErrorBox> {
    let input = serde_json::json!({"host": host, "port": port});
    let request = Request::new(state, ops::UdpBind, input);
    backend::udp_bind(state, request)
}

/// Async op: send one datagram to a loopback target (base64 payload).
#[op2]
async fn op_udp_send(
    state: Rc<RefCell<OpState>>,
    #[smi] rid: u32,
    #[string] host: String,
    #[smi] port: u32,
    #[string] data: String,
) -> Result<(), JsErrorBox> {
    let input =
        serde_json::json!({"rid": rid, "host": host, "port": port, "data_length": data.len()});
    let request = Request::new(&state.borrow(), ops::UdpSend, input);
    request
        .run(async move |grant| backend::udp_send(state, grant, data).await)
        .await
}

/// Async op: receive one datagram. Returns
/// `{"data": <b64>, "address": ..., "port": ..., "family": ...}` or
/// `{"closed": true}` once the socket is dropped.
#[op2]
#[string]
async fn op_udp_recv(state: Rc<RefCell<OpState>>, #[smi] rid: u32) -> Result<String, JsErrorBox> {
    let input = serde_json::json!({"rid": rid});
    let request = Request::new(&state.borrow(), ops::UdpRecv, input);
    request
        .run(async move |grant| backend::udp_recv(state, grant).await)
        .await
}

/// Fast op: drop a UDP socket, waking any pending recv.
#[op2(fast)]
fn op_udp_close(state: &mut OpState, #[smi] rid: u32) -> Result<(), JsErrorBox> {
    let input = serde_json::json!({"rid": rid});
    let request = Request::new(state, ops::UdpClose, input);
    request.run_sync(|grant| backend::udp_close(state, grant))
}

/// Async op: hard-reset a stream. Cancels in-flight I/O, then reunites the
/// halves and closes with SO_LINGER=0 so the peer sees a real RST
/// (ECONNRESET) rather than a graceful FIN. Best effort: if a half is still
/// held by an unfinished task after a short grace period, the stream is
/// simply dropped (plain close).
#[op2]
async fn op_tcp_reset(state: Rc<RefCell<OpState>>, #[smi] rid: u32) -> Result<(), JsErrorBox> {
    let input = serde_json::json!({"rid": rid});
    let request = Request::new(&state.borrow(), ops::TcpReset, input);
    request
        .run(async move |grant| backend::tcp_reset(state, grant).await)
        .await
}

// ── Extension registration ──────────────────────────────────────────────

crate::engine::hooks::inventory::registered_extension!(
    net_tcp_ext,
    ops = [
        op_tcp_listen,
        op_tcp_accept,
        op_tcp_connect,
        op_tcp_read,
        op_tcp_write,
        op_tcp_shutdown,
        op_tcp_reset,
        op_tcp_close_stream,
        op_tcp_close_listener,
        op_udp_bind,
        op_udp_send,
        op_udp_recv,
        op_udp_close,
    ],
);

pub fn create_extension() -> deno_core::Extension {
    net_tcp_ext::init()
}

/// Expose the op table to the `node:net` shim. The shim is an ES module
/// served by the module loader, which cannot reach `Deno.core` after
/// hardening freezes it — so the ops are captured onto a hidden global,
/// mirroring the http2 binding.
const NET_BINDING_JS: &str = r#"
(function () {
    var ops = Deno.core.ops;
    Object.defineProperty(globalThis, '__mcpV8NetOps', {
        value: Object.freeze({
            listen: ops.op_tcp_listen,
            accept: ops.op_tcp_accept,
            connect: ops.op_tcp_connect,
            read: ops.op_tcp_read,
            write: ops.op_tcp_write,
            shutdown: ops.op_tcp_shutdown,
            reset: ops.op_tcp_reset,
            closeStream: ops.op_tcp_close_stream,
            closeListener: ops.op_tcp_close_listener,
            udpBind: ops.op_udp_bind,
            udpSend: ops.op_udp_send,
            udpRecv: ops.op_udp_recv,
            udpClose: ops.op_udp_close,
            unrefOpPromise: Deno.core.unrefOpPromise,
            refOpPromise: Deno.core.refOpPromise,
        }),
        writable: false, enumerable: false, configurable: false,
    });
})();
"#;

pub fn inject_net_tcp(runtime: &mut deno_core::JsRuntime) -> Result<(), String> {
    runtime
        .execute_script("<net-tcp-setup>", NET_BINDING_JS.to_string())
        .map_err(|e| format!("Failed to install net binding: {e}"))?;
    Ok(())
}
