//! Typed UDP calls for the Finch `io` module. A receive returns both
//! owned buffers together. Neither buffer escapes on failure.

use super::finch_io::{IOERR_OTHER, STATUS_OK, alloc_finch_u8_array, io_error_status_code};
use super::socket::udp::{BufferSide, buffer_request};
use super::{IoError, UdpSocket, dial};
use crate::arc::rt_handle::{HandleDesc, new_handle};
use crate::batteries::input::buffer_export;
use crate::collections::string::{byte_arrays, string_array, string_from_str};
use crate::sched::worker::mask_cancellation;
use finch_abi::{BufferHeader, ObjHeader};
use std::net::SocketAddr;

pub(crate) static UDP: HandleDesc<UdpSocket> = HandleDesc::new(0x4649_4E43_494F_0005);
const IOERR_LIMIT_EXCEEDED: i32 = 4;

type Text<'a> = Result<&'a str, std::str::Utf8Error>;
type Buffer = *mut BufferHeader;
type Packet = [Buffer; 2];

fn finish<T>(result: Result<T, IoError>, ok: &mut T, err: &mut Buffer) -> i32 {
    match result {
        Ok(value) => {
            *ok = value;
            STATUS_OK
        }
        Err(IoError::Os(libc::EMSGSIZE)) => IOERR_LIMIT_EXCEEDED,
        Err(error) => {
            let code = io_error_status_code(error);
            if code == IOERR_OTHER {
                *err = string_from_str(&format!("{error:?}"));
            }
            code
        }
    }
}

fn endpoint(text: Text<'_>) -> Result<SocketAddr, IoError> {
    dial::bind_target(text.map_err(|_| IoError::InvalidInput)?)
}

fn bind(text: Text<'_>, ok: &mut *mut ObjHeader, err: &mut Buffer) -> i32 {
    let socket = endpoint(text).and_then(UdpSocket::bind);
    finish(socket.map(|s| new_handle(&UDP, s)), ok, err)
}

fn connect(text: Text<'_>, ok: &mut *mut ObjHeader, err: &mut Buffer) -> i32 {
    let socket = endpoint(text).and_then(UdpSocket::connect);
    finish(socket.map(|s| new_handle(&UDP, s)), ok, err)
}

fn local(socket: Option<&UdpSocket>, ok: &mut Buffer, err: &mut Buffer) -> i32 {
    let address = socket
        .ok_or(IoError::Closed)
        .and_then(UdpSocket::local_addr);
    finish(address.map(|a| string_from_str(&a.to_string())), ok, err)
}

fn peer(socket: Option<&UdpSocket>, ok: &mut Buffer, err: &mut Buffer) -> i32 {
    let address = socket.ok_or(IoError::Closed).and_then(UdpSocket::peer_addr);
    finish(address.map(|a| string_from_str(&a.to_string())), ok, err)
}

fn send(socket: Option<&UdpSocket>, bytes: &[u8], ok: &mut u64, err: &mut Buffer) -> i32 {
    let sent = socket.ok_or(IoError::Closed).and_then(|s| s.send(bytes));
    finish(sent.map(|()| 0), ok, err)
}

fn send_to(
    socket: Option<&UdpSocket>,
    bytes: &[u8],
    to: Text<'_>,
    ok: &mut u64,
    err: &mut Buffer,
) -> i32 {
    let sent = socket
        .ok_or(IoError::Closed)
        .and_then(|s| s.send_to(bytes, endpoint(to)?));
    finish(sent.map(|()| 0), ok, err)
}

fn receive(socket: Option<&UdpSocket>, limit: i64, ok: &mut Packet, err: &mut Buffer) -> i32 {
    let packet = socket.ok_or(IoError::Closed).and_then(|s| {
        let max = usize::try_from(limit).map_err(|_| IoError::InvalidInput)?;
        s.receive(max)
    });
    finish(
        packet.map(|(bytes, peer)| {
            [
                alloc_finch_u8_array(&bytes),
                string_from_str(&peer.to_string()),
            ]
        }),
        ok,
        err,
    )
}

/// Return the packets and their senders in two arrays of the same length. An
/// empty text stands for the sender of the packet before, so that a program
/// reads each address once.
///
/// Finch then builds its values in a loop, and a cancelled task leaves a loop
/// early. The packets have left the socket and would be lost, so success
/// delays cancellation until [`received`].
fn receive_many(socket: Option<&UdpSocket>, limit: i64, ok: &mut Packet, err: &mut Buffer) -> i32 {
    let limit = match usize::try_from(limit) {
        Ok(limit) if limit > 0 => limit,
        _ => {
            *err = string_from_str(&format!(
                "receive(upTo:) needs a number of at least 1, not {limit}"
            ));
            return IOERR_OTHER;
        }
    };
    let batch = socket
        .ok_or(IoError::Closed)
        .and_then(|s| s.receive_many(limit, None));
    let arrays = batch.map(|batch| {
        let packets = batch.packets();
        let mut last = None;
        let senders: Vec<String> = packets
            .iter()
            .map(|(_, source)| match last.replace(*source) {
                Some(before) if before == *source => String::new(),
                _ => source.to_string(),
            })
            .collect();
        [
            byte_arrays(packets.iter().map(|(parts, _)| *parts)),
            string_array(senders.iter().map(String::as_str)),
        ]
    });
    if arrays.is_ok() {
        mask_cancellation(true);
    }
    finish(arrays, ok, err)
}

