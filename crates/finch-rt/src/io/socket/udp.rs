//! Datagram boundaries survive every retry. A zero-byte receive is a packet.
//! TCP's serialized direction turns also protect simultaneous UDP readers.

use super::batch::{Batch, Held, MOST_PACKETS};
use super::{IoError, PollDirection, SocketInner, acquire_direction_turn};
use crate::io::{deadline::Deadline, dial};
use rustix::buffer::spare_capacity;
use rustix::net::{RecvFlags, recvfrom};
use socket2::SockRef;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket as Native};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};

/// A standard UDP datagram fits in the 16-bit IP payload length, minus
/// at least the UDP header. A receive buffer this large fits either family.
pub(crate) const MAX_DATAGRAM: usize = 65_535;

/// Read a sentinel byte when a larger packet is possible, even at limit 0.
pub(crate) const fn receive_capacity(limit: usize) -> usize {
    if limit >= MAX_DATAGRAM {
        MAX_DATAGRAM
    } else {
        limit + 1
    }
}

/// Packets wait in the receive buffer while the program is busy, and the
/// system drops those that do not fit. Its own default holds about 90 packets
/// of a video call on Linux. Every socket asks for this much instead. The
/// system uses memory only for packets that wait.
pub(crate) const USUAL_RECEIVE_BUFFER: usize = 4 * 1024 * 1024;

/// Linux counts its bookkeeping in the size of a buffer. It doubles the size
/// that a program asks for and reports the doubled one. macOS reports what
/// was asked for. Divide by this to get the same meaning on both.
const REPORTED_PER_BYTE: usize = if cfg!(target_os = "linux") { 2 } else { 1 };

pub(crate) const fn usable_size(reported: usize, per_byte: usize) -> usize {
    reported / per_byte
}

