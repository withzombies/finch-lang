//! Bounded verification of actual network conversions, queue dispatch and
//! address handling. Operating-system behavior is tested against loopback.

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV4};
use std::sync::atomic::AtomicU8;

use crate::io::address::{from_words, rt_ip_mask, words};
use crate::io::resolver::copy_address;
use crate::io::socket::build_sockaddr_in;
use crate::sched::blocking_pool::{Admissions, JOB_QUEUED, claim_pending};

/// A vacancy belongs to the FIFO head. Cancellation can remove
/// either waiter before or after a wake, with no duplicate grant.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(6))]
pub(super) fn proof_resolver_admission_handoff() {
    let mut queue = Admissions::new();
    let first = queue.push();
    let second = queue.push();
    assert!(queue.owns(Some(&first)));
    assert!(!queue.owns(Some(&second)));
    assert!(!queue.owns(None));
    queue.register(&first, Some(1u8));
    queue.register(&second, Some(2u8));
    assert_eq!(queue.notify_head(false), None);
    if kani::any::<bool>() {
        assert_eq!(queue.notify_head(true), Some(1));
        assert_eq!(queue.notify_head(true), None);
        assert!(queue.owns(Some(&first)));
    }
    let second_cancelled: bool = kani::any();
    if second_cancelled {
        queue.remove(&second);
        assert!(queue.owns(Some(&first)));
    }
    queue.remove(&first);
    assert!(!queue.owns(Some(&first)));
    assert_eq!(queue.owns(Some(&second)), !second_cancelled);
    assert_eq!(queue.notify_head(true), (!second_cancelled).then_some(2));
    assert_eq!(queue.notify_head(true), None);
    queue.remove(&second);
    assert!(queue.owns(None));
}

#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_ip_mask() {
    let word: u64 = kani::any();
    let prefix: i64 = kani::any();
    let masked = rt_ip_mask(word, prefix);
    assert_eq!(rt_ip_mask(masked, prefix), masked);
    let bit: u8 = kani::any::<u8>() & 63;
    let flag = 1u64 << (63 - bit);
    assert_eq!(
        masked & flag,
        if i64::from(bit) < prefix {
            word & flag
        } else {
            0
        }
    );
    let high: u64 = kani::any();
    let ip = if kani::any::<bool>() {
        IpAddr::V4(Ipv4Addr::from(word as u32))
    } else {
        IpAddr::V6(Ipv6Addr::from((u128::from(high) << 64) | u128::from(word)))
    };
    let (family, hi, lo) = words(ip);
    assert_eq!(from_words(family, hi, lo), Some(ip));
}

#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_resolver_dispatch_once() {
    use crate::sched::blocking_pool::{Dispatch, needs_worker};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let workers: usize = kani::any();
    let active: usize = kani::any();
    let queued: usize = kani::any();
    let limit: usize = kani::any();
    let demand = active as u128 + queued as u128 + 1;
    assert_eq!(
        needs_worker(workers, active, queued, limit),
        workers < limit && demand > workers as u128
    );
    let busy = AtomicUsize::new(0);
    let lease = Dispatch::new(&busy);
    assert!(needs_worker(1, busy.load(Ordering::Acquire), 0, 2));
    drop(lease);
    assert!(!needs_worker(1, busy.load(Ordering::Acquire), 0, 2));

    let state = AtomicU8::new(JOB_QUEUED);
    let first = kani::any::<bool>();
    assert!(claim_pending(&state, first));
    assert!(!claim_pending(&state, !first));
    assert!(!claim_pending(&state, first));
}

#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_resolver_sockaddr() {
    let port: u16 = kani::any();
    let addr = SocketAddrV4::new(Ipv4Addr::from(kani::any::<u32>()), port);
    let sa = build_sockaddr_in(addr);
    let src = std::ptr::addr_of!(sa).cast();
    let scope: u32 = kani::any();
    let bytes: [u8; 16] = kani::any();
    let v6 = libc::sockaddr_in6 {
        #[cfg(target_os = "macos")]
        sin6_len: size_of::<libc::sockaddr_in6>() as u8,
        sin6_family: libc::AF_INET6 as _,
        sin6_port: port.to_be(),
        sin6_flowinfo: 0,
        sin6_addr: libc::in6_addr { s6_addr: bytes },
        sin6_scope_id: scope,
    };
    let src6 = std::ptr::addr_of!(v6).cast();
    // SAFETY: Every non-null pointer denotes the stated live sockaddr.
    unsafe {
        assert_eq!(
            copy_address(libc::AF_INET, src, size_of_val(&sa)),
            Some(addr.into())
        );
        assert_eq!(copy_address(libc::AF_INET, src, size_of_val(&sa) - 1), None);
        assert_eq!(
            copy_address(libc::AF_INET6, src6, size_of_val(&v6) - 1),
            None
        );
        assert_eq!(
            copy_address(libc::AF_INET6, src6, size_of_val(&v6)),
            Some(std::net::SocketAddrV6::new(Ipv6Addr::from(bytes), port, 0, scope).into())
        );
        assert_eq!(copy_address(libc::AF_INET, std::ptr::null(), 0), None);
    }
}

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn run_smoke_proofs() {
    proof_ip_mask();
    proof_resolver_dispatch_once();
    proof_resolver_admission_handoff();
    proof_resolver_sockaddr();
}
