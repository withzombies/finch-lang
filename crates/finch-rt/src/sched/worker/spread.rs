//! Which worker starts a new task. A started task never leaves its worker, so
//! this is the only moment to keep the workers even.
//!
//! Queue lengths and idle threads say nothing here. The tasks of a server wait
//! nearly all the time, and so the worker of its accept loop looks as free as
//! the others while it owns nearly every connection. What counts is how many
//! tasks each worker owns.
//!
//! But a task that runs every few milliseconds costs more than one that waits
//! for an hour. So the worker with the fewest busy tasks starts the new one, and
//! the live tasks decide if the busy ones are about even. Whatever the busy ones
//! are, no worker gets far ahead of the others in live tasks.

use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Whether a worker that owns `own` tasks may start one more, although a free
/// worker owns only `other`.
///
/// It may be ahead by one, and by an eighth of a larger number. So a parent and
/// its short child stay together without waking another thread, and a small
/// difference between crowded workers does not send every short task away.
#[cfg_attr(kani, kani::ensures(|may: &bool| *may
    == (own as u128 <= other as u128 + other as u128 / 8 + 1)))]
pub(crate) fn may_start(own: usize, other: usize) -> bool {
    own <= other.saturating_add(other / 8).saturating_add(1)
}

/// Whether a worker with `own` live tasks can get another one at all, if some
/// free worker has only `fewest`. It may be ahead by one and by half of that.
/// So a worker cannot collect tasks without end just because they are quiet.
#[cfg_attr(kani, kani::ensures(|near: &bool| *near
    == (own as u128 <= fewest as u128 + fewest as u128 / 2 + 1)))]
pub(crate) fn is_near(own: usize, fewest: usize) -> bool {
    own <= fewest.saturating_add(fewest / 2).saturating_add(1)
}

/// The tasks of one worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub(crate) struct Owned {
    pub(crate) live: usize,
    pub(crate) busy: usize,
}

/// Whether a worker leaves a new task to a free one, if both are near the fewest
/// live tasks. The other one never has more busy tasks. So two workers cannot
/// leave a task to each other, nor can several in a circle.
#[cfg_attr(kani, kani::ensures(|leaves: &bool| *leaves == (other.busy <= own.busy
    && !(may_start(own.busy, other.busy) && may_start(own.live, other.live)))))]
pub(crate) fn leaves_to(own: Owned, other: Owned) -> bool {
    other.busy <= own.busy && !(may_start(own.busy, other.busy) && may_start(own.live, other.live))
}

/// A task that runs in one window after the other is busy, and so is a new one
/// until the end of the next window. A timer of once a second never is.
const WINDOW: Duration = Duration::from_millis(100);

/// The window a worker is in. It counts from the start of the runtime and stops
/// growing after 13 years, and then only the live tasks count.
pub(super) struct Windows {
    began: Instant,
    now: u32,
    /// Most switches between tasks only compare the time with this.
    ends: Instant,
}

impl Windows {
    pub(super) fn new(began: Instant) -> Self {
        Self {
            began,
            now: 0,
            ends: began + WINDOW,
        }
    }

    pub(super) fn at(&mut self, time: Instant) -> u32 {
        if time >= self.ends {
            let since = time.duration_since(self.began).as_millis() / WINDOW.as_millis();
            self.now = u32::try_from(since).unwrap_or(u32::MAX);
            self.ends = self.began + WINDOW * self.now.saturating_add(1);
        }
        self.now
    }
}

/// What a worker remembers about one of its tasks. Only that worker writes it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Runs {
    /// The last window in which it ran.
    window: u32,
    began: bool,
    /// Whether it counts as busy in that window, and in the one before.
    busy: bool,
    was_busy: bool,
}

impl Runs {
    pub(crate) fn pack(self) -> u64 {
        u64::from(self.window) << 3
            | u64::from(self.began) << 2
            | u64::from(self.busy) << 1
            | u64::from(self.was_busy)
    }

    pub(crate) fn unpack(word: u64) -> Self {
        let flag = |bit: u32| word >> bit & 1 != 0;
        Self {
            window: (word >> 3) as u32,
            began: flag(2),
            busy: flag(1),
            was_busy: flag(0),
        }
    }
}

