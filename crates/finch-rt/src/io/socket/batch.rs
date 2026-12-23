//! Several waiting packets at once. Linux hands them over in one system call.
//!
//! A packet can have 64 KiB and must not be cut off, so every packet gets
//! room for that much, in two parts. The first parts lie close together and
//! hold every packet that fits in an Ethernet frame. The second parts take
//! memory only once a longer packet is written there. The thread keeps this
//! room, at most 4 MiB, and lends it for one call that never suspends. Each
//! packet leaves it as a copy of its own size.

use super::IoError;
#[cfg(target_os = "linux")]
use super::udp::MAX_DATAGRAM;
use std::net::SocketAddr;
#[cfg(any(target_os = "linux", kani, feature = "kani-check", test))]
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};

/// One call returns no more than this, whatever the caller asks for. That
/// bounds the result to 4 MiB, and more would not save much: 64 packets
/// already share the cost of one system call.
pub(crate) const MOST_PACKETS: usize = 64;

pub(crate) type Packet = (Vec<u8>, SocketAddr);

/// Taken from the system and not yet given to the program. Only the task
/// whose turn it is to read looks here.
#[derive(Default)]
pub(crate) struct Held {
    packets: std::collections::VecDeque<Packet>,
    error: Option<IoError>,
}

impl Held {
    /// What the next reader gets before it asks the system again.
    pub(crate) fn next(&mut self) -> Result<Option<Packet>, IoError> {
        match self.packets.pop_front() {
            Some(packet) => Ok(Some(packet)),
            None => self.error.take().map_or(Ok(None), Err),
        }
    }

    pub(crate) fn next_batch(&mut self, limit: usize) -> Result<Option<Vec<Packet>>, IoError> {
        let Some(first) = self.next()? else {
            return Ok(None);
        };
        let more = self.packets.len().min(limit.saturating_sub(1));
        let rest = self.packets.drain(..more);
        Ok(Some(std::iter::once(first).chain(rest).collect()))
    }

    /// They were taken last, so they are older than all that is still here.
    pub(crate) fn give_back(&mut self, packets: Vec<Packet>) {
        for packet in packets.into_iter().rev() {
            self.packets.push_front(packet);
        }
    }

    /// Linux keeps a late error in the socket itself.
    #[cfg(any(not(target_os = "linux"), test))]
    pub(crate) fn fail_later(&mut self, error: IoError) {
        self.error = Some(error);
    }
}

/// Packets for one caller, in the order in which they arrived.
pub(crate) enum Batch {
    Owned(Vec<Packet>),
    #[cfg(target_os = "linux")]
    Lent(Lent),
}

impl Batch {
    /// Each packet in two parts, of which the second is usually empty.
    pub(crate) fn packets(&self) -> Vec<([&[u8]; 2], SocketAddr)> {
        match self {
            Self::Owned(packets) => packets
                .iter()
                .map(|(bytes, source)| ([bytes.as_slice(), &[]], *source))
                .collect(),
            #[cfg(target_os = "linux")]
            Self::Lent(room) => room.packets(),
        }
    }

    pub(crate) fn into_owned(self) -> Vec<Packet> {
        match self {
            Self::Owned(packets) => packets,
            #[cfg(target_os = "linux")]
            lent => lent
                .packets()
                .into_iter()
                .map(|(parts, source)| (parts.concat(), source))
                .collect(),
        }
    }
}

/// Read one packet after the other until nothing waits. An error after the
/// first packet is returned beside the packets, and Linux does the same.
#[cfg(any(not(target_os = "linux"), test))]
pub(crate) fn read_waiting(
    limit: usize,
    mut read: impl FnMut() -> Result<Packet, IoError>,
) -> Result<(Vec<Packet>, Option<IoError>), IoError> {
    let mut packets = vec![read()?];
    while packets.len() < limit {
        match read() {
            Ok(packet) => packets.push(packet),
            Err(IoError::WouldBlock) => break,
            Err(error) => return Ok((packets, Some(error))),
        }
    }
    Ok((packets, None))
}

/// One entry of `recvmmsg`. Linux calls it `mmsghdr`.
#[cfg(any(target_os = "linux", kani, feature = "kani-check", test))]
#[repr(C)]
pub(crate) struct Message {
    pub(crate) header: libc::msghdr,
    pub(crate) len: libc::c_uint,
}

#[cfg(target_os = "linux")]
const _: () = {
    assert!(size_of::<Message>() == size_of::<libc::mmsghdr>());
    assert!(align_of::<Message>() == align_of::<libc::mmsghdr>());
    assert!(core::mem::offset_of!(Message, len) == core::mem::offset_of!(libc::mmsghdr, msg_len));
};

/// The address of a sender as Linux writes it. IPv6 needs all 28 bytes.
#[cfg(any(target_os = "linux", kani, feature = "kani-check", test))]
#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub(crate) struct Sender(pub(crate) [u8; 28]);

