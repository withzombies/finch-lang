//! Internal bounded and rendezvous [`Channel<T>`] with atomic
//! `Pending -> Committed | Rejected` ownership transitions and single-drop
//! cleanup (`guide/src/stdlib/prelude.md#scoped`).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use finch_abi::CallStatus;

use crate::sync::bridge::{Interruption, WaiterHandle, scheduler_hooks};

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

enum SenderState<T> {
    Pending(T),
    Committed,
    Rejected(T),
}

enum ReceiverState<T> {
    Pending,
    Committed(T),
    Rejected,
}

struct PendingSender<T> {
    state: SenderState<T>,
    waiter: WaiterHandle,
}

struct PendingReceiver<T> {
    state: ReceiverState<T>,
    waiter: WaiterHandle,
}

struct ChannelState<T> {
    capacity: usize,
    closed: bool,
    buffer: VecDeque<T>,
    senders: VecDeque<Arc<Mutex<PendingSender<T>>>>,
    receivers: VecDeque<Arc<Mutex<PendingReceiver<T>>>>,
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
                buffer: VecDeque::with_capacity(capacity),
                senders: VecDeque::new(),
                receivers: VecDeque::new(),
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

        enum FastPath<T> {
            Committed { wake_recv: Option<WaiterHandle> },
            Closed(T),
            Park(Arc<Mutex<PendingSender<T>>>, WaiterHandle),
        }