/// The busy tasks of one worker.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Recent {
    window: u32,
    /// Busy tasks of the window before, and tasks that have begun in this one.
    before: u32,
    began: u32,
    /// Busy tasks of this window so far, with those that have begun in it.
    now: u32,
}

impl Recent {
    /// The counts stop here, so that two of them and the window fit in a word.
    const MOST: u32 = u16::MAX as u32;

    fn follows(window: u32, next: u32) -> bool {
        window.checked_add(1) == Some(next)
    }

    /// A task runs in `window`. It is a new one if `runs` is none.
    pub(crate) fn run(mut self, runs: Option<Runs>, window: u32) -> (Self, Runs) {
        if self.window != window {
            let follows = Self::follows(self.window, window);
            self = Self {
                window,
                before: if follows { self.now } else { 0 },
                began: 0,
                now: 0,
            };
        }
        let add = |count: u32, one: bool| (count + u32::from(one)).min(Self::MOST);
        let Some(last) = runs else {
            self.began = add(self.began, true);
            self.now = add(self.now, true);
            let runs = Runs {
                window,
                began: true,
                busy: true,
                was_busy: false,
            };
            return (self, runs);
        };
        if last.window == window {
            return (self, last);
        }
        let follows = Self::follows(last.window, window);
        self.now = add(self.now, follows);
        let runs = Runs {
            window,
            began: false,
            busy: follows,
            was_busy: follows && last.busy,
        };
        (self, runs)
    }

    /// The task that ran last has ended. It leaves nothing behind.
    pub(crate) fn end(mut self, runs: Runs) -> Self {
        let less = |count: u32, one: bool| count.saturating_sub(u32::from(one));
        self.now = less(self.now, runs.busy);
        self.began = less(self.began, runs.began);
        self.before = less(self.before, runs.was_busy);
        self
    }

    /// The busy tasks, if `newest` is the last window in which any worker ran.
    pub(crate) fn busy(self, newest: u32) -> usize {
        let busy = if self.window == newest {
            self.before.saturating_add(self.began)
        } else if Self::follows(self.window, newest) {
            self.now
        } else {
            0
        };
        busy as usize
    }
}

/// What a worker does, for the others to read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Phase {
    /// It has no permit. Before it sleeps it looks for work once more.
    Resting,
    /// It has a permit and looks at the queues next.
    Looking,
    /// It runs a task, perhaps a long calculation or a blocking call.
    Running,
}

/// Written by one worker only, and read by others when they start a task.
pub(super) struct Load {
    /// Tasks that have started here and have not ended.
    live: AtomicUsize,
    /// The first three numbers of `Recent` in one word, and the last one. They
    /// change once per window for each task that runs, and not at every switch.
    recent: AtomicU64,
    now: AtomicU32,
    phase: AtomicU8,
}

impl Load {
    pub(super) const fn new() -> Self {
        Self {
            live: AtomicUsize::new(0),
            recent: AtomicU64::new(0),
            now: AtomicU32::new(0),
            phase: AtomicU8::new(Phase::Resting as u8),
        }
    }

    pub(super) fn live(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }

    /// A reader can see the two words from different moments. Then their owner
    /// is awake and looks at the queues again before it sleeps.
    pub(super) fn recent(&self) -> Recent {
        let word = self.recent.load(Ordering::Relaxed);
        let count = |bit: u32| (word >> bit) as u32 & Recent::MOST;
        Recent {
            window: (word >> 32) as u32,
            before: count(16),
            began: count(0),
            now: self.now.load(Ordering::Relaxed),
        }
    }

    fn set_recent(&self, new: Recent) {
        let word = u64::from(new.window) << 32 | u64::from(new.before) << 16 | u64::from(new.began);
        self.recent.store(word, Ordering::Relaxed);
        self.now.store(new.now, Ordering::Relaxed);
    }

    /// The tasks here, if `newest` is the last window in which any worker ran.
    pub(super) fn owned(&self, newest: u32) -> Owned {
        Owned {
            live: self.live(),
            busy: self.recent().busy(newest),
        }
    }

    /// The last window in which this worker ran a task.
    pub(super) fn window(&self) -> u32 {
        (self.recent.load(Ordering::Relaxed) >> 32) as u32
    }

