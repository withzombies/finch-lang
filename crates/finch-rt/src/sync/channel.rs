//! Internal bounded and rendezvous [`Channel<T>`] with atomic
//! `Pending -> Committed | Rejected` ownership transitions and single-drop
//! cleanup (`guide/src/stdlib/prelude.md#scoped`).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use finch_abi::{CallStatus, ObjHeader};

use crate::arc::header::rt_rc_dec_acyclic;
use crate::arc::rt_handle::{HandleDesc, handle_ref, new_handle};
use crate::scope::scope::{RawPayload, write_opt_usize};
use crate::sync::bridge::{Interruption, WaiterHandle, scheduler_hooks};
use crate::sync::wait_list::{WaitList, Woken};

/// Error returned by [`Channel::send`].
///
/// The unsent value is returned to the sending task (or dropped once on the
/// sending task if ignored), guaranteeing single-drop ownership on the sender
/// side when a send is rejected (`guide/src/stdlib/prelude.md#scoped`).
#[derive(Debug, PartialEq, Eq)]
pub enum ChannelSendError<T> {
    /// Channel was closed before the send committed.
    Closed(T),
    /// Sending task was interrupted before the send committed.
    Interrupted(Interruption, T),
}

/// Error returned by [`Channel::recv`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelRecvError {
    /// Channel is closed and empty.
    Closed,
    /// Receiving task was interrupted before a value was committed to it.
    Interrupted(Interruption),
}

/// Where a parked task and the one that answers it hand over a value. The
/// channel's lock is held for every access. A receiver finds its value here,
/// or nothing if the channel was closed. A sender finds its own value again
/// if nobody took it.
type Slot<T> = Arc<Mutex<Option<T>>>;

fn slot<T>(value: Option<T>) -> Slot<T> {
    Arc::new(Mutex::new(value))
}

fn take<T>(slot: &Slot<T>) -> Option<T> {
    slot.lock().unwrap_or_else(|e| e.into_inner()).take()
}

struct ChannelState<T> {
    capacity: usize,
    closed: bool,
    buffer: VecDeque<T>,
    senders: WaitList<Slot<T>>,
    receivers: WaitList<Slot<T>>,
}

/// Internal standard-library bounded (`capacity > 0`) or rendezvous
/// (`capacity == 0`) channel with single-transition `Pending -> Committed | Rejected`
/// ownership handoff.
pub struct Channel<T> {
    inner: Arc<Mutex<ChannelState<T>>>,
}