        let fast = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if st.closed {
                FastPath::Closed(value)
            } else {
                match try_pair_with_receiver(&mut st, value) {
                    Ok(wake) => FastPath::Committed {
                        wake_recv: Some(wake),
                    },
                    Err(returned_val) => {
                        if st.buffer.len() < st.capacity {
                            st.buffer.push_back(returned_val);
                            FastPath::Committed { wake_recv: None }
                        } else {
                            let waiter = hooks.create_waiter();
                            let entry = Arc::new(Mutex::new(PendingSender {
                                state: SenderState::Pending(returned_val),
                                waiter,
                            }));
                            st.senders.push_back(Arc::clone(&entry));
                            FastPath::Park(entry, waiter)
                        }
                    }
                }
            }
        };

        let (entry, mut current_waiter) = match fast {
            FastPath::Committed { wake_recv } => {
                if let Some(w) = wake_recv {
                    hooks.wake_waiter(&w);
                }
                return Ok(());
            }
            FastPath::Closed(v) => return Err(ChannelSendError::Closed(v)),
            FastPath::Park(entry, w) => (entry, w),
        };

        loop {
            let _ = hooks.park_waiter(&current_waiter, /* respect_cancel = */ true);
            hooks.retire_waiter(&current_waiter);

            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut s = entry.lock().unwrap_or_else(|e| e.into_inner());
            match &s.state {
                SenderState::Committed => {
                    return Ok(());
                }
                SenderState::Rejected(_) => {
                    if let SenderState::Rejected(val) =
                        std::mem::replace(&mut s.state, SenderState::Committed)
                    {
                        return Err(ChannelSendError::Closed(val));
                    }
                    return Ok(());
                }
                SenderState::Pending(_) => {
                    if st.closed {
                        if let SenderState::Pending(val) =
                            std::mem::replace(&mut s.state, SenderState::Committed)
                        {
                            drop(s);
                            st.senders.retain(|item| !Arc::ptr_eq(item, &entry));
                            return Err(ChannelSendError::Closed(val));
                        }
                        return Ok(());
                    }
                    if let Some(intr) = hooks.check_interruption() {
                        if let SenderState::Pending(val) =
                            std::mem::replace(&mut s.state, SenderState::Committed)
                        {
                            drop(s);
                            st.senders.retain(|item| !Arc::ptr_eq(item, &entry));
                            return Err(ChannelSendError::Interrupted(intr, val));
                        }
                        return Ok(());
                    }
                    // Spurious wake while still pending: re-arm waiter.
                    let fresh = hooks.create_waiter();
                    s.waiter = fresh;
                    current_waiter = fresh;
                }
            }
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

        enum FastPath<T> {
            Ready(T, Option<WaiterHandle>),
            Closed,
            Park(Arc<Mutex<PendingReceiver<T>>>, WaiterHandle),
        }

        let fast = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(val) = st.buffer.pop_front() {
                // Freed a buffer slot: promote the oldest pending sender if any!
                let wake_sender = promote_waiting_sender_to_buffer(&mut st);
                FastPath::Ready(val, wake_sender)
            } else if let Some((val, wake_sender)) = take_from_waiting_sender(&mut st) {
                // Rendezvous direct pairing (`capacity == 0`)!
                FastPath::Ready(val, Some(wake_sender))
            } else if st.closed {
                FastPath::Closed
            } else {
                let waiter = hooks.create_waiter();
                let entry = Arc::new(Mutex::new(PendingReceiver {
                    state: ReceiverState::Pending,
                    waiter,
                }));
                st.receivers.push_back(Arc::clone(&entry));
                FastPath::Park(entry, waiter)
            }
        };

        let (entry, mut current_waiter) = match fast {
            FastPath::Ready(val, wake_sender) => {
                if let Some(w) = wake_sender {
                    hooks.wake_waiter(&w);
                }
                return Ok(val);
            }
            FastPath::Closed => return Err(ChannelRecvError::Closed),
            FastPath::Park(entry, w) => (entry, w),
        };

        loop {
            let _ = hooks.park_waiter(&current_waiter, /* respect_cancel = */ true);
            hooks.retire_waiter(&current_waiter);

            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut r = entry.lock().unwrap_or_else(|e| e.into_inner());
            match &r.state {
                ReceiverState::Committed(_) => {
                    if let ReceiverState::Committed(val) =
                        std::mem::replace(&mut r.state, ReceiverState::Rejected)
                    {
                        // Even if cancellation arrived after commitment, the value
                        // belongs to this receiver; if cancelled, drop it once here
                        // and propagate cancellation (`guide/src/stdlib/prelude.md#scoped`).
                        if let Some(intr) = hooks.check_interruption() {
                            drop(r);
                            drop(st);
                            drop(val);
                            return Err(ChannelRecvError::Interrupted(intr));
                        }
                        return Ok(val);
                    }
                    return Err(ChannelRecvError::Closed);
                }
                ReceiverState::Rejected => {
                    return Err(ChannelRecvError::Closed);
                }
                ReceiverState::Pending => {
                    if st.closed {
                        r.state = ReceiverState::Rejected;
                        drop(r);
                        st.receivers.retain(|item| !Arc::ptr_eq(item, &entry));
                        return Err(ChannelRecvError::Closed);
                    }
                    if let Some(intr) = hooks.check_interruption() {
                        r.state = ReceiverState::Rejected;
                        drop(r);
                        st.receivers.retain(|item| !Arc::ptr_eq(item, &entry));
                        return Err(ChannelRecvError::Interrupted(intr));
                    }
                    let fresh = hooks.create_waiter();
                    r.waiter = fresh;
                    current_waiter = fresh;
                }
            }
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
            let mut wakes = Vec::new();
            while let Some(sender) = st.senders.pop_front() {
                let mut s = sender.lock().unwrap_or_else(|e| e.into_inner());
                if matches!(s.state, SenderState::Pending(_))
                    && let SenderState::Pending(val) =
                        std::mem::replace(&mut s.state, SenderState::Committed)
                {
                    s.state = SenderState::Rejected(val);
                    wakes.push(s.waiter);
                }
            }
            while let Some(recv) = st.receivers.pop_front() {
                let mut r = recv.lock().unwrap_or_else(|e| e.into_inner());
                if matches!(r.state, ReceiverState::Pending) {
                    r.state = ReceiverState::Rejected;
                    wakes.push(r.waiter);
                }
            }
            wakes
        };

        let hooks = scheduler_hooks();
        for w in wakes {
            hooks.wake_waiter(&w);
        }
    }
}

fn try_pair_with_receiver<T>(st: &mut ChannelState<T>, value: T) -> Result<WaiterHandle, T> {
    while let Some(front) = st.receivers.pop_front() {
        let mut r = front.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(r.state, ReceiverState::Pending) {
            r.state = ReceiverState::Committed(value);
            return Ok(r.waiter);
        }
    }
    Err(value)
}

fn promote_waiting_sender_to_buffer<T>(st: &mut ChannelState<T>) -> Option<WaiterHandle> {
    if st.buffer.len() >= st.capacity {
        return None;
    }
    while let Some(front) = st.senders.pop_front() {
        let mut s = front.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(s.state, SenderState::Pending(_))
            && let SenderState::Pending(val) =
                std::mem::replace(&mut s.state, SenderState::Committed)
        {
            let wake = s.waiter;
            drop(s);
            st.buffer.push_back(val);
            return Some(wake);
        }
    }
    None
}

