//! Dual-family TCP connection racing. Address generation, attempts and
//! fallback timers all spend the same monotonic caller budget.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket as Attempt, Type};

use super::address::{Host, classify_host, split_endpoint};
use super::deadline::Deadline;
use super::resolver::{self, ResolveError};
use super::{IoError, Socket};
use crate::sched::poller_kqueue::PollDirection;

pub(crate) const DEFAULT_TIMEOUT_MS: i64 = 30_000;
const FALLBACK: Duration = Duration::from_millis(250);
const PARALLEL: usize = 2;

pub(crate) fn io_error(err: std::io::Error) -> IoError {
    IoError::from_errno(err.raw_os_error().unwrap_or(libc::EIO))
}

fn scope(zone: &str) -> Result<u32, IoError> {
    if let Ok(id) = zone.parse::<u32>() {
        return if id == 0 {
            Err(IoError::InvalidInput)
        } else {
            Ok(id)
        };
    }
    let name = std::ffi::CString::new(zone).map_err(|_| IoError::InvalidInput)?;
    // SAFETY: Owned NUL-terminated interface name lives through the call.
    // No returned pointer or borrowed buffer crosses the boundary.
    // KANI: proof_resolver_sockaddr
    let id = unsafe { libc::if_nametoindex(name.as_ptr()) };
    if id == 0 {
        Err(IoError::InvalidInput)
    } else {
        Ok(id)
    }
}

pub(crate) fn numeric(host: Host<'_>, port: u16) -> Result<SocketAddr, IoError> {
    let Host::Address(ip, zone) = host else {
        return Err(IoError::InvalidInput);
    };
    let mut address = SocketAddr::new(ip, port);
    if let Some(name) = zone {
        let SocketAddr::V6(v6) = &mut address else {
            return Err(IoError::InvalidInput);
        };
        v6.set_scope_id(scope(name)?);
    }
    Ok(address)
}

pub(crate) fn bind_target(input: &str) -> Result<SocketAddr, IoError> {
    let (host, port) = split_endpoint(input, true).ok_or(IoError::InvalidInput)?;
    match host {
        Host::Name("localhost") => Ok((Ipv4Addr::LOCALHOST, port).into()),
        _ => numeric(host, port),
    }
}

pub(crate) fn connect_text(input: &str) -> Result<Socket, IoError> {
    let (host, port) = split_endpoint(input, false).ok_or(IoError::InvalidInput)?;
    connect(host, port, Deadline::new(DEFAULT_TIMEOUT_MS)?)
}

pub(crate) fn connect_host(input: &str, port: i64, timeout: i64) -> Result<Socket, IoError> {
    let deadline = Deadline::new(timeout)?;
    let port = u16::try_from(port)
        .ok()
        .filter(|p| *p != 0)
        .ok_or(IoError::InvalidInput)?;
    if !input.is_ascii() {
        return Err(IoError::Lookup(ResolveError::InternationalName));
    }
    let host = classify_host(input).ok_or(IoError::InvalidInput)?;
    connect(host, port, deadline)
}

fn connect(host: Host<'_>, port: u16, deadline: Deadline) -> Result<Socket, IoError> {
    deadline.remaining()?;
    let mut targets = match host {
        Host::Name("localhost") => vec![
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port),
        ],
        Host::Name(name) => resolver::system(name, deadline).map_err(ResolveError::as_io_error)?,
        _ => vec![numeric(host, port)?],
    };
    for target in &mut targets {
        target.set_port(port);
    }
    tcp(&targets, deadline).map(Socket::from_stream)
}

fn interleave(addresses: &[SocketAddr]) -> Vec<SocketAddr> {
    let first_v6 = addresses.first().is_some_and(SocketAddr::is_ipv6);
    let mut first = addresses.iter().filter(|a| a.is_ipv6() == first_v6);
    let mut other = addresses.iter().filter(|a| a.is_ipv6() != first_v6);
    let mut ordered = Vec::with_capacity(addresses.len());
    while ordered.len() < addresses.len() {
        if let Some(a) = first.next() {
            ordered.push(*a);
        }
        if let Some(b) = other.next() {
            ordered.push(*b);
        }
    }
    ordered
}

