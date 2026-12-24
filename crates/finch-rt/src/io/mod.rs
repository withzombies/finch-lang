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

pub use file::{File, FileReader};
pub use finch_io::*;
pub use socket::{IoError, Listener, Socket, UdpSocket};
pub use udp_bridge::*;

#[cfg(all(test, not(any(kani, miri))))]
mod network_tests;