    pub(super) fn task_starts(&self, runs: &AtomicU64, window: u32) {
        self.live.store(self.live() + 1, Ordering::Relaxed);
        self.count(None, runs, window);
    }

    /// A task runs again. Nothing changes if it has already run in this window.
    pub(super) fn task_resumes(&self, runs: &AtomicU64, window: u32) {
        let last = Runs::unpack(runs.load(Ordering::Relaxed));
        if last.window != window {
            self.count(Some(last), runs, window);
        }
    }

    fn count(&self, last: Option<Runs>, runs: &AtomicU64, window: u32) {
        let (recent, next) = self.recent().run(last, window);
        self.set_recent(recent);
        runs.store(next.pack(), Ordering::Relaxed);
    }

    pub(super) fn task_ended(&self, runs: &AtomicU64) {
        self.live
            .store(self.live().saturating_sub(1), Ordering::Relaxed);
        let last = Runs::unpack(runs.load(Ordering::Relaxed));
        self.set_recent(self.recent().end(last));
    }

    /// Whoever published a task and then still reads an earlier phase comes
    /// before this worker's next look at the queues, which will find the task.
    pub(super) fn enter(&self, phase: Phase) {
        self.phase.store(phase as u8, Ordering::SeqCst);
    }

    /// Whether this worker can take a new task before the one that asks.
    pub(super) fn can_take(&self, permit_is_free: bool) -> bool {
        let phase = self.phase.load(Ordering::SeqCst);
        phase == Phase::Looking as u8 || (phase == Phase::Resting as u8 && permit_is_free)
    }
}

/// Two tasks run, end and are replaced in every order over a few windows. The
/// counts must agree with the plain definition of a busy task each time.
#[cfg_attr(miri, ignore)] // Many orders and no unsafe code.
#[test]
fn busy_tasks_are_counted_as_defined() {
    const STEPS: u32 = 5;
    let mut busy_seen = 0;
    // Each step runs one of two tasks 0, 1 or 2 windows later, and may end it.
    for order in 0..12_usize.pow(STEPS) {
        let (mut recent, mut window, mut order) = (Recent::default(), 7, order);
        // The windows in which each task ran, the first one first.
        let mut tasks: [Option<(Vec<u32>, Runs)>; 2] = [None, None];
        for _ in 0..STEPS {
            let (which, later, ends) = (order % 2, order / 2 % 3, order / 6 % 2 == 1);
            order /= 12;
            window += later as u32;
            let (mut ran, runs) = match tasks[which].take() {
                Some((ran, runs)) => (ran, Some(runs)),
                None => (Vec::new(), None),
            };
            let (next, runs) = recent.run(runs, window);
            assert_eq!(Runs::unpack(runs.pack()), runs);
            ran.push(window);
            recent = next;
            if ends {
                recent = recent.end(runs);
            } else {
                tasks[which] = Some((ran, runs));
            }
            let is_busy = |ran: &[u32], now: u32| {
                ran.contains(&now) && (ran[0] == now || ran.contains(&(now - 1)))
            };
            for newest in window..window + 3 {
                let expected = tasks
                    .iter()
                    .flatten()
                    .filter(|(ran, _)| is_busy(ran, newest - 1) || ran[0] == newest);
                let expected = expected.count();
                assert_eq!(recent.busy(newest), expected, "{tasks:?} at {newest}");
                busy_seen += expected;
            }
        }
    }
    assert!(busy_seen > 0);
}

/// What a page does with a WebSocket, a clock and a call.
#[test]
fn a_slow_timer_is_not_busy_and_a_fast_one_is() {
    let busy_after = |every: u64, count: usize| {
        let began = Instant::now();
        let mut windows = Windows::new(began);
        let mut recent = Recent::default();
        let mut runs = vec![None; count];
        for ms in (0..5_000).step_by(every as usize) {
            for one in &mut runs {
                let (next, last) = recent.run(*one, windows.at(began + Duration::from_millis(ms)));
                (recent, *one) = (next, Some(last));
            }
        }
        recent.busy(recent.window)
    };
    assert_eq!(busy_after(1_000, 1_000), 0);
    assert_eq!(busy_after(20, 50), 50);
    assert_eq!(busy_after(100, 50), 50);
    assert_eq!(busy_after(250, 50), 0);
}
