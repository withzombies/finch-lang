//! Datagram boundaries survive every retry. A zero-byte receive is a packet.
//! TCP's serialized direction turns also protect simultaneous UDP readers.

use super::{IoError, PollDirection, SocketInner, acquire_direction_turn};
use crate::io::{deadline::Deadline, dial};
use rustix::buffer::spare_capacity;
use rustix::net::{RecvFlags, recvfrom};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket as Native};
use std::sync::Arc;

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

#[derive(Clone)]
pub struct UdpSocket {
    inner: Arc<SocketInner<Native>>,
    peer: Option<SocketAddr>,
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
        if let Some(peer) = peer {
            socket.connect(peer).map_err(dial::io_error)?;
        }
        Ok(Self {
            inner: SocketInner::from_configured_fd(socket),
            peer,
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr, IoError> {
        let guard = self.inner.fd.read().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .ok_or(IoError::Closed)?
            .local_addr()
            .map_err(dial::io_error)
    }

    pub fn peer_addr(&self) -> Result<SocketAddr, IoError> {
        let guard = self.inner.fd.read().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .ok_or(IoError::Closed)?
            .peer_addr()
            .map_err(dial::io_error)
    }

    /// Send one whole packet on a socket with a fixed peer.
    pub fn send(&self, bytes: &[u8]) -> Result<(), IoError> {
        self.send_packet(bytes, None)
    }

    pub fn send_to(&self, bytes: &[u8], destination: SocketAddr) -> Result<(), IoError> {
        self.send_packet(bytes, Some(destination))
    }

    fn send_packet(&self, bytes: &[u8], destination: Option<SocketAddr>) -> Result<(), IoError> {
        let cb = self.inner.poller.as_ref().map(|(_, _, cb)| cb);
        let _turn = acquire_direction_turn(&self.inner.write_dir, cb)?;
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
        self.inner
            .wait_for_readiness(PollDirection::Write, None, |socket| {
                let sent = retry(|| match destination {
                    Some(address) => socket.send_to(bytes, address),
                    None => socket.send(bytes),
                })?;
                if sent == bytes.len() {
                    Ok(())
                } else {
                    Err(IoError::Os(libc::EIO))
                }
            })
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
                retry(|| {
                    bytes.clear();
                    let (_, _, source) =
                        recvfrom(socket, spare_capacity(&mut bytes), RecvFlags::empty())?;
                    let source = source.ok_or(rustix::io::Errno::IO)?;
                    Ok(SocketAddr::try_from(source)?)
                })
            })?;
        if bytes.len() > limit {
            return Err(IoError::Os(libc::EMSGSIZE));
        }
        Ok((bytes, source))
    }

    /// Close all aliases and wake active and queued receivers.
    pub fn close(&self) {
        self.inner.close_once();
    }
}

fn retry<T>(mut operation: impl FnMut() -> std::io::Result<T>) -> Result<T, IoError> {
    loop {
        match operation() {
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            result => return result.map_err(dial::io_error),
        }
    }
}
