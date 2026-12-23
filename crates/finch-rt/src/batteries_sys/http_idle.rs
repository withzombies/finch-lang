//! Sessions with an open connection that wait for the next request to the same
//! origin. All threads share them, because a task can end a request on one thread
//! and start the next on another.
//!
//! - Requests to one origin meet at one lock for a push or a pop. Other origins
//!   usually have another lock. All meet at the count of idle sessions, one atomic
//!   operation at each end of a request, which has several system calls between.
//! - There are never more idle sessions than requests that ran at once recently.
//!   One that nobody has used for `keep_for` is closed, also if no request comes.
//! - A request closes its session at the end if `limit` others are idle. Sessions
//!   in use do not count, so tasks that send one request after another keep theirs.

use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use crate::sched::worker::{RuntimeInner, active_runtime_inner};

const SHARDS: usize = 16;

pub(super) struct IdlePool<S> {
    shards: [Mutex<Shard<S>>; SHARDS],
    hasher: RandomState,
    idle: AtomicUsize,
    limit: usize,
    keep_for: Duration,
}

struct Shard<S> {
    /// The sessions of an origin, the one used last at the end. Never empty.
    origins: HashMap<String, Vec<(Instant, S)>>,
    /// When a timer looks for old sessions. A runtime that has ended takes its
    /// timer along, so a time in the past does not count.
    sweep_at: Option<Instant>,
}

impl<S: Send + 'static> IdlePool<S> {
    pub(super) fn new(limit: usize, keep_for: Duration) -> Self {
        Self {
            shards: std::array::from_fn(|_| {
                Mutex::new(Shard {
                    origins: HashMap::new(),
                    sweep_at: None,
                })
            }),
            hasher: RandomState::new(),
            idle: AtomicUsize::new(0),
            limit,
            keep_for,
        }
    }

    /// The session that this origin used last, or a new one.
    pub(super) fn take<E>(
        &self,
        origin: &str,
        make: impl FnOnce() -> Result<S, E>,
    ) -> Result<S, E> {
        let mut shard = self.shard(self.index(origin));
        if let Some(sessions) = shard.origins.get_mut(origin) {
            let last = sessions.pop();
            if sessions.is_empty() {
                shard.origins.remove(origin);
            }
            if let Some((_, session)) = last {
                self.idle.fetch_sub(1, Ordering::Relaxed);
                return Ok(session);
            }
        }
        drop(shard);
        make()
    }

    /// Keep a session with an open connection for the next request.
    pub(super) fn give_back(&'static self, origin: String, session: S) {
        // Without a runtime no timer could close it later.
        let Some(runtime) = active_runtime_inner() else {
            return;
        };
        if self.idle.fetch_add(1, Ordering::Relaxed) >= self.limit {
            self.idle.fetch_sub(1, Ordering::Relaxed);
            return;
        }
        let now = Instant::now();
        let index = self.index(&origin);
        let mut shard = self.shard(index);
        let sessions = shard.origins.entry(origin).or_default();
        sessions.push((now, session));
        if shard.sweep_at.is_none_or(|at| at + self.patience() < now) {
            let at = now + self.keep_for;
            shard.sweep_at = Some(at);
            drop(shard);
            self.arm(index, at, &Arc::downgrade(&runtime));
        }
    }

    /// The shortest time between two sweeps of a shard.
    fn patience(&self) -> Duration {
        self.keep_for / 8
    }

    fn arm(&'static self, index: usize, at: Instant, runtime: &Weak<RuntimeInner>) {
        let Some(inner) = runtime.upgrade() else {
            return;
        };
        let runtime = Weak::clone(runtime);
        let sweep = Box::new(move || self.sweep(index, at, &runtime));
        let after = at.saturating_duration_since(Instant::now());
        // Only a poller that shuts down refuses a timer. The process ends then,
        // or the next runtime finds `sweep_at` in the past.
        let _ = inner.poller.schedule_callback_timer(after, sweep);
    }

    /// Runs on the thread of the poller, so it only sorts out the old sessions.
    fn sweep(&'static self, index: usize, at: Instant, runtime: &Weak<RuntimeInner>) {
        let now = Instant::now();
        let mut old = Vec::new();
        let mut shard = self.shard(index);
        if shard.sweep_at != Some(at) {
            return; // A newer timer has replaced this one.
        }
        shard.origins.retain(|_, sessions| {
            // Sessions stand in the order of their last use.
            let expired = sessions.partition_point(|(used, _)| *used + self.keep_for <= now);
            old.extend(sessions.drain(..expired));
            !sessions.is_empty()
        });
        let first = shard
            .origins
            .values()
            .filter_map(|s| s.first())
            .map(|s| s.0);
        let next = first.min().map(|used| used + self.keep_for);
        shard.sweep_at = next.map(|next| next.max(now + self.patience()));
        let next = shard.sweep_at;
        drop(shard);
        if let Some(next) = next {
            self.arm(index, next, runtime);
        }
        if !old.is_empty() {
            self.idle.fetch_sub(old.len(), Ordering::Relaxed);
            // Closing many TLS connections takes time. If the pool of threads
            // refuses the job, it drops the sessions here.
            if let Some(inner) = runtime.upgrade() {
                let _ = inner.blocking_pool.submit(move || drop(old));
            }
        }
    }

    fn index(&self, origin: &str) -> usize {
        self.hasher.hash_one(origin) as usize % SHARDS
    }

    fn shard(&self, index: usize) -> MutexGuard<'_, Shard<S>> {
        self.shards[index].lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The part of a URL that decides which connection fits, without a password, and
