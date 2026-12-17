//! Native transport for embedded QuickJS. HTTP, TLS, authorization and the
//! exchange budget are shared with the WASIX transport.
use std::io::{self, Error, ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

struct Socket {
    stream: TcpStream,
    deadline: Instant,
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|time| !time.is_zero())
        .ok_or(ErrorKind::TimedOut.into())
}

// Unix reports a timeout on a blocking socket as EAGAIN.
fn io_error(error: Error) -> Error {
    match error.kind() {
        ErrorKind::WouldBlock => ErrorKind::TimedOut.into(),
        _ => error,
    }
}

impl Read for Socket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream
            .set_read_timeout(Some(remaining(self.deadline)?))?;
        self.stream.read(buf).map_err(io_error)
    }
}

impl Write for Socket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream
            .set_write_timeout(Some(remaining(self.deadline)?))?;
        self.stream.write(buf).map_err(io_error)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

pub fn connect(host: &str, port: u16, deadline: Instant) -> io::Result<impl Read + Write> {
    remaining(deadline)?;
    // Like WASIX resolve, the OS resolver has no deadline parameter. Recheck
    // the budget after lookup and before every connection attempt.
    let mut error = Error::from(ErrorKind::AddrNotAvailable);
    for address in (host, port).to_socket_addrs()?.take(8) {
        match TcpStream::connect_timeout(&address, remaining(deadline)?) {
            Ok(stream) => return Ok(Socket { stream, deadline }),
            Err(err) => error = err,
        }
    }
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn expired_budget_prevents_connection() {
        let result = connect("127.0.0.1", 1, Instant::now());
        assert_eq!(result.err().unwrap().kind(), ErrorKind::TimedOut);
    }

    #[test]
    fn a_silent_peer_cannot_renew_the_deadline() -> io::Result<()> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let deadline = Instant::now() + Duration::from_millis(250);
        let mut client = connect("127.0.0.1", listener.local_addr()?.port(), deadline)?;
        let (_peer, _) = listener.accept()?;
        let error = client.read(&mut [0]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert_eq!(client.write(b"x").unwrap_err().kind(), ErrorKind::TimedOut);
        Ok(())
    }
}
