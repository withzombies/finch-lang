//! Keep the typed descriptor through setup and every nonblocking attempt.
//! Returning an error drops the owner, including a partially configured
//! pair or an accepted socket that could not be put in nonblocking mode.

use super::{Domain, IoError, Native, Protocol, Type, io_error};
use socket2::TcpKeepalive;
use std::time::Duration;

fn stream() -> Type {
    #[cfg(target_os = "linux")]
    return Type::STREAM.nonblocking();
    #[cfg(not(target_os = "linux"))]
    Type::STREAM
}

fn configured(socket: Native) -> Result<Native, IoError> {
    // socket2 installs close-on-exec and SO_NOSIGPIPE on Apple systems.
    // Linux creates the descriptor with CLOEXEC and NONBLOCK atomically.
    #[cfg(not(target_os = "linux"))]
    socket.set_nonblocking(true).map_err(io_error)?;
    Ok(socket)
}

/// How long a connection can be silent before the system asks the peer for a
/// sign of life, and how long it waits before it asks again.
const SILENCE: Duration = Duration::from_secs(15);
/// This many questions without an answer end the connection.
const UNANSWERED: u32 = 9;

/// The options of every TCP connection, opened or accepted.
///
/// Send each write at once. Otherwise a small write after another one that
/// needs no answer waits for the peer's delayed acknowledgment, about 40 ms.
/// A peer that is already gone can make this fail, and the next read or write
/// reports that better.
///
/// Without keepalive a reader waits forever for a machine that lost its power
/// or its network, because TCP itself sends nothing on a silent connection.
pub(crate) fn usual_options(socket: &Native) {
    let _ = socket.set_tcp_nodelay(true);
    let keepalive = TcpKeepalive::new()
        .with_time(SILENCE)
        .with_interval(SILENCE)
        .with_retries(UNANSWERED);
    let _ = socket.set_tcp_keepalive(&keepalive);
}

pub(super) fn open() -> Result<Native, IoError> {
    let socket = Native::new(Domain::IPV4, stream(), Some(Protocol::TCP)).map_err(io_error)?;
    usual_options(&socket);
    configured(socket)
}

pub(super) fn pair() -> Result<(Native, Native), IoError> {
    let (a, b) = Native::pair(Domain::UNIX, stream(), None).map_err(io_error)?;
    Ok((configured(a)?, configured(b)?))
}

/// An attempt to accept that failed without saying anything about the listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Missed {
    /// One client went away. The next one may be waiting already.
    Client,
    /// Something ran out, such as descriptors or memory. Clients stay in the
    /// backlog of the system, so a later attempt can still get them.
    Resources,
}

/// The one rule for everything that accepts clients. An outer error means
/// that nobody waits, or that no later attempt can succeed either.
fn missed(error: std::io::Error) -> Result<Missed, IoError> {
    match error.raw_os_error() {
        Some(libc::EAGAIN | libc::EBADF | libc::EINVAL | libc::ENOTSOCK | libc::EFAULT) => {
            Err(io_error(error))
        }
        Some(libc::ECONNABORTED | libc::ECONNRESET | libc::EPROTO) => Ok(Missed::Client),
        // Linux also reports other network errors of one client here. The
        // pause keeps an error that we do not know from spinning.
        _ => Ok(Missed::Resources),
    }
}

pub(super) fn accept(listener: &Native) -> Result<Result<Native, Missed>, IoError> {
    // Without a free descriptor, accept on macOS takes the next client and
    // closes it. So find out first. Linux leaves the client in the backlog.
    #[cfg(target_vendor = "apple")]
    if let Err(e) = rustix::io::fcntl_dupfd_cloexec(listener, 0) {
        return missed(e.into()).map(Err);
    }
    let socket = loop {
        #[cfg(target_os = "linux")]
        let next = listener.accept4(libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC);
        #[cfg(not(target_os = "linux"))]
        let next = listener.accept_raw();
        match next {
            Ok((socket, _)) => break socket,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return missed(e).map(Err),
        }
    };
    // A client that is already gone can refuse these options. That says
    // nothing about the listener.
    #[cfg(not(target_os = "linux"))]
    let Ok(socket) = accepted(socket) else {
        return Ok(Err(Missed::Client));
    };
    usual_options(&socket);
    Ok(Ok(socket))
}

