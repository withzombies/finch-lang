//! Deadlock-free multi-mutex acquisition (`sync.withLocks`, `2..=10` distinct
//! mutexes) in ascending global ID order with reverse-order release.

use std::collections::HashSet;

use super::bridge::{CancelMaskGuard, Interruption, scheduler_hooks};
use super::mutex::{Mutex, MutexError, RawMutexCore};

/// RAII guard holding 2..=10 mutex grants acquired in ascending global ID order
/// and unlocking them in **reverse acquisition order** on drop.
pub struct MultiMutexGuard<'a> {
    /// Acquired lock cores in ascending acquisition order.
    acquired: Vec<&'a RawMutexCore>,
}

impl<'a> MultiMutexGuard<'a> {
    /// Returns the acquired cores in acquisition order (useful for testing
    /// global total-order consistency).
    pub fn acquired_ids(&self) -> Vec<u64> {
        self.acquired.iter().map(|c| c.id()).collect()
    }

    /// Disarms the guard without unlocking the acquired mutexes while freeing
    /// the guard's internal tracking vector cleanly (used by C ABI
    /// `rt_mutex_lock_multi`, where release is handled by `rt_mutex_unlock_multi`).
    pub fn disarm(mut self) {
        self.acquired.clear();
    }

    #[cfg(kani)]
    pub(crate) fn holding(cores: &[&'a RawMutexCore]) -> Self {
        Self {
            acquired: cores.to_vec(),
        }
    }
}

impl Drop for MultiMutexGuard<'_> {
    fn drop(&mut self) {
        let _mask = CancelMaskGuard::enter();
        for core in self.acquired.drain(..).rev() {
            core.unlock();
        }
    }
}

/// Validates and acquires `2..=10` distinct mutex cores in ascending stable ID
/// order (`guide/src/actors-locks-and-cleanup.md#deadlock-free-multi-locking-with-syncwithlocks`, historical design archive: `book/plan.md` lines 852–870).
///
/// - Rejects `count < 2 || count > 10` before taking any lock.
/// - Rejects duplicate handles/aliases before taking any lock.
/// - Rejects recursive acquisition by `current_task_id()` before taking any lock.
/// - Releases already-acquired prefix in **reverse acquisition order** if any
///   step is cancelled (including when a direct handoff wins a race with
///   cancellation: the new grant is included in reverse-order cleanup!).
pub fn acquire_multi_cores<'a>(
    cores: &[&'a RawMutexCore],
    site: &'static str,
) -> Result<MultiMutexGuard<'a>, MutexError> {
    acquire_multi_cores_with_hook(cores, site, |_, _| {})
}

/// Test-hooked variant of [`acquire_multi_cores`] invoking `on_step(step_index,
/// mutex_id)` immediately after each step's grant is acquired (before checking
/// cancellation for that step).
pub fn acquire_multi_cores_with_hook<'a, H>(
    cores: &[&'a RawMutexCore],
    site: &'static str,
    mut on_after_step_grant: H,
) -> Result<MultiMutexGuard<'a>, MutexError>
where
    H: FnMut(usize, u64),
{
    let count = cores.len();
    if !(2..=10).contains(&count) {
        return Err(MutexError::InvalidLockCount { count });
    }

    let hooks = scheduler_hooks();
    let me = hooks.current_task_id();

    // Step 1: Detect duplicates and recursive ownership BEFORE taking any lock.
    let mut seen = HashSet::with_capacity(count);
    for core in cores {
        let id = core.id();
        if !seen.insert(id) {
            return Err(MutexError::DuplicateMutex { mutex_id: id });
        }
        if let Some(first_site) = core.check_recursive(me) {
            return Err(core.recursive(first_site, site));
        }
    }

    // Step 2: Sort by global stable `mutex_id` ascending.
    let mut order: Vec<usize> = (0..count).collect();
    order.sort_by_key(|&idx| cores[idx].id());

    // Step 3: Acquire sequentially, arming reverse-order cleanup for every grant.
    let mut guard = MultiMutexGuard {
        acquired: Vec::with_capacity(count),
    };

    for (step, &orig_idx) in order.iter().enumerate() {
        if let Some(intr) = hooks.check_interruption() {
            drop(guard);
            return Err(MutexError::Interrupted(intr));
        }

        let core = cores[orig_idx];
        core.lock_at(site)?;
        // Grant committed! Immediately arm cleanup in `guard`.
        guard.acquired.push(core);
        on_after_step_grant(step, core.id());

        // Check cancellation right after arming cleanup (catches direct handoff
        // racing cancellation — `guard` will unlock this new grant AND all
        // previously acquired locks in reverse order!).
        if let Some(intr) = hooks.check_interruption() {
            drop(guard);
            return Err(MutexError::Interrupted(intr));
        }
    }

    Ok(guard)
}