fn start(target: SocketAddr) -> Result<Attempt, IoError> {
    if target.port() == 0 {
        return Err(IoError::InvalidInput);
    }
    let sock = Attempt::new(
        Domain::for_address(target),
        Type::STREAM,
        Some(Protocol::TCP),
    )
    .map_err(io_error)?;
    super::socket::native::usual_options(&sock);
    sock.set_nonblocking(true).map_err(io_error)?;
    match sock.connect(&target.into()) {
        Ok(()) => Ok(sock),
        Err(err)
            if matches!(
                err.raw_os_error(),
                Some(libc::EINPROGRESS | libc::EALREADY | libc::EINTR | libc::EWOULDBLOCK)
            ) =>
        {
            Ok(sock)
        }
        Err(err) => Err(io_error(err)),
    }
}

pub(super) fn connected(socket: &Attempt) -> Result<bool, IoError> {
    if let Some(error) = socket.take_error().map_err(io_error)? {
        if error.raw_os_error() == Some(libc::EINPROGRESS) {
            return Ok(false);
        }
        return Err(io_error(error));
    }
    match socket.peer_addr() {
        Ok(_) => Ok(true),
        Err(err) if matches!(err.raw_os_error(), Some(libc::ENOTCONN | libc::EINVAL)) => Ok(false),
        Err(err) => Err(io_error(err)),
    }
}

/// The first successful attempt leaves by value. The other owned sockets
/// close automatically on every success, timeout, failure and cancellation.
pub(crate) fn tcp(addresses: &[SocketAddr], deadline: Deadline) -> Result<TcpStream, IoError> {
    let mut next = interleave(addresses).into_iter().peekable();
    let mut pending = Vec::with_capacity(PARALLEL);
    let mut retry_at = Instant::now();
    let mut error = IoError::InvalidInput;
    loop {
        deadline.remaining()?;
        let mut i = 0;
        while i < pending.len() {
            match connected(&pending[i]) {
                Ok(true) => return Ok(pending.remove(i).into()),
                Ok(false) => i += 1,
                Err(e) => {
                    error = e;
                    pending.remove(i);
                    retry_at = Instant::now();
                }
            }
        }
        let now = Instant::now();
        if ready_for_attempt(now, retry_at, pending.len())
            && let Some(address) = next.next()
        {
            // Rotate the oldest stalled candidate instead of allowing a
            // pair of black holes to consume the rest of the deadline.
            if pending.len() == PARALLEL {
                pending.remove(0);
            }
            match start(address) {
                Ok(sock) => {
                    pending.push(sock);
                    retry_at = now + FALLBACK;
                }
                Err(e) => {
                    error = e;
                    retry_at = now;
                }
            }
            continue;
        }
        if pending.is_empty() {
            return Err(error);
        }
        let wake = if next.peek().is_some() {
            deadline.until(retry_at)
        } else {
            deadline
        };
        let fds: Vec<_> = pending
            .iter()
            .map(|s| (s.as_raw_fd(), PollDirection::Write))
            .collect();
        wake.wait(&fds)?;
    }
}

fn ready_for_attempt(now: Instant, retry_at: Instant, pending: usize) -> bool {
    pending == 0 || now >= retry_at
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_and_fallback_timer() {
        let a = SocketAddr::from((Ipv6Addr::LOCALHOST, 1));
        let b = SocketAddr::from((Ipv6Addr::LOCALHOST, 2));
        let c = SocketAddr::from((Ipv4Addr::LOCALHOST, 3));
        let d = SocketAddr::from((Ipv4Addr::LOCALHOST, 4));
        assert_eq!(interleave(&[a, b, c, d]), [a, c, b, d]);
        assert_eq!(interleave(&[c, d, a, b]), [c, a, d, b]);
        let now = Instant::now();
        let due = now + FALLBACK;
        assert!(ready_for_attempt(now, due, 0));
        assert!(!ready_for_attempt(now + Duration::from_millis(249), due, 1));
        assert!(ready_for_attempt(due, due, 1));
        assert!(ready_for_attempt(due, due, PARALLEL));
    }
}