fn take_from_waiting_sender<T>(st: &mut ChannelState<T>) -> Option<(T, WaiterHandle)> {
    while let Some(front) = st.senders.pop_front() {
        let mut s = front.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(s.state, SenderState::Pending(_))
            && let SenderState::Pending(val) =
                std::mem::replace(&mut s.state, SenderState::Committed)
        {
            return Some((val, s.waiter));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// C ABI exports matching `finch_abi::symbols`
// ---------------------------------------------------------------------------

pub(crate) struct RawChannelItem {
    pub(crate) word: usize,
    pub(crate) drop_fn: Option<unsafe extern "C" fn(usize)>,
}

impl Drop for RawChannelItem {
    fn drop(&mut self) {
        if let Some(f) = self.drop_fn.take() {
            // SAFETY: Caller supplied `drop_fn` to destroy undelivered/rejected
            // `word` exactly once.
            // KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
            unsafe { f(self.word) };
        }
    }
}

/// Opaque C ABI handle for an internal bounded/rendezvous `Channel`.
pub struct RtChannel {
    channel: Channel<RawChannelItem>,
}

/// Allocates a new internal `Channel` with `capacity` slots (`0` = rendezvous)
/// (`finch_abi::symbols::RT_CHANNEL_NEW`).
// KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
#[unsafe(no_mangle)]
pub extern "C" fn rt_channel_new(capacity: usize) -> *mut RtChannel {
    Box::into_raw(Box::new(RtChannel {
        channel: Channel::new(capacity),
    }))
}

/// Consuming send on `channel` (`finch_abi::symbols::RT_CHANNEL_SEND`).
///
/// Takes ownership of `word` on **every** exit path: if rejected (closed or
/// cancelled before commitment), calls `drop_fn(word)` once on the sending task
/// before returning `CallStatus::Err` (closed) or `CallStatus::Cancel`
/// (interrupted). Returns `CallStatus::Ok` (0) on commitment.
///
/// # Safety
/// `channel` must be a valid live pointer returned by `rt_channel_new`.
// KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_channel_send(
    channel: *mut RtChannel,
    word: usize,
    drop_fn: Option<unsafe extern "C" fn(usize)>,
) -> u8 {
    if channel.is_null() {
        if let Some(f) = drop_fn {
            // SAFETY: Caller provided `drop_fn` to release `word`.
            // KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
            unsafe { f(word) };
        }
        return CallStatus::Err.as_u8();
    }
    // SAFETY: Caller guarantees `channel` is a valid live `RtChannel` pointer.
    // KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
    let chan_ref = unsafe { &(*channel).channel };
    let item = RawChannelItem { word, drop_fn };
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
/// - `channel` must be a valid live pointer returned by `rt_channel_new`.
/// - `out_word`, if non-null, must point to writable aligned `usize` storage.
// KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_channel_recv(channel: *mut RtChannel, out_word: *mut usize) -> u8 {
    if channel.is_null() {
        return CallStatus::Err.as_u8();
    }
    // SAFETY: Caller guarantees `channel` is a valid live `RtChannel` pointer.
    // KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
    let chan_ref = unsafe { &(*channel).channel };
    match chan_ref.recv() {
        Ok(mut item) => {
            let word = item.word;
            // Ownership transfers to caller; suppress automatic drop.
            item.drop_fn = None;
            if !out_word.is_null() {
                // SAFETY: Caller guarantees `out_word` is writable.
                // KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
                unsafe { *out_word = word };
            }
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
/// `channel` must be a valid live pointer returned by `rt_channel_new`.
// KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_channel_close(channel: *mut RtChannel) {
    if channel.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `channel` is a valid live `RtChannel` pointer.
    // KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
    let chan_ref = unsafe { &(*channel).channel };
    chan_ref.close();
}

/// Frees a C ABI `RtChannel` allocated by `rt_channel_new`.
///
/// # Safety
/// `channel` must be null or a valid pointer from `rt_channel_new` not yet freed.
// KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
pub unsafe fn rt_channel_free(channel: *mut RtChannel) {
    if !channel.is_null() {
        // SAFETY: Caller transfers ownership from `rt_channel_new`.
        // KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle
        unsafe { drop(Box::from_raw(channel)) };
    }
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
}
