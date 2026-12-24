//! Nonblocking TCP and UDP sockets and reference-counted files and readers.

pub mod address;
pub(crate) mod blocking_call;
#[cfg(all(test, not(any(kani, miri))))]
mod blocking_tests;
pub(crate) mod deadline;
pub(crate) mod descriptor;
mod dial;
pub mod file;
pub mod finch_io;
pub mod resolver;
pub mod socket;
pub(crate) mod udp_bridge;

pub use file::{
    File, FileReader, rt_file_close, rt_file_open, rt_file_pread, rt_file_read, rt_file_write,
};
pub use finch_io::*;
pub use socket::{
    IoError, Listener, Socket, UdpSocket, rt_listener_accept, rt_listener_bind, rt_listener_close,
    rt_listener_local_port, rt_socket_close, rt_socket_connect, rt_socket_read, rt_socket_write,
};
pub use udp_bridge::*;

#[cfg(all(test, not(any(kani, miri))))]
mod network_tests;
