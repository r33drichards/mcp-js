//! WASIX adds socket creation, DNS, and timeouts to WASI Preview 1. Once
//! connected, ordinary WASI descriptor operations handle I/O and closing.
use std::fs::File;
use std::io::{self, Error, ErrorKind, Read, Write};
use std::net::IpAddr;
use std::os::fd::{AsRawFd, FromRawFd};
use std::time::Instant;

use wasix::{ADDRESS_FAMILY_INET4 as V4, ADDRESS_FAMILY_INET6 as V6};

fn os_error(errno: wasix::Errno) -> Error {
    Error::from_raw_os_error(i32::from(errno.raw()))
}

fn remaining(deadline: Instant) -> io::Result<u64> {
    let nanos = deadline
        .saturating_duration_since(Instant::now())
        .as_nanos();
    if nanos == 0 {
        return Err(ErrorKind::TimedOut.into());
    }
    Ok(u64::try_from(nanos).unwrap_or(u64::MAX))
}

struct Socket {
    file: File,
    deadline: Instant,
}

impl Socket {
    fn timeout(&self, option: wasix::SockOption) -> io::Result<()> {
        let time = wasix::OptionTimestamp {
            tag: wasix::OPTION_SOME.raw(),
            u: wasix::OptionTimestampU {
                some: remaining(self.deadline)?,
            },
        };
        // SAFETY: The initialized timestamp and owned fd are live for the call.
        unsafe { wasix::sock_set_opt_time(self.file.as_raw_fd() as _, option, &time) }
            .map_err(os_error)
    }

    // Wasmer converts expired blocking operations into EAGAIN.
    fn io_error(&self, error: Error) -> Error {
        if error.kind() == ErrorKind::WouldBlock && Instant::now() >= self.deadline {
            ErrorKind::TimedOut.into()
        } else {
            error
        }
    }
}

impl Read for Socket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.timeout(wasix::SOCK_OPTION_RECV_TIMEOUT)?;
        self.file.read(buf).map_err(|err| self.io_error(err))
    }
}

impl Write for Socket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.timeout(wasix::SOCK_OPTION_SEND_TIMEOUT)?;
        self.file.write(buf).map_err(|err| self.io_error(err))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn literal(ip: IpAddr) -> wasix::AddrIp {
    match ip {
        IpAddr::V4(ip) => {
            let [n0, n1, h0, h1] = ip.octets();
            wasix::AddrIp {
                tag: V4.raw(),
                u: wasix::AddrIpU {
                    inet4: wasix::AddrIp4 { n0, n1, h0, h1 },
                },
            }
        }
        IpAddr::V6(ip) => {
            // Address bytes are in network order, unlike the native-endian port.
            let [n0, n1, n2, n3, h0, h1, h2, h3] = ip.segments().map(u16::to_be);
            wasix::AddrIp {
                tag: V6.raw(),
                u: wasix::AddrIpU {
                    inet6: wasix::AddrIp6Bare {
                        n0,
                        n1,
                        n2,
                        n3,
                        h0,
                        h1,
                        h2,
                        h3,
                    },
                },
            }
        }
    }
}

fn open(ip: wasix::AddrIp, port: u16, deadline: Instant) -> io::Result<Socket> {
    // SAFETY: Both local literals and WASIX resolve use the family tag to
    // identify the initialized member. Only read the matching union field.
    let (family, u) = if ip.tag == V4.raw() {
        let addr = unsafe { ip.u.inet4 };
        (
            V4,
            wasix::AddrPortU {
                inet4: wasix::AddrIp4Port { port, addr },
            },
        )
    } else if ip.tag == V6.raw() {
        let wasix::AddrIp6Bare {
            n0,
            n1,
            n2,
            n3,
            h0,
            h1,
            h2,
            h3,
        } = unsafe { ip.u.inet6 };
        let addr = wasix::AddrIp6 {
            n0,
            n1,
            n2,
            n3,
            h0,
            h1,
            h2,
            h3,
            flow_info1: 0,
            flow_info0: 0,
            scope_id1: 0,
            scope_id0: 0,
        };
        (
            V6,
            wasix::AddrPortU {
                inet6: wasix::AddrIp6Port { port, addr },
            },
        )
    } else {
        return Err(ErrorKind::AddrNotAvailable.into());
    };
    let address = wasix::AddrPort { tag: ip.tag, u };
    // SAFETY: sock_open returns a new descriptor. File takes ownership exactly
    // once so that connection errors also close the descriptor.
    let fd = unsafe {
        wasix::sock_open(
            family,
            wasix::SOCK_TYPE_SOCKET_STREAM,
            wasix::SOCK_PROTO_TCP,
        )
    }
    .map_err(os_error)?;
    let file = unsafe { File::from_raw_fd(fd as _) };
    let socket = Socket { file, deadline };
    socket.timeout(wasix::SOCK_OPTION_CONNECT_TIMEOUT)?;
    // SAFETY: The address and socket are live for this blocking call.
    unsafe { wasix::sock_connect(fd, &address) }.map_err(os_error)?;
    Ok(socket)
}

pub fn connect(host: &str, port: u16, deadline: Instant) -> io::Result<impl Read + Write> {
    remaining(deadline)?;
    let host = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = host.parse() {
        return open(literal(ip), port, deadline);
    }
    // The WASIX resolver has no timeout argument. Check the deadline again
    // before starting a connection and never retry after it has elapsed.
    let mut addresses = [literal(IpAddr::from([0; 4])); 8];
    // SAFETY: The result slice is writable for the exact count supplied.
    let count = unsafe { wasix::resolve(host, port, addresses.as_mut_ptr(), addresses.len()) }
        .map_err(os_error)?;
    let mut error = Error::from(ErrorKind::AddrNotAvailable);
    // Prefer IPv4 on hosts with both families, including local test servers.
    let list = &mut addresses[..count.min(8)];
    list.sort_by_key(|addr| addr.tag != V4.raw());
    for &ip in list.iter() {
        remaining(deadline)?;
        match open(ip, port, deadline) {
            Ok(socket) => return Ok(socket),
            Err(err) => error = err,
        }
    }
    Err(error)
}