impl<T> Clone for Channel<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<T: Send> Channel<T> {
    /// Creates a channel with `capacity` buffer slots (`0` = rendezvous).
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ChannelState {
                capacity,
                closed: false,
                buffer: if capacity == 0 {
                    VecDeque::new()
                } else {
                    VecDeque::with_capacity(capacity)
                },
                senders: WaitList::new(),
                receivers: WaitList::new(),
            })),
        }
    }

    /// Returns the channel's configured buffer capacity (`0` = rendezvous).
    pub fn capacity(&self) -> usize {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.capacity
    }

    /// Returns `true` if [`Self::close`] has been called.
    pub fn is_closed(&self) -> bool {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.closed
    }

    /// Sends `value` into the channel with a single atomic `Pending ->
    /// Committed | Rejected` transition (`guide/src/stdlib/prelude.md#scoped`).
    ///
    /// - Once committed (paired with a receiver or placed in the buffer),
    ///   cancellation cannot retract the message.
    /// - On rejection (closed or cancelled while still `Pending`), the value is
    ///   returned to the calling sender task so the sender adopts and drops it
    ///   exactly once on its own task.
    pub fn send(&self, value: T) -> Result<(), ChannelSendError<T>> {
        let hooks = scheduler_hooks();
        if let Some(intr) = hooks.check_interruption() {
            return Err(ChannelSendError::Interrupted(intr, value));
        }

        let (mut ticket, slot) = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if st.closed {
                drop(st);
                return Err(ChannelSendError::Closed(value));
            }
            if let Some((waiter, slot)) = st.receivers.pop() {
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(value);
                drop(st);
                hooks.wake_waiter(&waiter);
                return Ok(());
            }
            if st.buffer.len() < st.capacity {
                st.buffer.push_back(value);
                return Ok(());
            }
            let slot = slot(Some(value));
            (st.senders.push(Arc::clone(&slot)), slot)
        };

        loop {
            ticket.park();
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let interrupted = match st.senders.check(&mut ticket) {
                Woken::Answered => None,
                Woken::Interrupted(intr, _) => Some(intr),
                Woken::Waiting => continue,
            };
            return match (take(&slot), interrupted) {
                (None, _) => Ok(()),
                (Some(value), None) => Err(ChannelSendError::Closed(value)),
                (Some(value), Some(intr)) => Err(ChannelSendError::Interrupted(intr, value)),
            };
        }
    }

    /// Receives the next value from the channel.
    ///
    /// If a sender commits a value into this receiver's slot before withdrawal,
    /// the receiver adopts the value even if cancellation arrived concurrently;
    /// if the receiver then propagates cancellation, it drops the value once on
    /// its own task (`guide/src/stdlib/prelude.md#scoped`).
    pub fn recv(&self) -> Result<T, ChannelRecvError> {
        let hooks = scheduler_hooks();
        if let Some(intr) = hooks.check_interruption() {
            return Err(ChannelRecvError::Interrupted(intr));
        }

        let (mut ticket, slot) = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((value, sender)) = st.next_value() {
                drop(st);
                if let Some(waiter) = sender {
                    hooks.wake_waiter(&waiter);
                }
                return Ok(value);
            }
            if st.closed {
                return Err(ChannelRecvError::Closed);
            }
            let slot = slot(None);
            (st.receivers.push(Arc::clone(&slot)), slot)
        };

        loop {
            ticket.park();
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            match st.receivers.check(&mut ticket) {
                Woken::Answered => {}
                Woken::Interrupted(intr, _) => return Err(ChannelRecvError::Interrupted(intr)),
                Woken::Waiting => continue,
            }
            let value = take(&slot).ok_or(ChannelRecvError::Closed)?;
            drop(st);
            // A committed value belongs to this receiver. If it was cancelled
            // since, it drops the value on its own task.
            return match hooks.check_interruption() {
                Some(intr) => Err(ChannelRecvError::Interrupted(intr)),
                None => Ok(value),
            };
        }
    }

    /// Closes the channel: rejects all `Pending` senders (leaving their values
    /// intact for each sender task to adopt and drop once on its own task) and
    /// wakes all waiting senders and receivers outside the lock.
    ///
    /// Already-committed buffered items remain deliverable to subsequent `recv`
    /// calls until drained; any undelivered buffered items are dropped when the
    /// final `Channel` handle drops.
    pub fn close(&self) {
        let wakes: Vec<WaiterHandle> = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if st.closed {
                return;
            }
            st.closed = true;
            let st = &mut *st;
            [&mut st.senders, &mut st.receivers]
                .into_iter()
                .flat_map(|list| core::iter::from_fn(move || list.pop()))
                .map(|(waiter, _)| waiter)
                .collect()
        };

        let hooks = scheduler_hooks();
        for w in wakes {
            hooks.wake_waiter(&w);
        }
    }
}

impl<T> ChannelState<T> {
    /// Takes the oldest value and tells which sender it lets continue. A
    /// free place in the buffer goes to the sender that waited longest.
    fn next_value(&mut self) -> Option<(T, Option<WaiterHandle>)> {
        let sender = |list: &mut WaitList<Slot<T>>| {
            let (waiter, slot) = list.pop()?;
            Some((take(&slot)?, waiter))
        };
        let Some(value) = self.buffer.pop_front() else {
            let (value, waiter) = sender(&mut self.senders)?;
            return Some((value, Some(waiter)));
        };
        let next = sender(&mut self.senders).map(|(next, waiter)| {
            self.buffer.push_back(next);
            waiter
        });
        Some((value, next))
    }
}

// ---------------------------------------------------------------------------
// C ABI exports matching `finch_abi::symbols`
// ---------------------------------------------------------------------------

/// ARC runtime handle for an internal bounded/rendezvous `Channel`.
pub type RtChannel = ObjHeader;

static CHANNEL_DESC: HandleDesc<Channel<RawPayload>> = HandleDesc::new(0x4649_4E43_485F_4348);

