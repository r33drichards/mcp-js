//! Optional service checks before reaching the OS, including operations initiated by the
//! HTTP codec itself (response streaming, keep-alives, graceful shutdown).
use super::ServiceIo;
use axum::{
    extract::{MatchedPath, Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde_json::json;
use std::{
    io,
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
};

pub struct Stream<T> {
    inner: T,
    service: ServiceIo,
    protocol: &'static str,
}

impl<T> Stream<T> {
    pub fn new(inner: T, service: &ServiceIo, protocol: &'static str) -> Self {
        Self {
            inner,
            service: service.clone(),
            protocol,
        }
    }
    fn check(&self, op: &'static str, bytes: usize) -> io::Result<()> {
        if self.service.is_trusted_server() {
            return Ok(());
        }
        self.service
            .check(op, json!({"protocol":self.protocol,"bytes":bytes}))
            .map_err(io::Error::other)
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for Stream<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.check("transport.read", buf.remaining())?;
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}
impl<T: AsyncWrite + Unpin> AsyncWrite for Stream<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.check("transport.write", data.len())?;
        Pin::new(&mut self.inner).poll_write(cx, data)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.check("transport.flush", 0)?;
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.check("transport.close", 0)?;
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

pub struct Listener {
    inner: TcpListener,
    service: ServiceIo,
    protocol: &'static str,
}
impl Listener {
    pub async fn bind(
        service: &ServiceIo,
        protocol: &'static str,
        addr: SocketAddr,
    ) -> io::Result<Self> {
        service
            .check(
                "transport.bind",
                json!({"protocol":protocol,"address":addr}),
            )
            .map_err(io::Error::other)?;
        Ok(Self {
            inner: TcpListener::bind(addr).await?,
            service: service.clone(),
            protocol,
        })
    }
}
impl axum::serve::Listener for Listener {
    type Io = Stream<TcpStream>;
    type Addr = SocketAddr;
    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            if self
                .service
                .check("transport.accept", json!({"protocol":self.protocol}))
                .is_ok()
            {
                if let Ok((stream, addr)) = self.inner.accept().await {
                    return (Stream::new(stream, &self.service, self.protocol), addr);
                }
            }
            // axum's Listener cannot return an error. Back off on either a
            // denial or a failed syscall, and evaluate every retry afresh.
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }
}

/// Only wrap the finished router when there is a service restriction.
/// Authentication and Host/Origin enforcement are installed independently.
pub fn with_service_policy(app: axum::Router, service: &ServiceIo) -> axum::Router {
    if service.is_trusted_server() {
        app
    } else {
        app.layer(axum::middleware::from_fn_with_state(
            service.clone(),
            authorize,
        ))
    }
}

/// Use the route template, never the bearer token, raw URI or body.
pub async fn authorize(State(service): State<ServiceIo>, request: Request, next: Next) -> Response {
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str())
        .unwrap_or("unmatched");
    let meta = json!({"method":request.method().as_str(),"route":route});
    let denied = axum::http::StatusCode::FORBIDDEN;
    if service.check("transport.request", meta.clone()).is_err()
        || (matches!(
            route,
            "/api/version" | "/api/capabilities" | "/metrics" | "/health"
        ) && service.check("diagnostics.status", meta.clone()).is_err())
    {
        return denied.into_response();
    }
    let response = next.run(request).await;
    if service.check("transport.respond", meta).is_err() {
        return denied.into_response();
    }
    response
}

/// The operator's terminal is a distinct sink from guest console capture.
/// A rejected record is discarded without emitting another diagnostic.
pub struct LogWriter(pub ServiceIo);
impl io::Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self
            .0
            .check("diagnostics.log", json!({"bytes":bytes.len()}))
            .is_ok()
        {
            io::Write::write_all(&mut io::stderr().lock(), bytes)?;
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    #[tokio::test]
    async fn denied_transport_never_touches_the_inner_stream() {
        let (inner, mut peer) = tokio::io::duplex(8);
        let mut stream = Stream::new(inner, &ServiceIo::default(), "stdio");
        peer.write_all(b"in").await.unwrap();
        assert!(stream.read_u8().await.is_err());
        assert!(stream.write_all(b"no").await.is_err());
        assert!(stream.flush().await.is_err());
        assert!(stream.shutdown().await.is_err());
        stream.service = ServiceIo::for_tests();
        assert_eq!(stream.read_u8().await.unwrap(), b'i');
        stream.write_all(b"ok").await.unwrap();
        assert_eq!(peer.read_u8().await.unwrap(), b'o');
    }
}