/// the HTTP version, because curl does not mix versions on a connection.
pub(super) fn origin_key(url: &str, version: u8) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host = authority.rsplit('@').next().unwrap_or(authority);
    format!("{version} {scheme}://{host}").to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_has_the_origin_and_no_password() {
        let key = origin_key("HTTPS://bird:secret@Finch.test:8443/a?b=http://x/", 2);
        assert_eq!(key, "2 https://finch.test:8443");
        assert_eq!(origin_key("http://finch.test?q", 0), "0 http://finch.test");
    }

    #[cfg(not(miri))]
    mod on_a_runtime {
        use super::*;
        use crate::sched::worker::Runtime;
        use crate::sched::{RuntimeConfig, TaskTerminal};

        struct Session(usize, Arc<AtomicUsize>);

        impl Drop for Session {
            fn drop(&mut self) {
                self.1.fetch_add(1, Ordering::SeqCst);
            }
        }

        fn run(work: impl FnOnce() + Send + 'static) {
            let runtime = Runtime::with_config(RuntimeConfig::default()).unwrap();
            let task = runtime.spawn(work).unwrap();
            assert_eq!(task.join_blocking(), TaskTerminal::Completed);
            runtime.shutdown();
        }

        fn pool(limit: usize, keep_ms: u64) -> &'static IdlePool<Session> {
            Box::leak(Box::new(IdlePool::new(
                limit,
                Duration::from_millis(keep_ms),
            )))
        }

        #[test]
        fn sessions_return_by_origin_up_to_the_limit() {
            run(|| {
                let closed = Arc::new(AtomicUsize::new(0));
                let made = AtomicUsize::new(0);
                let pool = pool(3, 60_000);
                let take = |origin: &str| {
                    let number = || made.fetch_add(1, Ordering::SeqCst);
                    let make = || Ok::<_, ()>(Session(number(), closed.clone()));
                    pool.take(origin, make).unwrap()
                };
                let (a, b) = (take("a"), take("b"));
                pool.give_back("a".to_owned(), a);
                pool.give_back("b".to_owned(), b);
                let a = take("a");
                assert_eq!(a.0, 0, "the other origin was used last");
                let more = [take("a"), take("a"), take("a")];
                assert_eq!(made.load(Ordering::SeqCst), 5);
                // Five sessions exist, but only one of them is idle.
                pool.give_back("a".to_owned(), a);
                assert_eq!(closed.load(Ordering::SeqCst), 0);
                for session in more {
                    pool.give_back("a".to_owned(), session);
                }
                assert_eq!(closed.load(Ordering::SeqCst), 2);
                assert_eq!(pool.idle.load(Ordering::SeqCst), 3);
            });
        }

        #[test]
        fn an_unused_session_closes_without_another_request() {
            run(|| {
                let closed = Arc::new(AtomicUsize::new(0));
                let pool = pool(100, 80);
                for n in 0..20 {
                    let make = || Ok::<_, ()>(Session(n, closed.clone()));
                    let session = pool.take(&n.to_string(), make).unwrap();
                    pool.give_back(n.to_string(), session);
                }
                assert_eq!(closed.load(Ordering::SeqCst), 0);
                let start = Instant::now();
                while closed.load(Ordering::SeqCst) < 20 {
                    assert!(start.elapsed() < Duration::from_secs(10));
                    crate::sched::worker::sleep_current_task(Duration::from_millis(5));
                }
                assert_eq!(pool.idle.load(Ordering::SeqCst), 0);
            });
        }
    }
}