#[cfg(not(target_os = "linux"))]
fn accepted(socket: Native) -> std::io::Result<Native> {
    socket.set_cloexec(true)?;
    #[cfg(target_vendor = "apple")]
    socket.set_nosigpipe(true)?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

pub(super) fn receive(socket: &Native, buf: &mut [u8], peek: bool) -> Result<usize, IoError> {
    use rustix::net::{RecvFlags, recv};

    let flags = if peek {
        RecvFlags::PEEK
    } else {
        RecvFlags::empty()
    };
    retry(|| {
        recv(socket, &mut *buf, flags)
            .map(|(_, n)| n)
            .map_err(Into::into)
    })
}

pub(super) fn send(socket: &Native, buf: &[u8]) -> Result<usize, IoError> {
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_NOSIGNAL;
    #[cfg(not(target_os = "linux"))]
    let flags = 0;
    retry(|| socket.send_with_flags(buf, flags))
}

/// Tell the peer that nothing more follows. A connection that is already gone
/// has no direction left to end, which is a failed write and not a success.
pub(super) fn finish(socket: &Native) -> Result<(), IoError> {
    match socket.shutdown(std::net::Shutdown::Write) {
        Err(e) if e.raw_os_error() == Some(libc::ENOTCONN) => Err(IoError::BrokenPipe),
        done => done.map_err(io_error),
    }
}

/// Only EINTR restarts in place. WouldBlock returns to the readiness loop
/// so an idle connection cannot keep an OS worker spinning.
fn retry<T>(mut attempt: impl FnMut() -> std::io::Result<T>) -> Result<T, IoError> {
    loop {
        match attempt() {
            Ok(value) => return Ok(value),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(io_error(e)),
        }
    }
}

/// The ring retains a copy of the complete storage until the kernel
/// completes the request, but submits only the initialized IPv4 prefix.
#[cfg(any(
    all(target_os = "linux", not(miri)),
    kani,
    feature = "kani-check",
    test
))]
#[cfg_attr(kani, kani::ensures(|result| crate::kani_proofs::ffi_and_io::ipv4_prefix(addr, result)))]
pub(crate) fn connect_address(
    addr: std::net::SocketAddrV4,
) -> (libc::sockaddr_storage, libc::socklen_t) {
    use core::mem::{align_of, size_of};
    const LEN: usize = size_of::<libc::sockaddr_in>();
    const {
        assert!(LEN <= size_of::<libc::sockaddr_storage>());
        assert!(align_of::<libc::sockaddr_in>() <= align_of::<libc::sockaddr_storage>());
    }
    let ipv4 = super::build_sockaddr_in(addr);
    // SAFETY: All-zero storage is a valid POSIX address container. Its
    // size and alignment admit the complete initialized IPv4 prefix.
    // KANI: proof_socket_address_contract
    let storage = unsafe {
        let mut storage = core::mem::zeroed::<libc::sockaddr_storage>();
        (&raw mut storage).cast::<libc::sockaddr_in>().write(ipv4);
        storage
    };
    (storage, LEN as libc::socklen_t)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::socket::{Listener, Socket, SocketInner};
    use rustix::fs::{OFlags, fcntl_getfl};
    use rustix::io::{FdFlags, fcntl_getfd};
    use std::net::{Ipv4Addr, SocketAddrV4};

    fn assert_ready(inner: &SocketInner) {
        let guard = inner.fd.read().unwrap();
        let fd = guard.as_ref().unwrap();
        assert!(fcntl_getfl(fd).unwrap().contains(OFlags::NONBLOCK));
        assert!(fcntl_getfd(fd).unwrap().contains(FdFlags::CLOEXEC));
    }

    #[test]
    fn connect_prefix_and_network_port_survive_storage_copy() {
        let addr = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 9), 0x12fe);
        let (storage, len) = connect_address(addr);
        assert_eq!(len as usize, size_of::<libc::sockaddr_in>());
        // SAFETY: The first len bytes are a complete IPv4 address. Check
        // the wire bytes directly, independently of the Rust field names.
        let bytes =
            unsafe { core::slice::from_raw_parts((&raw const storage).cast::<u8>(), len as usize) };
        assert_eq!(&bytes[2..8], &[0x12, 0xfe, 192, 0, 2, 9]);
    }

    #[test]
    fn only_interrupted_attempts_retry_before_park() {
        let mut attempts = 0usize;
        let result = retry(|| {
            attempts += 1;
            let error = match attempts {
                1 => libc::EINTR,
                2 => libc::EAGAIN,
                _ => return Ok(()),
            };
            Err(std::io::Error::from_raw_os_error(error))
        });
        assert_eq!(result, Err(IoError::WouldBlock));
        assert_eq!(attempts, 2);
    }

    #[test]
    fn only_an_unusable_listener_ends_the_accepting() {
        let rule = |code| missed(std::io::Error::from_raw_os_error(code));
        for code in [
            libc::EMFILE,
            libc::ENFILE,
            libc::ENOBUFS,
            libc::ENOMEM,
            libc::EPERM,
        ] {
            assert_eq!(rule(code), Ok(Missed::Resources));
        }
        assert_eq!(rule(libc::ECONNABORTED), Ok(Missed::Client));
        assert_eq!(rule(libc::EAGAIN), Err(IoError::WouldBlock));
        assert_eq!(rule(libc::EBADF), Err(IoError::Closed));
        assert_eq!(rule(libc::EINVAL), Err(IoError::InvalidInput));
    }

    #[test]
    fn a_reset_is_an_error_for_the_peer_and_not_the_end() {
        let listener = Listener::bind_ipv4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, listener.local_port());
        for broken in [false, true] {
            let client = Socket::connect_ipv4(addr).unwrap();
            let server = listener.accept().unwrap();
            if broken {
                server.reset();
                server.reset();
            }
            server.close();
            assert_eq!(server.native_close_count(), 1);
            let end = client.read_byte();
            assert_eq!(end == Err(IoError::Closed), !broken, "{end:?}");
        }
    }

    #[test]
    fn finish_ends_one_direction_for_every_alias_and_leaves_the_other_open() {
        let listener = Listener::bind_ipv4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, listener.local_port());
        let tcp = Socket::connect_ipv4(addr).unwrap();
        for (client, server) in [(tcp, listener.accept().unwrap()), Socket::pair().unwrap()] {
            client.write_all(b"q").unwrap();
            let alias = client.clone();
            assert_eq!(client.finish(), Ok(()));
            assert_eq!(alias.finish(), Ok(()), "a second call is harmless");
            assert_eq!(alias.write_all(b"late"), Err(IoError::Closed));
            assert_eq!(server.read_byte(), Ok(b'q'));
            assert_eq!(server.read_byte(), Err(IoError::Closed), "the end");
            server.write_all(b"a").unwrap();
            assert_eq!(client.read_byte(), Ok(b'a'), "the answer still arrives");
            assert!(!client.is_closed() && client.native_close_count() == 0);
            client.close();
            assert_eq!(alias.finish(), Err(IoError::Closed));
        }
    }

    #[cfg(not(miri))]
    #[test]
    fn unconfirmed_bytes_fall_only_when_the_peer_takes_them() {
        let listener = Listener::bind_ipv4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, listener.local_port());
        let client = Socket::connect_ipv4(addr).unwrap();
        let server = listener.accept().unwrap();
        assert_eq!((client.unconfirmed(), server.unconfirmed()), (0, 0));
        // Fill both systems until nothing moves, without waiting for the peer.
        let piece = [7u8; 65536];
        let mut sent = 0;
        let mut stuck = 0;
        while stuck < 20 {
            let guard = server.inner.fd.read().unwrap();
            match send(guard.as_ref().unwrap(), &piece) {
                Ok(count) => (sent, stuck) = (sent + count, 0),
                Err(error) => {
                    assert_eq!(error, IoError::WouldBlock);
                    stuck += 1;
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        }
        // Nobody reads, so the count settles once the last confirmations are in.
        let mut waiting = server.unconfirmed();
        loop {
            std::thread::sleep(std::time::Duration::from_millis(100));
            let now = server.unconfirmed();
            if now == waiting {
                break;
            }
            waiting = now;
        }
        assert!(
            waiting > 0 && (waiting as usize) < sent,
            "{waiting} of {sent}"
        );
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            let guard = server.inner.fd.read().unwrap();
            let mut queued: libc::c_int = 0;
            // SAFETY: The descriptor is open and the call writes one integer.
            let status = unsafe {
                libc::ioctl(
                    guard.as_ref().unwrap().as_raw_fd(),
                    libc::TIOCOUTQ,
                    &raw mut queued,
                )
            };
            assert_eq!((status, queued.cast_unsigned()), (0, waiting));
        }
        let mut buf = vec![0; 65536];
        let mut left = sent;
        while left > 0 {
            left -= client.read(&mut buf).unwrap();
        }
        while server.unconfirmed() > 0 {
            std::thread::yield_now();
        }
        server.close();
        assert_eq!(server.unconfirmed(), 0);
    }

    #[test]
    fn listener_connect_accept_and_pair_keep_descriptor_flags_and_single_close() {
        let listener = Listener::bind_ipv4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        assert_ready(&listener.inner);
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, listener.local_port());
        let client = Socket::connect_ipv4(addr).unwrap();
        let accepted = listener.accept().unwrap();
        assert_ready(&client.inner);
        assert_ready(&accepted.inner);
        let dialed = Socket::connect(addr.into()).unwrap();
        for socket in [&client, &accepted, &dialed] {
            let guard = socket.inner.fd.read().unwrap();
            let socket = guard.as_ref().unwrap();
            assert!(socket.tcp_nodelay().unwrap());
            assert!(socket.keepalive().unwrap());
            assert_eq!(socket.tcp_keepalive_time().unwrap(), SILENCE);
            assert_eq!(socket.tcp_keepalive_interval().unwrap(), SILENCE);
            assert_eq!(socket.tcp_keepalive_retries().unwrap(), UNANSWERED);
        }
        assert_eq!(client.peer_addr().unwrap(), addr.into());
        let alias = listener.clone();
        listener.close();
        alias.close();
        assert_eq!(alias.native_close_count(), 1);
        assert!(matches!(alias.accept(), Err(IoError::Closed)));

        // Closing the listener leaves the accepted stream usable.
        assert!(accepted.is_quiet());
        client.write_all(b"y").unwrap();
        while accepted.is_quiet() {
            std::thread::yield_now();
        }
        assert_eq!(accepted.read_byte(), Ok(b'y'), "a look takes nothing");
        assert!(accepted.is_quiet() && client.is_quiet());
        let (a, b) = Socket::pair().unwrap();
        let (left, gone) = Socket::pair().unwrap();
        assert!(left.is_quiet());
        gone.close();
        assert!(!left.is_quiet(), "the end of the stream is news too");
        for socket in [client, accepted, a, b] {
            assert_ready(&socket.inner);
            let alias = socket.clone();
            socket.close();
            alias.close();
            assert!(!alias.is_quiet());
            assert_eq!(alias.native_close_count(), 1);
            assert_eq!(alias.read_byte(), Err(IoError::Closed));
            assert_eq!(alias.write(b"z"), Err(IoError::Closed));
        }
    }
}
