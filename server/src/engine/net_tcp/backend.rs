//! Own the socket registry and never expose a raw handle to the op adapters.
//! Addresses and resource IDs come from the approved input. Payload bytes
//! stay out of policy documents, so verify the recorded length before use.
use super::NetTcpConfig;
use crate::engine::{
    fetch::{b64_decode, b64_encode},
    hooks::{
        inventory as ops,
        io::{Attempt, Authorized, Request},
    },
};
use deno_core::OpState;
use deno_error::JsErrorBox;
use serde::Deserialize;
use std::{cell::RefCell, collections::HashMap, net::SocketAddr, rc::Rc, sync::Arc};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

#[derive(Deserialize)]
struct Endpoint {
    host: String,
    port: u16,
}

#[derive(Deserialize)]
struct Connect {
    host: String,
    port: u16,
    local_host: String,
    local_port: u16,
}

#[derive(Deserialize)]
struct Handle {
    rid: u32,
}

#[derive(Deserialize)]
struct Write {
    rid: u32,
    data_length: usize,
}

#[derive(Deserialize)]
struct SendTo {
    rid: u32,
    host: String,
    port: u16,
    data_length: usize,
}

fn payload(data: &str, data_length: usize) -> Result<Vec<u8>, JsErrorBox> {
    if data.len() != data_length {
        return Err(JsErrorBox::generic(
            "net: payload length differs from approved length",
        ));
    }
    b64_decode(data).map_err(JsErrorBox::generic)
}

// ── Connection registry ──────────────────────────────────────────────────

#[derive(Clone)]
struct ListenerHandle {
    listener: Arc<TcpListener>,
    cancel: CancellationToken,
}

#[derive(Clone)]
struct StreamHandle {
    read: Arc<tokio::sync::Mutex<OwnedReadHalf>>,
    write: Arc<tokio::sync::Mutex<OwnedWriteHalf>>,
    cancel: CancellationToken,
}

#[derive(Clone)]
struct UdpHandle {
    socket: Arc<tokio::net::UdpSocket>,
    cancel: CancellationToken,
}

#[derive(Default)]
struct TcpRegistry {
    next_id: u32,
    listeners: HashMap<u32, ListenerHandle>,
    streams: HashMap<u32, StreamHandle>,
    udp: HashMap<u32, UdpHandle>,
}

impl TcpRegistry {
    // Reserve the identifier before the post hook, but keep the socket out of
    // the registry until approved. Concurrent operations cannot reuse the id.
    fn reserve_id(&mut self) -> Result<u32, JsErrorBox> {
        let rid = self.next_id;
        self.next_id = rid
            .checked_add(1)
            .ok_or_else(|| JsErrorBox::generic("net: socket id space exhausted"))?;
        Ok(rid)
    }
}

fn ensure_enabled(state: &mut OpState) -> Result<&mut TcpRegistry, JsErrorBox> {
    if state.try_borrow::<NetTcpConfig>().is_none() {
        return Err(JsErrorBox::generic(
            "net is not enabled in this runtime: loopback TCP requires the \
             Node-compatibility harness configuration",
        ));
    }
    if state.try_borrow::<TcpRegistry>().is_none() {
        state.put(TcpRegistry::default());
    }
    Ok(state.borrow_mut::<TcpRegistry>())
}

// The socket is owned by this stack frame during the post hook. A denial,
// error or attempted substitution drops it without ever exposing its id.
fn bind_socket<O: ops::IoOperation, S>(
    state: &mut OpState,
    request: Request<O>,
    bind: fn(Authorized<O>) -> Result<(S, SocketAddr), JsErrorBox>,
) -> Result<(u32, S, String), JsErrorBox> {
    let mut pending = None;
    let output = request.run_sync(|grant| {
        let registry = ensure_enabled(state)?;
        let (socket, local) = bind(grant)?;
        let rid = registry.reserve_id()?;
        let result = serde_json::json!({
            "rid": rid,
            "address": local.ip().to_string(),
            "port": local.port(),
            "family": if local.is_ipv6() { "IPv6" } else { "IPv4" },
        })
        .to_string();
        pending = Some((rid, socket, result.clone()));
        Ok(result)
    })?;
    let (rid, socket, expected) =
        pending.ok_or_else(|| JsErrorBox::generic("net: missing bound socket"))?;
    if output != expected {
        return Err(JsErrorBox::generic("net: cannot replace a live handle"));
    }
    Ok((rid, socket, output))
}