/// Borrows the [`Channel`] inside a live [`RtChannel`] handle.
///
/// # Safety
/// `channel` must be null or a live handle allocated by [`rt_channel_new`].
// SAFETY: HandleDesc ties the descriptor pointer to `Channel<RawPayload>`.
// KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
#[inline]
pub(crate) unsafe fn channel_ref<'a>(channel: *const RtChannel) -> Option<&'a Channel<RawPayload>> {
    // SAFETY: Caller guarantees `channel` is null or a live `RtChannel` claim.
    // KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
    unsafe { handle_ref::<Channel<RawPayload>>(channel, &CHANNEL_DESC) }
}

/// Allocates a new internal `Channel` with `capacity` slots (`0` = rendezvous)
/// (`finch_abi::symbols::RT_CHANNEL_NEW`).
// KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
#[unsafe(no_mangle)]
pub extern "C" fn rt_channel_new(capacity: usize) -> *mut RtChannel {
    new_handle(&CHANNEL_DESC, Channel::new(capacity))
}

/// Consuming send on `channel` (`finch_abi::symbols::RT_CHANNEL_SEND`).
///
/// Takes ownership of `word` on **every** exit path: if rejected (closed or
/// cancelled before commitment), calls `drop_fn(word)` once on the sending task
/// before returning `CallStatus::Err` (closed) or `CallStatus::Cancel`
/// (interrupted). Returns `CallStatus::Ok` (0) on commitment.
///
/// # Safety
/// `channel` must be null or a valid live pointer returned by `rt_channel_new`,
/// and `drop_fn` (when `Some`) must release `word` once if undelivered.
// KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_channel_send(
    channel: *mut RtChannel,
    word: usize,
    drop_fn: Option<unsafe extern "C" fn(usize)>,
) -> u8 {
    // SAFETY: Caller transfers `word` paired with its single-use `drop_fn`.
    // KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
    let item = unsafe { RawPayload::from_unsafe(word, drop_fn) };
    // SAFETY: Caller guarantees `channel` is null or a live `RtChannel` handle.
    // KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
    let Some(chan_ref) = (unsafe { channel_ref(channel) }) else {
        drop(item);
        return CallStatus::Err.as_u8();
    };
    match chan_ref.send(item) {
        Ok(()) => CallStatus::Ok.as_u8(),
        Err(ChannelSendError::Closed(rejected)) => {
            drop(rejected);
            CallStatus::Err.as_u8()
        }
        Err(ChannelSendError::Interrupted(_, rejected)) => {
            drop(rejected);
            CallStatus::Cancel.as_u8()
        }
    }
}

/// Receives one item from `channel` (`finch_abi::symbols::RT_CHANNEL_RECV`).
///
/// On `CallStatus::Ok` (0), transfers ownership of the received word into
/// `*out_word` (disarming `drop_fn`). Returns `CallStatus::Err` (1) when closed
/// and empty, or `CallStatus::Cancel` (2) when interrupted.
///
/// # Safety
/// - `channel` must be null or a valid live pointer returned by `rt_channel_new`.
/// - `out_word`, if non-null, must point to writable aligned `usize` storage.
// KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_channel_recv(channel: *mut RtChannel, out_word: *mut usize) -> u8 {
    // SAFETY: Caller guarantees `channel` is null or a live `RtChannel` handle.
    // KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
    let Some(chan_ref) = (unsafe { channel_ref(channel) }) else {
        return CallStatus::Err.as_u8();
    };
    match chan_ref.recv() {
        Ok(item) => {
            let word = item.into_word();
            // SAFETY: Caller guarantees `out_word` is writable when non-null.
            // KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
            unsafe { write_opt_usize(out_word, word) };
            CallStatus::Ok.as_u8()
        }
        Err(ChannelRecvError::Closed) => CallStatus::Err.as_u8(),
        Err(ChannelRecvError::Interrupted(_)) => CallStatus::Cancel.as_u8(),
    }
}

/// Closes `channel`, waking all waiting senders and receivers
/// (`finch_abi::symbols::RT_CHANNEL_CLOSE`).
///
/// # Safety
/// `channel` must be null or a valid live pointer returned by `rt_channel_new`.
// KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_channel_close(channel: *mut RtChannel) {
    // SAFETY: Caller guarantees `channel` is null or a live `RtChannel` handle.
    // KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
    if let Some(chan_ref) = unsafe { channel_ref(channel) } {
        chan_ref.close();
    }
}

