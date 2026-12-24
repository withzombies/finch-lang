//! System name service. A separate pool leaves the file and foreign-call
//! workers available even when every getaddrinfo call stalls. Only owned
//! names and addresses cross its boundary. Nothing points to a task stack.

use std::ffi::CString;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::sync::OnceLock;

use finch_abi::ObjHeader;

use crate::batteries::input::buffer_export;
use crate::batteries::wire::alloc_u8_array;
use crate::sched::blocking_pool::{BlockingError, BlockingPool};

use super::IoError;
use super::address::{Host, classify_host};
use super::blocking_call;
use super::deadline::Deadline;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveError {
    InvalidHost,
    InternationalName,
    NotFound,
    NoAddresses,
    TimedOut,
    TemporaryFailure(i32),
    ResolverFailure(i32),
    Refused(i32),
    Cancelled,
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHost => f.write_str("the name is not valid"),
            Self::InternationalName => f.write_str("the name is not ASCII"),
            Self::NotFound => f.write_str("there is no such name"),
            Self::NoAddresses => f.write_str("the name has no address"),
            Self::TimedOut => f.write_str("no answer in time"),
            Self::TemporaryFailure(code) => {
                write!(f, "no name server answered, try again ({code})")
            }
            Self::ResolverFailure(code) => write!(f, "the system reported an error ({code})"),
            Self::Refused(code) => write!(f, "the name server refused ({code})"),
            Self::Cancelled => f.write_str("it was cancelled"),
        }
    }
}

impl From<IoError> for ResolveError {
    fn from(e: IoError) -> Self {
        match e {
            IoError::Cancelled => Self::Cancelled,
            IoError::TimedOut => Self::TimedOut,
            IoError::ConnectionRefused => Self::Refused(libc::ECONNREFUSED),
            IoError::Lookup(inner) => inner,
            _ => Self::ResolverFailure(-e.to_neg_errno()),
        }
    }
}

impl ResolveError {
    pub(crate) fn as_io_error(self) -> IoError {
        if matches!(self, Self::Cancelled) {
            IoError::Cancelled
        } else {
            IoError::Lookup(self)
        }
    }

    fn status(self) -> (i64, i64) {
        use ResolveError::*;
        match self {
            Cancelled => (-1, 0),
            InvalidHost => (1, 0),
            InternationalName => (2, 0),
            NotFound => (3, 0),
            NoAddresses => (4, 0),
            TimedOut => (5, 0),
            TemporaryFailure(n) => (6, i64::from(n)),
            ResolverFailure(n) => (7, i64::from(n)),
            Refused(n) => (8, i64::from(n)),
        }
    }
}

/// Read only the sockaddr variant the resolver reported, including
/// unaligned addresses. Never borrow, follow or copy padding as data.
///
/// # Safety
/// A non-null address must point at least to the reported number of
/// bytes of the indicated sockaddr type for the duration of this call.
// SAFETY: Length and family checks precede every unaligned read.
// KANI: proof_resolver_sockaddr
pub(crate) unsafe fn copy_address(
    family: i32,
    raw: *const libc::sockaddr,
    len: usize,
) -> Option<SocketAddr> {
    if raw.is_null() {
        return None;
    }
    match family {
        libc::AF_INET if len >= size_of::<libc::sockaddr_in>() => {
            // SAFETY: Caller guarantees this live family and checked extent.
            // KANI: proof_resolver_sockaddr
            let addr = unsafe { raw.cast::<libc::sockaddr_in>().read_unaligned() };
            let ip = Ipv4Addr::from(addr.sin_addr.s_addr.to_ne_bytes());
            Some(SocketAddr::new(ip.into(), u16::from_be(addr.sin_port)))
        }
        libc::AF_INET6 if len >= size_of::<libc::sockaddr_in6>() => {
            // SAFETY: Caller guarantees this live family and checked extent.
            // KANI: proof_resolver_sockaddr
            let addr = unsafe { raw.cast::<libc::sockaddr_in6>().read_unaligned() };
            let ip = Ipv6Addr::from(addr.sin6_addr.s6_addr);
            Some(SocketAddrV6::new(ip, u16::from_be(addr.sin6_port), 0, addr.sin6_scope_id).into())
        }
        _ => None,
    }
}

struct AddressList(*mut libc::addrinfo);

impl Drop for AddressList {
    fn drop(&mut self) {
        // SAFETY: Non-null successful getaddrinfo list. This is its only
        // owner, and every address was copied into Rust storage.
        // KANI: proof_resolver_sockaddr
        unsafe {
            libc::freeaddrinfo(self.0);
        }
    }
}

