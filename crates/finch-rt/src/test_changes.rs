//! The changes that a test program holds of itself. `finch mutate` switches one
//! of them on for a process.
//!
//! Only a program that it compiled calls these. The runner says in
//! [`TEST_CHANGE_ENV`](finch_abi::symbols::TEST_CHANGE_ENV) what to do.

use std::cell::Cell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use finch_abi::changes::{ChangeNote, ChangeRun, ROUNDS_AT_ONCE, Used, change_record, used_record};
use finch_abi::test_case::RecordKind;

use crate::{test_log, test_memory, trap};

struct Run {
    /// Zero if none is in use, since numbers begin at one.
    in_use: u32,
    most: Option<Used>,
    /// The notes that were made of each change.
    noted: Vec<AtomicU8>,
}

static RUN: OnceLock<Run> = OnceLock::new();
static ROUNDS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// Rounds that are not in [`ROUNDS`] yet. A task can go on in another
    /// thread, and its rounds count wherever it makes them.
    static ROUNDS_HERE: Cell<u32> = const { Cell::new(0) };
}

fn run() -> &'static Run {
    RUN.get_or_init(|| {
        let text = std::env::var(finch_abi::symbols::TEST_CHANGE_ENV).ok();
        match text.map(|text| ChangeRun::read(&text)) {
            Some(Some(ChangeRun::Use { number, most })) => Run {
                in_use: number,
                most: Some(most),
                noted: Vec::new(),
            },
            Some(Some(ChangeRun::Watch { count })) => Run {
                in_use: 0,
                most: None,
                noted: (0..count).map(|_| AtomicU8::new(0)).collect(),
            },
            None => Run {
                in_use: 0,
                most: None,
                noted: Vec::new(),
            },
            // Without its orders the run would tell something wrong.
            Some(None) => trap::stop("finch: the runner asked for a change in unknown words"),
        }
    })
}

/// Whether the program holds changes of itself, in use or not.
pub(crate) fn is_changed_program() -> bool {
    let run = run();
    run.most.is_some() || !run.noted.is_empty()
}

/// Whether this process uses the change `number`. A test that came to ask has
/// reached its place.
#[unsafe(no_mangle)]
pub extern "C" fn rt_change_is_on(number: i64) -> bool {
    let run = run();
    note(run, number, ChangeNote::Reached);
    i64::from(run.in_use) == number
}

/// Note what the change `number` would have done here.
#[unsafe(no_mangle)]
pub extern "C" fn rt_change_note(number: i64, code: i64) {
    if let Some(what) = ChangeNote::from_code(code) {
        note(run(), number, what);
    }
}

fn note(run: &Run, number: i64, note: ChangeNote) {
    let Ok(number) = u32::try_from(number) else {
        return;
    };
    let place = usize::try_from(number)
        .ok()
        .and_then(|at| at.checked_sub(1));
    let Some(noted) = place.and_then(|place| run.noted.get(place)) else {
        return;
    };
    let bit = note as u8;
    if noted.load(Ordering::Relaxed) & bit == 0 && noted.fetch_or(bit, Ordering::Relaxed) & bit == 0
    {
        test_log::record_bytes(RecordKind::Change, &change_record(number, note));
    }
}

/// Count one round of a loop, and stop a program that a change keeps in one.
#[unsafe(no_mangle)]
pub extern "C" fn rt_change_round() {
    let is_full = ROUNDS_HERE.with(|here| {
        let rounds = here.get() + 1;
        here.set(rounds % ROUNDS_AT_ONCE);
        rounds == ROUNDS_AT_ONCE
    });
    if !is_full {
        return;
    }
    let step = u64::from(ROUNDS_AT_ONCE);
    let rounds = ROUNDS.fetch_add(step, Ordering::Relaxed) + step;
    if run().most.is_some_and(|most| rounds > most.rounds) {
        trap::stop("the loops of the changed program do not end");
    }
}

/// The first case begins. A change that asks for more and more memory has to
/// end before the machine has none left.
pub(crate) fn begin_case() {
    static WATCHER: OnceLock<()> = OnceLock::new();
    let Some(most) = run().most else {
        return;
    };
    WATCHER.get_or_init(|| {
        // Without the watcher the limit of time is left.
        test_memory::watch(move || {
            if test_memory::most_memory() > most.memory {
                trap::stop("the changed program takes too much memory");
            }
        });
    });
}

/// Tell the runner what the process has used so far.
pub(crate) fn end_case() {
    if !run().noted.is_empty() {
        let used = Used {
            rounds: ROUNDS.load(Ordering::Relaxed),
            memory: test_memory::most_memory(),
        };
        test_log::record_bytes(RecordKind::Used, &used_record(used));
    }
}