async fn register_stream(
    state: &Rc<RefCell<OpState>>,
    stream: TcpStream,
    attempt: Attempt,
) -> Result<String, JsErrorBox> {
    let local = stream
        .local_addr()
        .map_err(|e| JsErrorBox::generic(format!("net: local_addr failed: {e}")))?;
    let peer = stream
        .peer_addr()
        .map_err(|e| JsErrorBox::generic(format!("net: peer_addr failed: {e}")))?;
    let rid = ensure_enabled(&mut state.borrow_mut())?.reserve_id()?;
    let result = addr_json(rid, &local, &peer).to_string();
    if attempt.finish(result.clone()).await? != result {
        return Err(JsErrorBox::generic("tcp: cannot replace a live handle"));
    }
    let _ = stream.set_nodelay(true);
    let (read, write) = stream.into_split();
    ensure_enabled(&mut state.borrow_mut())?.streams.insert(
        rid,
        StreamHandle {
            read: Arc::new(tokio::sync::Mutex::new(read)),
            write: Arc::new(tokio::sync::Mutex::new(write)),
            cancel: CancellationToken::new(),
        },
    );
    Ok(result)
}

fn addr_json(rid: u32, local: &SocketAddr, peer: &SocketAddr) -> serde_json::Value {
    serde_json::json!({
        "rid": rid,
        "localAddress": local.ip().to_string(),
        "localPort": local.port(),
        "localFamily": if local.is_ipv6() { "IPv6" } else { "IPv4" },
        "remoteAddress": peer.ip().to_string(),
        "remotePort": peer.port(),
        "remoteFamily": if peer.is_ipv6() { "IPv6" } else { "IPv4" },
    })
}

fn get_listener(
    state: &Rc<RefCell<OpState>>,
    rid: u32,
) -> Result<(ListenerHandle, CancellationToken), JsErrorBox> {
    let state = state.borrow();
    let shutdown = shutdown_token(&state)?;
    state
        .try_borrow::<TcpRegistry>()
        .and_then(|r| r.listeners.get(&rid).cloned())
        .map(|handle| (handle, shutdown))
        .ok_or_else(|| JsErrorBox::generic(format!("net: unknown listener id {rid}")))
}

fn get_stream(
    state: &Rc<RefCell<OpState>>,
    rid: u32,
) -> Result<(StreamHandle, CancellationToken), JsErrorBox> {
    let state = state.borrow();
    let shutdown = shutdown_token(&state)?;
    state
        .try_borrow::<TcpRegistry>()
        .and_then(|r| r.streams.get(&rid).cloned())
        .map(|handle| (handle, shutdown))
        .ok_or_else(|| JsErrorBox::generic(format!("net: unknown socket id {rid}")))
}

fn shutdown_token(state: &OpState) -> Result<CancellationToken, JsErrorBox> {
    state
        .try_borrow::<NetTcpConfig>()
        .map(|config| config.shutdown.clone())
        .ok_or_else(|| JsErrorBox::generic("net is not enabled in this runtime"))
}

/// Every bind and connect lands on loopback no matter what was asked for:
/// hostnames and wildcard addresses are rewritten, anything that names a
/// non-loopback IP is refused.
fn loopback_host(requested: &str, want_v6: bool) -> Result<std::net::IpAddr, JsErrorBox> {
    use std::net::IpAddr;
    let host = requested.trim();
    if host.is_empty() || host == "localhost" || host == "0.0.0.0" || host == "*" {
        return Ok(if want_v6 {
            IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
        } else {
            IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
        });
    }
    if host == "::" || host == "::0" {
        return Ok(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST));
    }
    match host.parse::<IpAddr>() {
        Ok(ip) if ip.is_loopback() => Ok(ip),
        Ok(ip) => Err(JsErrorBox::generic(format!(
            "net: address {ip} is not allowed — only loopback TCP is available in this runtime"
        ))),
        Err(_) => Err(JsErrorBox::generic(format!(
            "net: hostname '{host}' is not allowed — only loopback TCP is available in this runtime"
        ))),
    }
}