/// The system takes the size as a C int. Linux reads a negative one as the
/// largest size it allows and raises a zero to its minimum.
pub(crate) const fn buffer_request(bytes: i64) -> Option<usize> {
    if bytes >= 1 && bytes <= i32::MAX as i64 {
        Some(bytes as usize)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferSide {
    Receive,
    Send,
}

impl BufferSide {
    fn read(self, socket: &Native) -> Result<usize, IoError> {
        let socket = SockRef::from(socket);
        let reported = match self {
            Self::Receive => socket.recv_buffer_size(),
            Self::Send => socket.send_buffer_size(),
        };
        reported
            .map(|size| usable_size(size, REPORTED_PER_BYTE))
            .map_err(dial::io_error)
    }

    fn ask(self, socket: &Native, bytes: usize) -> Result<(), IoError> {
        let socket = SockRef::from(socket);
        let answer = match self {
            Self::Receive => socket.set_recv_buffer_size(bytes),
            Self::Send => socket.set_send_buffer_size(bytes),
        };
        match answer.map_err(dial::io_error) {
            // Some versions of macOS refuse a size above the limit and keep
            // the old buffer. Others give the limit, as Linux does. In both
            // cases the size that is read afterwards tells the truth.
            Err(IoError::Os(libc::ENOBUFS)) => Ok(()),
            other => other,
        }
    }
}

#[derive(Clone)]
pub struct UdpSocket {
    inner: Arc<SocketInner<Native>>,
    peer: Option<SocketAddr>,
    held: Arc<Mutex<Held>>,
}

impl UdpSocket {
    /// Bind a local endpoint. Port zero asks the OS to choose the port.
    pub fn bind(local: SocketAddr) -> Result<Self, IoError> {
        Self::open(local, None)
    }

    /// Pick an ephemeral local port and let the OS filter packets by peer.
    /// No handshake takes place. The peer is fixed before the handle escapes.
    pub fn connect(peer: SocketAddr) -> Result<Self, IoError> {
        if peer.port() == 0 {
            return Err(IoError::InvalidInput);
        }
        let any = if peer.is_ipv4() {
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
        } else {
            SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
        };
        Self::open(any, Some(peer))
    }

    fn open(local: SocketAddr, peer: Option<SocketAddr>) -> Result<Self, IoError> {
        crate::io::deadline::check_cancellation()?;
        let socket = Native::bind(local).map_err(dial::io_error)?;
        socket.set_nonblocking(true).map_err(dial::io_error)?;
        // Take what the system allows, and keep a larger system default. The
        // socket works with any size, so a failure here is not an error.
        if BufferSide::Receive
            .read(&socket)
            .is_ok_and(|size| size < USUAL_RECEIVE_BUFFER)
        {
            let _ = BufferSide::Receive.ask(&socket, USUAL_RECEIVE_BUFFER);
        }
        if let Some(peer) = peer {
            socket.connect(peer).map_err(dial::io_error)?;
        }
        Ok(Self {
            inner: SocketInner::from_configured_fd(socket),
            peer,
            held: Arc::default(),
        })
    }

    fn with_native<T>(
        &self,
        ask: impl FnOnce(&Native) -> Result<T, IoError>,
    ) -> Result<T, IoError> {
        let guard = self.inner.fd.read().unwrap_or_else(|e| e.into_inner());
        ask(guard.as_ref().ok_or(IoError::Closed)?)
    }

    pub fn local_addr(&self) -> Result<SocketAddr, IoError> {
        self.with_native(|socket| socket.local_addr().map_err(dial::io_error))
    }

    pub fn peer_addr(&self) -> Result<SocketAddr, IoError> {
        self.with_native(|socket| socket.peer_addr().map_err(dial::io_error))
    }

    /// The size of a buffer, in the bytes that a program would ask for.
    pub fn buffer_size(&self, side: BufferSide) -> Result<usize, IoError> {
        self.with_native(|socket| side.read(socket))
    }

    /// Ask for a size and return what the system gave, which can be less.
    pub fn set_buffer_size(&self, side: BufferSide, bytes: usize) -> Result<usize, IoError> {
        self.with_native(|socket| {
            side.ask(socket, bytes)?;
            side.read(socket)
        })
    }

    /// How many arriving packets the system has dropped at this socket.
    /// macOS counts them only for the whole machine, so there is no answer.
    pub fn dropped_packets(&self) -> Result<Option<u32>, IoError> {
        self.with_native(|_socket| {
            #[cfg(target_os = "linux")]
            return Ok(super::option::dropped_packets(_socket));
            #[cfg(not(target_os = "linux"))]
            Ok(None)
        })
    }

    /// Send one whole packet on a socket with a fixed peer.
    pub fn send(&self, bytes: &[u8]) -> Result<(), IoError> {
        self.send_packet(bytes, None)
    }

    pub fn send_to(&self, bytes: &[u8], destination: SocketAddr) -> Result<(), IoError> {
        self.send_packet(bytes, Some(destination))
    }

    /// A packet leaves in one system call, so tasks that share a socket do not
    /// wait for each other. Only a full socket needs the turn, since the poller
    /// keeps one waiter for each direction.
    fn send_packet(&self, bytes: &[u8], destination: Option<SocketAddr>) -> Result<(), IoError> {
        crate::io::deadline::check_cancellation()?;
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(IoError::Closed);
        }
        // Never let send_to bypass connected-socket peer filtering. Some
        // kernels honor a different destination and others silently ignore it.
        match (self.peer, destination) {
            (Some(_), None) => {}
            (None, Some(to)) if to.port() != 0 => {}
            _ => return Err(IoError::InvalidInput),
        }
        if bytes.len() > MAX_DATAGRAM {
            return Err(IoError::Os(libc::EMSGSIZE));
        }
        let attempt = |socket: &Native| {
            let sent = retry(|| match destination {
                Some(address) => socket.send_to(bytes, address),
                None => socket.send(bytes),
            })?;
            if sent == bytes.len() {
                Ok(())
            } else {
                Err(IoError::Os(libc::EIO))
            }
        };
        match self.with_native(attempt) {
            Err(IoError::WouldBlock) => {}
            done => return done,
        }
        let cb = self.inner.poller.as_ref().map(|(_, _, cb)| cb);
        let _turn = acquire_direction_turn(&self.inner.write_dir, cb)?;
        self.inner
            .wait_for_readiness(PollDirection::Write, None, attempt)
    }

    /// An oversized packet is consumed and reported as a size error. Reading
    /// one extra byte distinguishes an exact fit from a truncated packet.
    pub fn receive(&self, limit: usize) -> Result<(Vec<u8>, SocketAddr), IoError> {
        self.receive_until(limit, None)
    }

    pub(crate) fn receive_until(
        &self,
        limit: usize,
        deadline: Option<Deadline>,
    ) -> Result<(Vec<u8>, SocketAddr), IoError> {
        let cb = self.inner.poller.as_ref().map(|(_, _, cb)| cb);
        let _turn = acquire_direction_turn(&self.inner.read_dir, cb)?;
        // The usual limit is 64 KiB and most packets are small. Leave the rest
        // of the room untouched instead of clearing it for every packet.
        let mut bytes = Vec::with_capacity(receive_capacity(limit));
        let source = self
            .inner
            .wait_for_readiness(PollDirection::Read, deadline, |socket| {
                if let Some((held, source)) = self.held().next()? {
                    bytes = held;
                    return Ok(source);
                }
                read_packet(socket, &mut bytes)
            })?;
        within(limit, bytes, source)
    }

    /// Wait for a packet, and take those that wait behind it, up to `limit`
    /// and [`MOST_PACKETS`]. Do not suspend while holding the result.
    pub(crate) fn receive_many(
        &self,
        limit: usize,
        deadline: Option<Deadline>,
    ) -> Result<Batch, IoError> {
        let limit = limit.clamp(1, MOST_PACKETS);
        let cb = self.inner.poller.as_ref().map(|(_, _, cb)| cb);
        let _turn = acquire_direction_turn(&self.inner.read_dir, cb)?;
        let batch = self
            .inner
            .wait_for_readiness(PollDirection::Read, deadline, |socket| {
                match self.held().next_batch(limit)? {
                    Some(packets) => Ok(Batch::Owned(packets)),
                    None => self.read_batch(socket, limit),
                }
            })?;
        // A task that must stop cannot use the packets any more. Keep them
        // for the next reader, who gets them before newer ones.
        if let Err(stopped) = crate::io::deadline::check_cancellation() {
            self.held().give_back(batch.into_owned());
            return Err(stopped);
        }
        Ok(batch)
    }

    #[cfg(target_os = "linux")]
    fn read_batch(&self, socket: &Native, limit: usize) -> Result<Batch, IoError> {
        retry(|| super::batch::Lent::receive(socket, limit)).map(Batch::Lent)
    }

    #[cfg(not(target_os = "linux"))]
    fn read_batch(&self, socket: &Native, limit: usize) -> Result<Batch, IoError> {
        let mut room = Vec::with_capacity(MAX_DATAGRAM);
        let (packets, late) = super::batch::read_waiting(limit, || {
            let source = read_packet(socket, &mut room)?;
            Ok((room.as_slice().to_vec(), source))
        })?;
        if let Some(error) = late {
            self.held().fail_later(error);
        }
        Ok(Batch::Owned(packets))
    }

    /// Only the task whose turn it is to read takes this lock.
    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Close all aliases and wake active and queued receivers.
    pub fn close(&self) {
        self.inner.close_once();
    }
}

/// Replace what is in `bytes` with one packet that fits in its capacity.
fn read_packet(socket: &Native, bytes: &mut Vec<u8>) -> Result<SocketAddr, IoError> {
    retry(|| {
        bytes.clear();
        let (_, _, source) = recvfrom(socket, spare_capacity(bytes), RecvFlags::empty())?;
        let source = source.ok_or(rustix::io::Errno::IO)?;
        Ok(SocketAddr::try_from(source)?)
    })
}

fn within(
    limit: usize,
    bytes: Vec<u8>,
    source: SocketAddr,
) -> Result<(Vec<u8>, SocketAddr), IoError> {
    if bytes.len() > limit {
        return Err(IoError::Os(libc::EMSGSIZE));
    }
    Ok((bytes, source))
}

fn retry<T>(mut operation: impl FnMut() -> std::io::Result<T>) -> Result<T, IoError> {
    loop {
        match operation() {
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            result => return result.map_err(dial::io_error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    /// One task that waits for room must not hold up a packet that fits.
    #[test]
    fn a_send_does_not_wait_for_the_turn_of_another() {
        let here = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let receiver = UdpSocket::bind(here).expect("bind receiver");
        let sender = UdpSocket::bind(here).expect("bind sender");
        let to = receiver.local_addr().expect("address");
        let turn = acquire_direction_turn(&sender.inner.write_dir, None).expect("turn");
        let (tell, told) = mpsc::channel();
        let other = sender.clone();
        let task = std::thread::spawn(move || tell.send(other.send_to(b"hello", to)));
        let sent = told.recv_timeout(Duration::from_secs(5));
        drop(turn);
        task.join().expect("join").expect("tell");
        assert_eq!(sent, Ok(Ok(())), "the packet waited for the turn");
        assert_eq!(
            receiver.receive(16).map(|(bytes, _)| bytes),
            Ok(b"hello".to_vec())
        );

        sender.close();
        assert_eq!(sender.send_to(b"late", to), Err(IoError::Closed));
    }
}