#[cfg(any(target_os = "linux", kani, feature = "kani-check", test))]
impl Sender {
    pub(crate) fn address(&self, len: usize) -> Option<SocketAddr> {
        const IPV4: u16 = libc::AF_INET as u16;
        const IPV6: u16 = libc::AF_INET6 as u16;
        let port = u16::from_be_bytes([self.0[2], self.0[3]]);
        let word = |at: usize| [self.0[at], self.0[at + 1], self.0[at + 2], self.0[at + 3]];
        match u16::from_ne_bytes([self.0[0], self.0[1]]) {
            IPV4 if len >= 16 => Some(SocketAddrV4::new(Ipv4Addr::from(word(4)), port).into()),
            IPV6 if len >= 28 => {
                let mut ip = [0; 16];
                ip.copy_from_slice(&self.0[8..24]);
                let flow = u32::from_be_bytes(word(4));
                let scope = u32::from_ne_bytes(word(24));
                Some(SocketAddrV6::new(Ipv6Addr::from(ip), port, flow, scope).into())
            }
            _ => None,
        }
    }
}

/// Room for `N` packets of up to `SMALL + LARGE` bytes. It starts out as
/// zeros that the system provides without using memory for them.
#[cfg(any(target_os = "linux", kani, feature = "kani-check", test))]
pub(crate) struct Room<const N: usize, const SMALL: usize, const LARGE: usize> {
    small: Vec<u8>,
    large: Vec<u8>,
    senders: Vec<Sender>,
    parts: Vec<[libc::iovec; 2]>,
    messages: Vec<Message>,
    filled: usize,
}

#[cfg(any(target_os = "linux", kani, feature = "kani-check", test))]
impl<const N: usize, const SMALL: usize, const LARGE: usize> Room<N, SMALL, LARGE> {
    pub(crate) fn new() -> Self {
        Self {
            small: vec![0; N * SMALL],
            large: vec![0; N * LARGE],
            senders: vec![Sender([0; 28]); N],
            parts: Vec::with_capacity(N),
            messages: Vec::with_capacity(N),
            filled: 0,
        }
    }

    /// Describe room for up to `limit` packets to `ask`, which fills it and
    /// returns their number, or a negative one for an error. All pointers in
    /// the messages are valid until `ask` returns and overlap nowhere.
    pub(crate) fn fill(
        &mut self,
        limit: usize,
        ask: impl FnOnce(&mut [Message]) -> libc::c_int,
    ) -> Option<usize> {
        self.filled = 0;
        self.parts.clear();
        self.messages.clear();
        let small = self.small.chunks_exact_mut(SMALL);
        let large = self.large.chunks_exact_mut(LARGE);
        self.parts
            .extend(small.zip(large).take(limit).map(|(small, large)| {
                [small, large].map(|part| libc::iovec {
                    iov_base: part.as_mut_ptr().cast(),
                    iov_len: part.len(),
                })
            }));
        let described = self.parts.iter_mut().zip(&mut self.senders);
        self.messages
            .extend(described.map(|(parts, sender)| Message {
                header: libc::msghdr {
                    msg_name: (&raw mut sender.0).cast(),
                    msg_namelen: size_of_val(&sender.0) as libc::socklen_t,
                    msg_iov: parts.as_mut_ptr(),
                    msg_iovlen: 2,
                    msg_control: core::ptr::null_mut(),
                    msg_controllen: 0,
                    msg_flags: 0,
                },
                len: 0,
            }));
        let count = usize::try_from(ask(&mut self.messages)).ok()?;
        self.filled = count.min(self.messages.len());
        Some(self.filled)
    }

    /// Packet `index` of the last call. There is no address if the system
    /// wrote one of another kind than IPv4 and IPv6.
    pub(crate) fn packet(&self, index: usize) -> ([&[u8]; 2], Option<SocketAddr>) {
        let message = &self.messages[..self.filled][index];
        let len = (message.len as usize).min(SMALL + LARGE);
        let head = len.min(SMALL);
        let parts = [
            &self.small[index * SMALL..][..head],
            &self.large[index * LARGE..][..len - head],
        ];
        let source = self.senders[index].address(message.header.msg_namelen as usize);
        (parts, source)
    }
}

/// An Ethernet frame carries up to 1,500 bytes.
#[cfg(target_os = "linux")]
const SMALL: usize = 2048;
#[cfg(target_os = "linux")]
type ThreadRoom = Room<MOST_PACKETS, SMALL, { MAX_DATAGRAM - SMALL }>;

#[cfg(target_os = "linux")]
thread_local! {
    static ROOM: core::cell::Cell<Option<Box<ThreadRoom>>> = const { core::cell::Cell::new(None) };
}

/// The room of this thread, on loan until it is dropped. The holder must not
/// suspend, or other tasks of the thread have to make another one.
#[cfg(target_os = "linux")]
pub(crate) struct Lent(Option<Box<ThreadRoom>>);