fn get_udp(
    state: &Rc<RefCell<OpState>>,
    rid: u32,
) -> Result<(UdpHandle, CancellationToken), JsErrorBox> {
    let state = state.borrow();
    let shutdown = shutdown_token(&state)?;
    state
        .try_borrow::<TcpRegistry>()
        .and_then(|r| r.udp.get(&rid).cloned())
        .map(|handle| (handle, shutdown))
        .ok_or_else(|| JsErrorBox::generic(format!("dgram: unknown socket id {rid}")))
}

fn listen(grant: Authorized<ops::TcpListen>) -> Result<(TcpListener, SocketAddr), JsErrorBox> {
    let Endpoint { host, port } = grant.into_input()?;
    let ip = loopback_host(&host, host.contains(':'))?;
    let addr = SocketAddr::new(ip, port);
    let std_listener = std::net::TcpListener::bind(addr).map_err(|e| {
        JsErrorBox::generic(format!(
            "net: listen on {addr} failed: {e} ({})",
            match e.kind() {
                std::io::ErrorKind::AddrInUse => "EADDRINUSE",
                std::io::ErrorKind::PermissionDenied => "EACCES",
                _ => "EIO",
            }
        ))
    })?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| JsErrorBox::generic(format!("net: set_nonblocking failed: {e}")))?;
    let listener = TcpListener::from_std(std_listener)
        .map_err(|e| JsErrorBox::generic(format!("net: listener setup failed: {e}")))?;
    let local = listener
        .local_addr()
        .map_err(|e| JsErrorBox::generic(format!("net: local_addr failed: {e}")))?;
    Ok((listener, local))
}

pub(super) fn tcp_listen(
    state: &mut OpState,
    request: Request<ops::TcpListen>,
) -> Result<String, JsErrorBox> {
    let (rid, listener, output) = bind_socket(state, request, listen)?;
    ensure_enabled(state)?.listeners.insert(
        rid,
        ListenerHandle {
            listener: Arc::new(listener),
            cancel: CancellationToken::new(),
        },
    );
    Ok(output)
}

pub(super) async fn tcp_accept(
    state: Rc<RefCell<OpState>>,
    grant: Authorized<ops::TcpAccept>,
    attempt: Attempt,
) -> Result<String, JsErrorBox> {
    let Handle { rid } = grant.into_input()?;
    let (
        ListenerHandle {
            listener, cancel, ..
        },
        shutdown,
    ) = get_listener(&state, rid)?;
    let accepted = tokio::spawn(async move {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Ok(None),
            _ = shutdown.cancelled() => Ok(None),
            accepted = listener.accept() => accepted.map(|(s, _)| Some(s)),
        }
    })
    .await
    .map_err(|e| JsErrorBox::generic(format!("net task join error: {e}")))?
    .map_err(|e| JsErrorBox::generic(format!("net: accept failed: {e}")))?;

    match accepted {
        None => {
            attempt
                .finish(serde_json::json!({"closed": true}).to_string())
                .await
        }
        Some(stream) => register_stream(&state, stream, attempt).await,
    }
}