/// Acquires `2..=10` homogeneous `Mutex<T>` handles in global ID order while
/// preserving caller argument order for snapshots and replacements.
pub fn with_locks_slice<T, R, F>(
    mutexes: &[&Mutex<T>],
    site: &'static str,
    work: F,
) -> Result<R, MutexError>
where
    T: Clone + Send,
    F: FnOnce(Vec<T>) -> Result<(Vec<T>, R), Interruption>,
{
    let cores: Vec<&RawMutexCore> = mutexes.iter().map(|m| m.core()).collect();
    let guard = acquire_multi_cores(&cores, site)?;

    // Snapshot in caller argument order.
    let snapshots: Vec<T> = mutexes.iter().map(|m| m.snapshot()).collect();
    let (replacements, reply) = match work(snapshots) {
        Ok(pair) => pair,
        Err(intr) => {
            drop(guard);
            return Err(MutexError::Interrupted(intr));
        }
    };
    assert_eq!(
        replacements.len(),
        mutexes.len(),
        "with_locks replacement count must match mutex count"
    );

    if let Some(intr) = scheduler_hooks().check_interruption() {
        drop(guard);
        return Err(MutexError::Interrupted(intr));
    }

    // Install all replacements atomically (masked, no parking/polls) before
    // unlocking any mutex.
    {
        let _mask = CancelMaskGuard::enter();
        for (m, new_val) in mutexes.iter().zip(replacements) {
            m.install(new_val);
        }
    }
    drop(guard);
    Ok(reply)
}

macro_rules! define_with_locks_n {
    (
        $fn_name:ident,
        [ $( ($ty:ident, $param:ident, $snap:ident, $repl:ident) ),+ ]
    ) => {
        /// Locks the supplied distinct mutexes in global stable ID order,
        /// passes snapshots in caller argument order to `work`, installs all
        /// replacements atomically before unlocking, and unlocks in reverse
        /// acquisition order (`guide/src/actors-locks-and-cleanup.md#deadlock-free-multi-locking-with-syncwithlocks`).
        #[allow(clippy::too_many_arguments)]
        pub fn $fn_name<$($ty: Clone + Send,)+ R, F>(
            $($param: &Mutex<$ty>,)+
            work: F,
        ) -> Result<R, MutexError>
        where
            F: FnOnce($($ty,)+) -> Result<(($($ty,)+), R), Interruption>,
        {
            let cores = [ $($param.core(),)+ ];
            let guard = acquire_multi_cores(&cores, concat!("<sync.", stringify!($fn_name), ">"))?;

            $( let $snap = $param.snapshot(); )+
            let (($($repl,)+), reply) = match work($($snap,)+) {
                Ok(pair) => pair,
                Err(intr) => {
                    drop(guard);
                    return Err(MutexError::Interrupted(intr));
                }
            };

            if let Some(intr) = scheduler_hooks().check_interruption() {
                drop(guard);
                return Err(MutexError::Interrupted(intr));
            }

            {
                let _mask = CancelMaskGuard::enter();
                $( $param.install($repl); )+
            }
            drop(guard);
            Ok(reply)
        }
    };
}

define_with_locks_n!(with_locks_2, [(A, m0, s0, r0), (B, m1, s1, r1)]);
define_with_locks_n!(
    with_locks_3,
    [(A, m0, s0, r0), (B, m1, s1, r1), (C, m2, s2, r2)]
);
define_with_locks_n!(
    with_locks_4,
    [
        (A, m0, s0, r0),
        (B, m1, s1, r1),
        (C, m2, s2, r2),
        (D, m3, s3, r3)
    ]
);
define_with_locks_n!(
    with_locks_5,
    [
        (A, m0, s0, r0),
        (B, m1, s1, r1),
        (C, m2, s2, r2),
        (D, m3, s3, r3),
        (E, m4, s4, r4)
    ]
);
define_with_locks_n!(
    with_locks_6,
    [
        (A, m0, s0, r0),
        (B, m1, s1, r1),
        (C, m2, s2, r2),
        (D, m3, s3, r3),
        (E, m4, s4, r4),
        (F0, m5, s5, r5)
    ]
);
define_with_locks_n!(
    with_locks_7,
    [
        (A, m0, s0, r0),
        (B, m1, s1, r1),
        (C, m2, s2, r2),
        (D, m3, s3, r3),
        (E, m4, s4, r4),
        (F0, m5, s5, r5),
        (G, m6, s6, r6)
    ]
);
define_with_locks_n!(
    with_locks_8,
    [
        (A, m0, s0, r0),
        (B, m1, s1, r1),
        (C, m2, s2, r2),
        (D, m3, s3, r3),
        (E, m4, s4, r4),
        (F0, m5, s5, r5),
        (G, m6, s6, r6),
        (H, m7, s7, r7)
    ]
);
define_with_locks_n!(
    with_locks_9,
    [
        (A, m0, s0, r0),
        (B, m1, s1, r1),
        (C, m2, s2, r2),
        (D, m3, s3, r3),
        (E, m4, s4, r4),
        (F0, m5, s5, r5),
        (G, m6, s6, r6),
        (H, m7, s7, r7),
        (I, m8, s8, r8)
    ]
);
define_with_locks_n!(
    with_locks_10,
    [
        (A, m0, s0, r0),
        (B, m1, s1, r1),
        (C, m2, s2, r2),
        (D, m3, s3, r3),
        (E, m4, s4, r4),
        (F0, m5, s5, r5),
        (G, m6, s6, r6),
        (H, m7, s7, r7),
        (I, m8, s8, r8),
        (J, m9, s9, r9)
    ]
);