fn received(_: Option<&UdpSocket>) {
    mask_cancellation(false);
}

/// Finch passes 0 for the receive buffer and 1 for the send buffer.
fn side(number: i64) -> Result<BufferSide, IoError> {
    match number {
        0 => Ok(BufferSide::Receive),
        1 => Ok(BufferSide::Send),
        _ => Err(IoError::InvalidInput),
    }
}

fn buffer(socket: Option<&UdpSocket>, which: i64, ok: &mut i64, err: &mut Buffer) -> i32 {
    let size = socket
        .ok_or(IoError::Closed)
        .and_then(|s| s.buffer_size(side(which)?));
    finish(size.map(|bytes| bytes as i64), ok, err)
}

/// A program that asks for a size needs it. Less is an error that names the
/// setting, not a smaller buffer that shows up later as lost packets.
fn set_buffer(
    socket: Option<&UdpSocket>,
    which: i64,
    bytes: i64,
    ok: &mut i64,
    err: &mut Buffer,
) -> i32 {
    let linux = cfg!(target_os = "linux");
    let (name, setting) = match side(which) {
        Ok(BufferSide::Send) if linux => ("send", "net.core.wmem_max"),
        Ok(BufferSide::Send) => ("send", "kern.ipc.maxsockbuf"),
        _ if linux => ("receive", "net.core.rmem_max"),
        _ => ("receive", "kern.ipc.maxsockbuf"),
    };
    let Some(wanted) = buffer_request(bytes) else {
        let most = i32::MAX;
        *err = string_from_str(&format!(
            "a {name} buffer needs a size from 1 to {most} bytes, not {bytes}"
        ));
        return IOERR_OTHER;
    };
    let given = socket
        .ok_or(IoError::Closed)
        .and_then(|s| s.set_buffer_size(side(which)?, wanted));
    if let Ok(given) = given
        && given < wanted
    {
        *err = string_from_str(&format!(
            "the system gave {given} of the {wanted} bytes for the {name} buffer. \
             An administrator can raise {setting}"
        ));
        return IOERR_OTHER;
    }
    finish(given.map(|bytes| bytes as i64), ok, err)
}

fn dropped(socket: Option<&UdpSocket>, ok: &mut i64, err: &mut Buffer) -> i32 {
    let count = socket
        .ok_or(IoError::Closed)
        .and_then(UdpSocket::dropped_packets);
    finish(count.map(|known| known.map_or(-1, i64::from)), ok, err)
}

fn close(socket: Option<&UdpSocket>) {
    if let Some(socket) = socket {
        socket.close();
    }
}

buffer_export! {
    fn rt_finch_udp_bind(local: text) out(ok: *mut ObjHeader, err: Buffer) -> i32 => bind, IOERR_OTHER;
}
buffer_export! {
    fn rt_finch_udp_connect(peer: text) out(ok: *mut ObjHeader, err: Buffer) -> i32 => connect, IOERR_OTHER;
}
buffer_export! {
    fn rt_finch_udp_local(socket: udp) out(ok: Buffer, err: Buffer) -> i32 => local, IOERR_OTHER;
}
buffer_export! {
    fn rt_finch_udp_peer(socket: udp) out(ok: Buffer, err: Buffer) -> i32 => peer, IOERR_OTHER;
}
buffer_export! {
    fn rt_finch_udp_send(socket: udp, data: bytes) out(ok: u64, err: Buffer) -> i32 => send, IOERR_OTHER;
}
buffer_export! {
    fn rt_finch_udp_send_to(socket: udp, data: bytes, to: text)
        out(ok: u64, err: Buffer) -> i32 => send_to, IOERR_OTHER;
}
buffer_export! {
    fn rt_finch_udp_receive(socket: udp, limit: i64)
        out(ok: Packet, err: Buffer) -> i32 => receive, IOERR_OTHER;
}
buffer_export! {
    fn rt_finch_udp_receive_many(socket: udp, limit: i64)
        out(ok: Packet, err: Buffer) -> i32 => receive_many, IOERR_OTHER;
}
buffer_export! {
    fn rt_finch_udp_set_buffer(socket: udp, which: i64, bytes: i64)
        out(ok: i64, err: Buffer) -> i32 => set_buffer, IOERR_OTHER;
}
buffer_export! {
    fn rt_finch_udp_buffer(socket: udp, which: i64)
        out(ok: i64, err: Buffer) -> i32 => buffer, IOERR_OTHER;
}
buffer_export! {
    /// Return -1 where the system does not count.
    fn rt_finch_udp_dropped(socket: udp) out(ok: i64, err: Buffer) -> i32 => dropped, IOERR_OTHER;
}
buffer_export! {
    fn rt_finch_udp_close(socket: udp) -> () => close;
}
buffer_export! {
    fn rt_finch_udp_received(socket: udp) -> () => received;
}