pub(super) async fn tcp_connect(
    state: Rc<RefCell<OpState>>,
    grant: Authorized<ops::TcpConnect>,
    attempt: Attempt,
) -> Result<String, JsErrorBox> {
    let Connect {
        host,
        port,
        local_host,
        local_port,
    } = grant.into_input()?;
    let shutdown = {
        let mut st = state.borrow_mut();
        ensure_enabled(&mut st)?;
        shutdown_token(&st)?
    };
    let ip = loopback_host(&host, host.contains(':'))?;
    let addr = SocketAddr::new(ip, port);
    // Optional local bind (Node's localAddress/localPort connect options);
    // pinned to loopback like every other bind in this module.
    let local = if local_host.is_empty() && local_port == 0 {
        None
    } else {
        let bind_host = if local_host.is_empty() {
            "127.0.0.1".to_string()
        } else {
            local_host
        };
        let local_ip = loopback_host(&bind_host, bind_host.contains(':'))?;
        Some(SocketAddr::new(local_ip, local_port))
    };
    let stream = tokio::spawn(async move {
        let connect = async move {
            match local {
                None => TcpStream::connect(addr).await,
                Some(local_addr) => {
                    let socket = if addr.is_ipv6() {
                        tokio::net::TcpSocket::new_v6()?
                    } else {
                        tokio::net::TcpSocket::new_v4()?
                    };
                    socket.bind(local_addr)?;
                    socket.connect(addr).await
                }
            }
        };
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => Ok(Err(std::io::Error::other("net: shutting down"))),
            connected = tokio::time::timeout(
                std::time::Duration::from_secs(30), connect) => connected,
        }
    })
    .await
    .map_err(|e| JsErrorBox::generic(format!("net task join error: {e}")))?
    .map_err(|_| JsErrorBox::generic(format!("net: connect to {addr} timed out")))?
    .map_err(|e| {
        let code = match e.kind() {
            std::io::ErrorKind::ConnectionRefused => "ECONNREFUSED",
            std::io::ErrorKind::AddrInUse => "EADDRINUSE",
            std::io::ErrorKind::AddrNotAvailable => "EADDRNOTAVAIL",
            std::io::ErrorKind::TimedOut => "ETIMEDOUT",
            _ => "EIO",
        };
        JsErrorBox::generic(format!("net: connect to {addr} failed: {e} ({code})"))
    })?;
    register_stream(&state, stream, attempt).await
}

pub(super) async fn tcp_read(
    state: Rc<RefCell<OpState>>,
    grant: Authorized<ops::TcpRead>,
) -> Result<String, JsErrorBox> {
    let Handle { rid } = grant.into_input()?;
    let (StreamHandle { read, cancel, .. }, shutdown) = get_stream(&state, rid)?;
    let result = tokio::spawn(async move {
        let mut guard = read.lock().await;
        let mut buf = vec![0u8; 64 * 1024];
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Ok(None),
            _ = shutdown.cancelled() => Ok(None),
            n = guard.read(&mut buf) => n.map(|n| { buf.truncate(n); Some(buf) }),
        }
    })
    .await
    .map_err(|e| JsErrorBox::generic(format!("net task join error: {e}")))?;

    match result {
        Ok(None) => Ok(serde_json::json!({"closed": true}).to_string()),
        Ok(Some(bytes)) if bytes.is_empty() => Ok(serde_json::json!({"eof": true}).to_string()),
        Ok(Some(bytes)) => Ok(serde_json::json!({"data": b64_encode(&bytes)}).to_string()),
        Err(e) => {
            let code = match e.kind() {
                std::io::ErrorKind::ConnectionReset => "ECONNRESET",
                _ => "EIO",
            };
            Ok(serde_json::json!({"error": e.to_string(), "code": code}).to_string())
        }
    }
}

pub(super) async fn tcp_write(
    state: Rc<RefCell<OpState>>,
    grant: Authorized<ops::TcpWrite>,
    data: String,
) -> Result<(), JsErrorBox> {
    let Write { rid, data_length } = grant.into_input()?;
    let (StreamHandle { write, .. }, shutdown) = get_stream(&state, rid)?;
    let bytes = payload(&data, data_length)?;
    tokio::spawn(async move {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => Ok(()),
            written = async { write.lock().await.write_all(&bytes).await } => written,
        }
    })
    .await
    .map_err(|e| JsErrorBox::generic(format!("net task join error: {e}")))?
    .map_err(|e| {
        let code = match e.kind() {
            std::io::ErrorKind::BrokenPipe => "EPIPE",
            std::io::ErrorKind::ConnectionReset => "ECONNRESET",
            _ => "EIO",
        };
        JsErrorBox::generic(format!("net: write failed: {e} ({code})"))
    })
}

