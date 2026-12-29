//! How a program for `finch fuzz` counts where a try goes, and how it tells its
//! runner what is new.
//!
//! The program has one byte for each place of its source, which compiled code adds
//! one to. Places are those of `finch test --coverage`. Two numbers of one place
//! count as the same if they are in one [`class`]. So a loop that runs 9 times is
//! not new after one of 10, and one of 16 is.

/// The bytes of the counters. A larger program uses each of them for several
/// places, which then look like one.
pub const COUNTERS: usize = 1 << 16;

/// The counter of a place.
pub const fn counter_of(place: u32) -> usize {
    place as usize % COUNTERS
}

/// How many counters a program with this many places uses.
pub fn used_counters(places: u32) -> usize {
    COUNTERS.min(places as usize)
}

/// One bit for how often a try came to a place: 1, 2, 3, 4 to 7, 8 to 15, 16 to
/// 31, 32 to 127, or more often. Zero if it never did.
pub const fn class(count: u8) -> u8 {
    match count {
        0 => 0,
        1 => 1,
        2 => 1 << 1,
        3 => 1 << 2,
        4..=7 => 1 << 3,
        8..=15 => 1 << 4,
        16..=31 => 1 << 5,
        32..=127 => 1 << 6,
        128.. => 1 << 7,
    }
}

/// What all tries so far reached at one place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Known {
    /// The bits of every [`class`].
    pub classes: u8,
    /// The [`size`](crate::draws::size) of the shortest list that came here.
    pub shortest: u32,
}

impl Default for Known {
    fn default() -> Self {
        Self {
            classes: 0,
            shortest: u32::MAX,
        }
    }
}

impl Known {
    /// Add a list of this size that came here. Returns whether that is news.
    pub fn add(&mut self, class: u8, size: u32) -> bool {
        let is_new = self.classes & class != class || size < self.shortest;
        self.classes |= class;
        self.shortest = self.shortest.min(size);
        is_new
    }
}

/// The text of a [`RecordKind::New`](crate::test_case::RecordKind::New): the
/// counters that a try changed with the class of each, then its choices.
pub fn new_record(reached: &[(u32, u8)], choices: &[u8]) -> Vec<u8> {
    let mut record = Vec::with_capacity(4 + reached.len() * 5 + choices.len());
    record.extend((reached.len() as u32).to_le_bytes());
    for (counter, class) in reached {
        record.extend(counter.to_le_bytes());
        record.push(*class);
    }
    record.extend(choices);
    record
}

/// A counter index and its hit-count class.
pub type Reached = (u32, u8);

/// The counters and the bytes of the choices. `None` if the record is damaged.
pub fn read_new_record(record: &[u8]) -> Option<(Vec<Reached>, &[u8])> {
    let (count, rest) = record.split_first_chunk()?;
    let length = usize::try_from(u32::from_le_bytes(*count)).ok()?;
    let (reached, choices) = rest.split_at_checked(length.checked_mul(5)?)?;
    let reached = reached.chunks_exact(5).map(|entry| {
        let (counter, class) = entry.split_first_chunk()?;
        Some((u32::from_le_bytes(*counter), *class.first()?))
    });
    Some((reached.collect::<Option<_>>()?, choices))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_count_has_one_class_and_more_never_has_a_lower_one() {
        let classes = (0..=u8::MAX).map(class).collect::<Vec<_>>();
        assert_eq!(classes[0], 0);
        assert!(classes[1..].iter().all(|class| class.count_ones() == 1));
        assert!(classes.is_sorted());
        assert_eq!(classes[255], 1 << 7);
    }

    #[test]
    fn a_new_class_or_a_shorter_list_is_news() {
        let mut known = Known::default();
        assert!(known.add(1, 9));
        assert!(!known.add(1, 9) && !known.add(1, 10));
        assert!(known.add(2, 10) && known.add(1, 8));
        assert_eq!((known.classes, known.shortest), (3, 8));
    }

    #[test]
    fn a_record_reads_back_and_damage_is_noticed() {
        let reached = vec![(3, 1), (65_535, 128)];
        let record = new_record(&reached, b"abc");
        assert_eq!(read_new_record(&record), Some((reached, &b"abc"[..])));
        for end in 0..14 {
            assert_eq!(read_new_record(&record[..end]), None);
        }
    }
}
