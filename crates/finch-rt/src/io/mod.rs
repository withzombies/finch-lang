//! Non-blocking `kqueue`-backed `Socket` & `Listener` and reference-counted `File` / `FileReader`.

pub mod file;
pub mod finch_io;
pub mod socket;

pub use file::{
    File, FileReader, rt_file_close, rt_file_open, rt_file_pread, rt_file_read, rt_file_write,
};
pub use finch_io::*;
pub use socket::{
    IoError, Listener, Socket, rt_listener_accept, rt_listener_bind, rt_listener_close,
    rt_listener_local_port, rt_socket_close, rt_socket_connect, rt_socket_read, rt_socket_write,
};