pub(super) async fn tcp_shutdown(
    state: Rc<RefCell<OpState>>,
    grant: Authorized<ops::TcpShutdown>,
) -> Result<(), JsErrorBox> {
    let Handle { rid } = grant.into_input()?;
    let (StreamHandle { write, .. }, _) = get_stream(&state, rid)?;
    tokio::spawn(async move { write.lock().await.shutdown().await })
        .await
        .map_err(|e| JsErrorBox::generic(format!("net task join error: {e}")))?
        // Peer may already be gone; a failed FIN is not worth surfacing.
        .or(Ok(()))
}

pub(super) fn tcp_close_stream(
    state: &mut OpState,
    grant: Authorized<ops::TcpCloseStream>,
) -> Result<(), JsErrorBox> {
    let Handle { rid } = grant.into_input()?;
    if let Some(registry) = state.try_borrow_mut::<TcpRegistry>() {
        if let Some(handle) = registry.streams.remove(&rid) {
            handle.cancel.cancel();
        }
    }
    Ok(())
}

pub(super) fn tcp_close_listener(
    state: &mut OpState,
    grant: Authorized<ops::TcpCloseListener>,
) -> Result<(), JsErrorBox> {
    let Handle { rid } = grant.into_input()?;
    if let Some(registry) = state.try_borrow_mut::<TcpRegistry>() {
        if let Some(handle) = registry.listeners.remove(&rid) {
            handle.cancel.cancel();
        }
    }
    Ok(())
}

fn bind_udp(
    grant: Authorized<ops::UdpBind>,
) -> Result<(tokio::net::UdpSocket, SocketAddr), JsErrorBox> {
    let Endpoint { host, port } = grant.into_input()?;
    let ip = loopback_host(&host, host.contains(':'))?;
    let addr = SocketAddr::new(ip, port);
    let std_socket = std::net::UdpSocket::bind(addr).map_err(|e| {
        JsErrorBox::generic(format!(
            "dgram: bind on {addr} failed: {e} ({})",
            match e.kind() {
                std::io::ErrorKind::AddrInUse => "EADDRINUSE",
                std::io::ErrorKind::PermissionDenied => "EACCES",
                _ => "EIO",
            }
        ))
    })?;
    std_socket
        .set_nonblocking(true)
        .map_err(|e| JsErrorBox::generic(format!("dgram: set_nonblocking failed: {e}")))?;
    let socket = tokio::net::UdpSocket::from_std(std_socket)
        .map_err(|e| JsErrorBox::generic(format!("dgram: socket setup failed: {e}")))?;
    let local = socket
        .local_addr()
        .map_err(|e| JsErrorBox::generic(format!("dgram: local_addr failed: {e}")))?;
    Ok((socket, local))
}

pub(super) fn udp_bind(
    state: &mut OpState,
    request: Request<ops::UdpBind>,
) -> Result<String, JsErrorBox> {
    let (rid, socket, output) = bind_socket(state, request, bind_udp)?;
    ensure_enabled(state)?.udp.insert(
        rid,
        UdpHandle {
            socket: Arc::new(socket),
            cancel: CancellationToken::new(),
        },
    );
    Ok(output)
}

pub(super) async fn udp_send(
    state: Rc<RefCell<OpState>>,
    grant: Authorized<ops::UdpSend>,
    data: String,
) -> Result<(), JsErrorBox> {
    let SendTo {
        rid,
        host,
        port,
        data_length,
    } = grant.into_input()?;
    let (UdpHandle { socket, .. }, _) = get_udp(&state, rid)?;
    let ip = loopback_host(&host, host.contains(':'))?;
    let addr = SocketAddr::new(ip, port);
    let bytes = payload(&data, data_length)?;
    tokio::spawn(async move { socket.send_to(&bytes, addr).await })
        .await
        .map_err(|e| JsErrorBox::generic(format!("net task join error: {e}")))?
        .map_err(|e| {
            let code = match e.raw_os_error() {
                Some(90) => "EMSGSIZE",
                Some(13) => "EACCES",
                _ => match e.kind() {
                    std::io::ErrorKind::ConnectionRefused => "ECONNREFUSED",
                    _ => "EIO",
                },
            };
            JsErrorBox::generic(format!("dgram: send failed: {e} ({code})"))
        })?;
    Ok(())
}