#[cfg(target_os = "linux")]
impl Lent {
    /// Take the packets that wait, in one system call. An error after the
    /// first packet stays with the socket, and its next call reports it.
    pub(crate) fn receive(socket: impl std::os::fd::AsFd, limit: usize) -> std::io::Result<Self> {
        use std::os::fd::AsRawFd;

        let fd = socket.as_fd().as_raw_fd();
        let mut room = ROOM.take().unwrap_or_else(|| Box::new(Room::new()));
        let filled = room.fill(limit, |messages| {
            // SAFETY: The descriptor stays open for the borrow. `fill` gives
            // every message valid places of the lengths that it names, and
            // they stay in place for the call. The system keeps none. The
            // layout of a message is checked above.
            // KANI: proof_udp_batch
            unsafe {
                libc::recvmmsg(
                    fd,
                    messages.as_mut_ptr().cast(),
                    messages.len() as libc::c_uint,
                    0,
                    core::ptr::null_mut(),
                )
            }
        });
        // Read the error before anything else can replace it.
        let result = match filled {
            Some(_) => Ok(()),
            None => Err(std::io::Error::last_os_error()),
        };
        let lent = Self(Some(room));
        result?;
        // A UDP socket always names the sender, so this would be a fault.
        if lent.sources().any(|source| source.is_none()) {
            return Err(std::io::Error::from_raw_os_error(libc::EIO));
        }
        Ok(lent)
    }

    fn sources(&self) -> impl Iterator<Item = Option<SocketAddr>> {
        let room = self.0.iter();
        room.flat_map(|room| (0..room.filled).map(|index| room.packet(index).1))
    }

    fn packets(&self) -> Vec<([&[u8]; 2], SocketAddr)> {
        let Some(room) = &self.0 else {
            return Vec::new();
        };
        (0..room.filled)
            .filter_map(|index| {
                let (parts, source) = room.packet(index);
                Some((parts, source?))
            })
            .collect()
    }
}

#[cfg(target_os = "linux")]
impl Drop for Lent {
    fn drop(&mut self) {
        ROOM.set(self.0.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(byte: u8) -> Packet {
        (vec![byte], (Ipv4Addr::LOCALHOST, 9).into())
    }

    #[test]
    fn an_error_after_some_packets_waits_for_the_next_call() {
        let mut script = vec![
            Ok(packet(1)),
            Ok(packet(2)),
            Err(IoError::ConnectionRefused),
            Ok(packet(3)),
        ]
        .into_iter();
        let mut read = || script.next().unwrap_or(Err(IoError::WouldBlock));
        let (packets, error) = read_waiting(64, &mut read).unwrap();
        assert_eq!(packets, [packet(1), packet(2)]);

        let mut held = Held::default();
        held.give_back(packets);
        held.fail_later(error.unwrap());
        let first = held.next_batch(1).unwrap().unwrap();
        assert_eq!(first, [packet(1)]);
        held.give_back(first);
        assert_eq!(held.next_batch(1), Ok(Some(vec![packet(1)])));
        assert_eq!(held.next_batch(64), Ok(Some(vec![packet(2)])));
        assert_eq!(held.next_batch(64), Err(IoError::ConnectionRefused));
        assert_eq!(held.next_batch(64), Ok(None));

        // The limit holds, and the first error of all is the answer itself.
        assert_eq!(read_waiting(1, &mut read), Ok((vec![packet(3)], None)));
        assert_eq!(read_waiting(1, &mut read), Err(IoError::WouldBlock));
    }

    /// Miri has no `recvmmsg`. Write through the same pointers instead.
    #[test]
    fn miri_room_keeps_packets_apart_and_joins_their_parts() {
        let mut room = Room::<3, 4, 8>::new();
        let sent: [&[u8]; 3] = [b"", b"0123456789ab", b"xyz"];
        for limit in [3, 2] {
            let filled = room.fill(limit, |messages| {
                assert_eq!(messages.len(), limit);
                for (message, bytes) in messages.iter_mut().zip(sent) {
                    message.len = bytes.len() as libc::c_uint;
                    message.header.msg_namelen = 16;
                    // SAFETY: The room lends two parts and an address for
                    // each message, and each write stays inside one.
                    unsafe {
                        let [small, large] =
                            message.header.msg_iov.cast::<[libc::iovec; 2]>().read();
                        let head = bytes.len().min(small.iov_len);
                        let tail = bytes.len() - head;
                        assert!(tail <= large.iov_len);
                        let to = small.iov_base.cast::<u8>();
                        core::ptr::copy_nonoverlapping(bytes.as_ptr(), to, head);
                        let to = large.iov_base.cast::<u8>();
                        core::ptr::copy_nonoverlapping(bytes[head..].as_ptr(), to, tail);
                        let family = (libc::AF_INET as u16).to_ne_bytes();
                        let name = [family[0], family[1], 0x12, 0x34, 127, 0, 0, 1];
                        message.header.msg_name.cast::<[u8; 8]>().write(name);
                    }
                }
                limit as libc::c_int
            });
            assert_eq!(filled, Some(limit));
            for (index, bytes) in sent.iter().take(limit).enumerate() {
                let (parts, source) = room.packet(index);
                assert_eq!(parts.concat(), *bytes);
                assert_eq!(source, Some((Ipv4Addr::LOCALHOST, 0x1234).into()));
            }
        }
        assert_eq!(room.fill(3, |_| -1), None);
        assert_eq!(
            room.fill(0, |messages| messages.len() as libc::c_int),
            Some(0)
        );
    }
}
