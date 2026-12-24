//! The one socket option that `socket2` does not offer. Everything else about
//! a socket goes through its typed calls.

use std::os::fd::{AsFd, AsRawFd};

/// Read a socket option that is an array of C words. There is no answer if
/// the system does not know the option or fills only a part of the array.
pub(crate) fn option_words<const N: usize>(
    socket: impl AsFd,
    level: libc::c_int,
    name: libc::c_int,
) -> Option<[u32; N]> {
    const {
        assert!(N > 0 && N <= 64);
    }
    let size = size_of::<[u32; N]>();
    let mut words = [0u32; N];
    let mut len = size as libc::socklen_t;
    // SAFETY: The descriptor stays open for the borrow. Both pointers name
    // live, aligned and disjoint locals. The system writes at most `len`
    // bytes to the first, and any bytes are valid words. It keeps neither.
    // KANI: proof_socket_option_words
    let status = unsafe {
        ask_system(
            socket.as_fd().as_raw_fd(),
            level,
            name,
            (&raw mut words).cast(),
            &raw mut len,
        )
    };
    (status == 0 && len as usize == size).then_some(words)
}

/// The call itself. The proof puts a model of the system in its place.
///
/// # Safety
/// `len` must be readable and writable, and `value` must have room for as
/// many bytes as it says.
// SAFETY: `option_words` lends its own array and that array's length.
// KANI: proof_socket_option_words
pub(crate) unsafe fn ask_system(
    fd: libc::c_int,
    level: libc::c_int,
    name: libc::c_int,
    value: *mut libc::c_void,
    len: *mut libc::socklen_t,
) -> libc::c_int {
    // SAFETY: The caller lends both places for the call.
    // KANI: proof_socket_option_words
    unsafe { libc::getsockopt(fd, level, name, value, len) }
}

/// Linux counts the packets that arrived at a socket and were thrown away.
/// The count starts over after 2^32.
#[cfg(target_os = "linux")]
pub(super) fn dropped_packets(socket: impl AsFd) -> Option<u32> {
    const DROPS: usize = libc::SK_MEMINFO_DROPS as usize;
    let memory: [u32; DROPS + 1] = option_words(socket, libc::SOL_SOCKET, libc::SO_MEMINFO)?;
    Some(memory[DROPS])
}

/// The bytes in the send buffer. They stay there until the peer's system
/// confirms them.
#[cfg(target_vendor = "apple")]
pub(super) fn unconfirmed_bytes(socket: impl AsFd) -> Option<u32> {
    option_words::<1>(socket, libc::SOL_SOCKET, libc::SO_NWRITE).map(|[count]| count)
}

/// Linux has counters for the life of a connection in `struct tcp_info`. The
/// ones here exist since version 4.19. No other socket has them.
#[cfg(target_os = "linux")]
pub(super) fn unconfirmed_bytes(socket: impl AsFd) -> Option<u32> {
    // The positions of 32-bit words. The first three counters have 64 bits.
    const ACKNOWLEDGED: usize = 120 / 4;
    const SENT: usize = 200 / 4;
    const SENT_AGAIN: usize = 208 / 4;
    const NOT_SENT: usize = 144 / 4;
    let info: [u32; SENT_AGAIN + 2] = option_words(socket, libc::IPPROTO_TCP, libc::TCP_INFO)?;
    let long = |at: usize| {
        let [a, b, c, d] = info[at].to_ne_bytes();
        let [e, f, g, h] = info[at + 1].to_ne_bytes();
        u64::from_ne_bytes([a, b, c, d, e, f, g, h])
    };
    // The handshake can count as one more confirmed byte.
    let waiting = long(SENT)
        .saturating_sub(long(SENT_AGAIN))
        .saturating_sub(long(ACKNOWLEDGED));
    let total = waiting.saturating_add(u64::from(info[NOT_SENT]));
    Some(u32::try_from(total).unwrap_or(u32::MAX))
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::option_words;
    use std::net::{Ipv4Addr, UdpSocket};

    #[test]
    fn a_complete_answer_agrees_with_socket2_and_a_partial_one_is_none() {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let known = socket2::SockRef::from(&socket).recv_buffer_size().unwrap();
        let read = option_words::<1>(&socket, libc::SOL_SOCKET, libc::SO_RCVBUF);
        assert_eq!(read, Some([u32::try_from(known).unwrap()]));
        // One word arrives where two were expected.
        assert_eq!(
            option_words::<2>(&socket, libc::SOL_SOCKET, libc::SO_RCVBUF),
            None
        );
        assert_eq!(option_words::<1>(&socket, libc::SOL_SOCKET, -1), None);
    }
}