pub(super) async fn udp_recv(
    state: Rc<RefCell<OpState>>,
    grant: Authorized<ops::UdpRecv>,
) -> Result<String, JsErrorBox> {
    let Handle { rid } = grant.into_input()?;
    let (UdpHandle { socket, cancel }, shutdown) = get_udp(&state, rid)?;
    let result = tokio::spawn(async move {
        let mut buf = vec![0u8; 64 * 1024];
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Ok(None),
            _ = shutdown.cancelled() => Ok(None),
            received = socket.recv_from(&mut buf) => {
                received.map(|(n, from)| { buf.truncate(n); Some((buf, from)) })
            }
        }
    })
    .await
    .map_err(|e| JsErrorBox::generic(format!("net task join error: {e}")))?;

    match result {
        Ok(None) => Ok(serde_json::json!({"closed": true}).to_string()),
        Ok(Some((bytes, from))) => Ok(serde_json::json!({
            "data": b64_encode(&bytes),
            "address": from.ip().to_string(),
            "port": from.port(),
            "family": if from.is_ipv6() { "IPv6" } else { "IPv4" },
        })
        .to_string()),
        Err(e) => Ok(serde_json::json!({"error": e.to_string()}).to_string()),
    }
}

pub(super) fn udp_close(
    state: &mut OpState,
    grant: Authorized<ops::UdpClose>,
) -> Result<(), JsErrorBox> {
    let Handle { rid } = grant.into_input()?;
    if let Some(registry) = state.try_borrow_mut::<TcpRegistry>() {
        if let Some(handle) = registry.udp.remove(&rid) {
            handle.cancel.cancel();
        }
    }
    Ok(())
}

pub(super) async fn tcp_reset(
    state: Rc<RefCell<OpState>>,
    grant: Authorized<ops::TcpReset>,
) -> Result<(), JsErrorBox> {
    let Handle { rid } = grant.into_input()?;
    let handle = {
        let mut st = state.borrow_mut();
        let registry = ensure_enabled(&mut st)?;
        registry.streams.remove(&rid)
    };
    let Some(handle) = handle else {
        return Ok(());
    };
    handle.cancel.cancel();
    let StreamHandle { read, write, .. } = handle;
    for _ in 0..100 {
        if Arc::strong_count(&read) == 1 && Arc::strong_count(&write) == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    if let (Ok(read_mutex), Ok(write_mutex)) = (Arc::try_unwrap(read), Arc::try_unwrap(write)) {
        let read_half = read_mutex.into_inner();
        let write_half = write_mutex.into_inner();
        if let Ok(stream) = read_half.reunite(write_half) {
            let _ = stream.set_linger(Some(std::time::Duration::from_secs(0)));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn approved_socket_ports_never_wrap() {
        let address = |port: u32| {
            json!({
                "host":"localhost", "port":port, "local_host":"", "local_port":0,
                "rid":1, "data_length":0
            })
        };
        assert!(serde_json::from_value::<Connect>(address(65535)).is_ok());
        assert!(serde_json::from_value::<Connect>(address(65536)).is_err());
        assert!(serde_json::from_value::<Endpoint>(address(65536)).is_err());
        assert!(serde_json::from_value::<SendTo>(address(65536)).is_err());
        let mut local = address(80);
        local["local_port"] = json!(65536);
        assert!(serde_json::from_value::<Connect>(local).is_err());
    }

    #[test]
    fn approved_payload_length_is_checked_before_decoding() {
        assert!(payload("YWJj", 3).is_err());
        assert_eq!(payload("YWJj", 4).unwrap(), b"abc");
    }
}
