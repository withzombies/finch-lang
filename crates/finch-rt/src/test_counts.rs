//! Where the tries of a program for `finch fuzz` go. Compiled code counts, and at
//! the end of each try this module looks for what no earlier try reached. What the
//! counts mean is in [`finch_abi::counts`].

use std::array;
use std::sync::atomic::{AtomicU64, Ordering};

use finch_abi::counts::{COUNTERS, class, new_record};
use finch_abi::draws::Counting;
use finch_abi::test_case::RecordKind;

use crate::test_log::record_bytes;

const BYTES: usize = size_of::<u64>();
const WORDS: usize = COUNTERS / BYTES;

/// One byte for each place. The generated program adds to single bytes, and this
/// module reads and clears eight at once. All tasks of such a program run on one
/// thread and have ended when it does. No other program has code that writes here.
#[allow(non_upper_case_globals)]
#[unsafe(no_mangle)]
pub static rt_test_counts: [AtomicU64; WORDS] = [const { AtomicU64::new(0) }; WORDS];

/// A process that recorded so much stops, so that its runner can read all of it.
const MOST_RECORDED: usize = 8 << 20;

const NS_PER_MS: u64 = 1_000_000;

/// What the tries of this process and earlier ones reached.
pub(crate) struct Counts {
    counting: Counting,
    /// Begin no other try after this time.
    end: Option<u64>,
    recorded: usize,
}

/// Take the counts of the places up to `used` that are not zero, and clear them.
fn take(used: usize) -> Vec<(u32, u8)> {
    let mut taken = Vec::new();
    for (index, word) in rt_test_counts.iter().take(used.div_ceil(BYTES)).enumerate() {
        if word.load(Ordering::Relaxed) == 0 {
            continue;
        }
        let bytes = word.swap(0, Ordering::Relaxed).to_ne_bytes();
        let places: [_; BYTES] = array::from_fn(|byte| index * BYTES + byte);
        let counts = places.into_iter().zip(bytes);
        let counts = counts.filter(|(_, count)| *count > 0);
        taken.extend(counts.map(|(place, count)| (place as u32, count)));
    }
    taken
}

impl Counts {
    pub(crate) fn new(counting: Counting, now: u64) -> Self {
        let end = |time: u64| now.saturating_add(time.saturating_mul(NS_PER_MS));
        Self {
            end: counting.time_ms.map(end),
            counting,
            recorded: 0,
        }
    }

    /// Whether another try can begin.
    pub(crate) fn go_on(&self, now: u64) -> bool {
        self.recorded < MOST_RECORDED && self.end.is_none_or(|end| now < end)
    }

    /// Forget what the program did before the try.
    pub(crate) fn begin_try(&self) {
        take(self.counting.known.len());
    }

    /// Tell the runner about a try that reached something new. `size` and `choices`
    /// are those of its list.
    pub(crate) fn end_try(&mut self, size: u32, choices: impl FnOnce() -> Vec<u8>) {
        let mut reached = take(self.counting.known.len());
        let mut is_new = false;
        for (place, count) in &mut reached {
            *count = class(*count);
            if let Some(known) = self.counting.known.get_mut(*place as usize) {
                is_new |= known.add(*count, size);
            }
        }
        if is_new {
            let record = new_record(&reached, &choices());
            self.recorded += record.len();
            record_bytes(RecordKind::New, &record);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use finch_abi::counts::Known;

    #[test]
    fn a_try_is_new_once_and_the_counts_begin_at_zero() {
        let mut counts = Counts::new(
            Counting {
                known: vec![Known::default(); 20],
                time_ms: Some(5),
            },
            7,
        );
        let write = |place: usize, count: u8| {
            let mut bytes = [0; BYTES];
            bytes[place % BYTES] = count;
            rt_test_counts[place / BYTES].fetch_add(u64::from_ne_bytes(bytes), Ordering::Relaxed);
        };
        let mut told = |tries: &[(usize, u8)], size| {
            tries
                .iter()
                .for_each(|(place, count)| write(*place, *count));
            let mut asked = false;
            counts.end_try(size, || {
                asked = true;
                Vec::new()
            });
            asked
        };
        assert!(!told(&[], 1));
        assert!(told(&[(0, 1), (19, 9)], 5));
        assert!(!told(&[(0, 1), (19, 15)], 5));
        assert!(told(&[(19, 16)], 5));
        assert!(told(&[(0, 1)], 4));
        write(3, 1);
        counts.begin_try();
        assert_eq!(take(20), []);
        assert!(counts.go_on(7 + 5 * NS_PER_MS - 1) && !counts.go_on(7 + 5 * NS_PER_MS));
    }
}