/// Releases one claim on a C ABI `RtChannel` allocated by `rt_channel_new`.
///
/// # Safety
/// `channel` must be null or a live handle with one claim transferred here.
// KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
pub unsafe fn rt_channel_free(channel: *mut RtChannel) {
    // SAFETY: Caller transfers one live claim or null.
    // KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
    unsafe { rt_rc_dec_acyclic(channel) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_recovers_from_poisoned_mutex_and_returns_rejected_values() {
        let ch = Channel::<u64>::new(2);
        let inner = Arc::clone(&ch.inner);
        let _ = std::thread::spawn(move || {
            let _g = inner.lock().unwrap();
            panic!("poison channel mutex");
        })
        .join();
        assert!(ch.inner.is_poisoned());

        assert_eq!(ch.capacity(), 2);
        assert!(!ch.is_closed());
        assert_eq!(ch.send(10), Ok(()));
        assert_eq!(ch.recv(), Ok(10));
        ch.close();
        assert!(ch.is_closed());
        assert_eq!(ch.send(99), Err(ChannelSendError::Closed(99)));
        assert_eq!(ch.recv(), Err(ChannelRecvError::Closed));
    }

    /// Runs `wait` on other threads and returns once `ready` sees them all in
    /// a queue. A thread that nobody wakes would wait for ever, so
    /// [`Waiting::results`] joins them only after each has answered.
    fn waiting<R: Send + 'static>(
        ch: &Channel<u64>,
        count: usize,
        wait: fn(&Channel<u64>) -> R,
        ready: fn(&ChannelState<u64>) -> usize,
    ) -> Waiting<R> {
        let (tx, answers) = std::sync::mpsc::channel();
        let threads = (0..count)
            .map(|_| {
                let (ch, tx) = (ch.clone(), tx.clone());
                std::thread::spawn(move || drop(tx.send(wait(&ch))))
            })
            .collect();
        while ready(&ch.inner.lock().unwrap()) < count {
            std::thread::yield_now();
        }
        Waiting { answers, threads }
    }

    struct Waiting<R> {
        answers: std::sync::mpsc::Receiver<R>,
        threads: Vec<std::thread::JoinHandle<()>>,
    }

    impl<R> Waiting<R> {
        fn results(self, why: &str) -> Vec<R> {
            let answer = |_: &_| {
                // Miri has no real clock here and reports a deadlock itself.
                if cfg!(miri) {
                    self.answers.recv().ok()
                } else {
                    let limit = std::time::Duration::from_secs(20);
                    self.answers.recv_timeout(limit).ok()
                }
            };
            let results = self.threads.iter().map(answer);
            let results = results.collect::<Option<Vec<_>>>().expect(why);
            for thread in self.threads {
                thread.join().unwrap();
            }
            results
        }
    }

    #[test]
    fn close_wakes_every_waiting_receiver() {
        let ch = Channel::new(0);
        let waiting = waiting(&ch, 2, Channel::recv, |st| st.receivers.len());
        ch.close();
        let results = waiting.results("a receiver of a closed channel must wake");
        assert_eq!(results, [(), ()].map(|()| Err(ChannelRecvError::Closed)));
    }

    #[test]
    fn close_returns_the_value_of_every_waiting_sender() {
        let ch = Channel::new(0);
        let waiting = waiting(&ch, 2, |ch| ch.send(7), |st| st.senders.len());
        ch.close();
        let results = waiting.results("a sender to a closed channel must wake");
        assert_eq!(results, [7, 7].map(|n| Err(ChannelSendError::Closed(n))));
    }

    #[test]
    fn a_receive_wakes_the_sender_whose_value_or_place_it_took() {
        for capacity in [0, 1] {
            let ch = Channel::new(capacity);
            for _ in 0..capacity {
                assert_eq!(ch.send(7), Ok(()));
            }
            let waiting = waiting(&ch, 1, |ch| ch.send(7), |st| st.senders.len());
            assert_eq!(ch.recv(), Ok(7));
            let results = waiting.results("the sender must wake after a receive");
            assert_eq!(results, [Ok(())], "capacity {capacity}");
        }
    }
}