fn native(name: String) -> Result<Vec<SocketAddr>, ResolveError> {
    let c_name = CString::new(name).map_err(|_| ResolveError::InvalidHost)?;
    let hints = libc::addrinfo {
        ai_flags: 0,
        ai_family: libc::AF_UNSPEC,
        ai_socktype: libc::SOCK_STREAM,
        ai_protocol: libc::IPPROTO_TCP,
        ai_addrlen: 0,
        ai_addr: std::ptr::null_mut(),
        ai_canonname: std::ptr::null_mut(),
        ai_next: std::ptr::null_mut(),
    };
    let mut ptr = std::ptr::null_mut();
    // SAFETY: NUL-terminated name, no service, initialized protocol hints,
    // and a writable result pointer, all owned by this pool worker.
    // KANI: proof_resolver_sockaddr
    let code = unsafe { libc::getaddrinfo(c_name.as_ptr(), std::ptr::null(), &hints, &mut ptr) };
    if code != 0 {
        return Err(match code {
            libc::EAI_NONAME => ResolveError::NotFound,
            #[cfg(any(target_os = "macos", target_env = "gnu"))]
            libc::EAI_NODATA => ResolveError::NoAddresses,
            libc::EAI_AGAIN => ResolveError::TemporaryFailure(code),
            libc::EAI_SYSTEM => {
                let errno = std::io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(code);
                if errno == libc::ECONNREFUSED {
                    ResolveError::Refused(errno)
                } else {
                    ResolveError::ResolverFailure(errno)
                }
            }
            _ => ResolveError::ResolverFailure(code),
        });
    }
    if ptr.is_null() {
        return Err(ResolveError::NoAddresses);
    }
    let _list = AddressList(ptr);
    let mut all = Vec::new();
    while !ptr.is_null() {
        // SAFETY: This is a live result node from the list owned by _list.
        // KANI: proof_resolver_sockaddr
        let info = unsafe { &*ptr };
        // SAFETY: getaddrinfo supplies the declared family and extent for
        // every address. Only the owned value escapes this iteration.
        // KANI: proof_resolver_sockaddr
        if let Some(address) =
            unsafe { copy_address(info.ai_family, info.ai_addr, info.ai_addrlen as usize) }
            && !all.contains(&address)
        {
            all.push(address);
        }
        ptr = info.ai_next;
    }
    if all.is_empty() {
        Err(ResolveError::NoAddresses)
    } else {
        Ok(all)
    }
}

/// A caller that leaves early detaches from the owned job. A queued
/// cancellation wins the dispatch CAS or leaves a running worker alone.
/// In either case the worker releases its own arguments and late result.
pub(crate) fn resolve_with<F>(
    pool: &BlockingPool,
    host: &str,
    deadline: Deadline,
    resolve: F,
) -> Result<Vec<SocketAddr>, ResolveError>
where
    F: FnOnce(String) -> Result<Vec<SocketAddr>, ResolveError> + Send + 'static,
{
    blocking_call::run(pool, Some(deadline), || {
        let name = host.to_owned();
        move || resolve(name)
    })
    .map_err(|error| match error {
        BlockingError::Cancelled => ResolveError::Cancelled,
        BlockingError::TimedOut => ResolveError::TimedOut,
        _ => ResolveError::ResolverFailure(libc::EIO),
    })?
}

pub(crate) fn system(name: &str, deadline: Deadline) -> Result<Vec<SocketAddr>, ResolveError> {
    static POOL: OnceLock<BlockingPool> = OnceLock::new();
    resolve_with(
        POOL.get_or_init(|| BlockingPool::new(4, 32)),
        name,
        deadline,
        native,
    )
}

pub(crate) fn lookup(name: &str, deadline: Deadline) -> Result<Vec<IpAddr>, ResolveError> {
    deadline.remaining()?;
    if !name.is_ascii() {
        return Err(ResolveError::InternationalName);
    }
    match classify_host(name) {
        Some(Host::Address(ip, None)) => Ok(vec![ip]),
        Some(Host::Name(host)) => {
            let mut ips = Vec::new();
            for endpoint in system(host, deadline)? {
                if !ips.contains(&endpoint.ip()) {
                    ips.push(endpoint.ip());
                }
            }
            if ips.is_empty() {
                Err(ResolveError::NoAddresses)
            } else {
                Ok(ips)
            }
        }
        _ => Err(ResolveError::InvalidHost),
    }
}

fn finish(
    result: Result<Vec<u8>, ResolveError>,
    kind: &mut i64,
    detail: &mut i64,
    data: &mut *mut ObjHeader,
) {
    match result {
        Ok(bytes) => *data = alloc_u8_array(&bytes),
        Err(error) => (*kind, *detail) = error.status(),
    }
}

buffer_export! {
    fn rt_dns_lookup(name: text, timeout: i64)
    out(kind: i64, detail: i64, data: *mut ObjHeader) -> () => lookup_abi, Default::default();
}

fn lookup_abi(
    name: Result<&str, std::str::Utf8Error>,
    timeout: i64,
    kind: &mut i64,
    detail: &mut i64,
    data: &mut *mut ObjHeader,
) {
    let result = (|| {
        let ips = lookup(
            name.map_err(|_| ResolveError::InvalidHost)?,
            Deadline::new(timeout)?,
        )?;
        let mut bytes = Vec::new();
        for ip in ips {
            match ip {
                IpAddr::V4(v) => {
                    bytes.push(4);
                    bytes.extend(v.octets());
                }
                IpAddr::V6(v) => {
                    bytes.push(16);
                    bytes.extend(v.octets());
                }
            }
        }
        Ok(bytes)
    })();
    finish(result, kind, detail, data)
}
