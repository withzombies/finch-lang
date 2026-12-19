//! Check raw DEFLATE progress before advancing a compressed ZIP entry.
//! Declared compressed lengths must be exact. No bytes from the next entry
//! or its descriptor may be mistaken for padding at the end of a stream.

pub(crate) fn advance(
    available: usize,
    capacity: usize,
    before: (u64, u64),
    after: (u64, u64),
    finished: bool,
) -> Option<(usize, usize)> {
    let consumed = usize::try_from(after.0.checked_sub(before.0)?).ok()?;
    let produced = usize::try_from(after.1.checked_sub(before.1)?).ok()?;
    if consumed > available || produced > capacity {
        return None;
    }
    if finished {
        if consumed != available {
            return None;
        }
    } else if consumed == 0 && produced == 0 {
        return None;
    }
    Some((consumed, produced))
}

#[cfg(test)]
mod tests {
    use super::advance;

    #[test]
    fn reject_stalls_counter_reversals_overruns_and_trailing_data() {
        assert_eq!(advance(1, 2, (7, 0), (8, 2), true), Some((1, 2)));
        assert_eq!(advance(0, 1, (9, 7), (9, 8), false), Some((0, 1)));
        assert_eq!(advance(0, 1, (9, 7), (9, 7), true), Some((0, 0)));
        assert_eq!(advance(0, 1, (9, 7), (9, 7), false), None);
        assert_eq!(advance(2, 1, (9, 7), (10, 8), true), None);
        assert_eq!(advance(1, 1, (9, 7), (11, 8), false), None);
        assert_eq!(advance(1, 1, (9, 7), (10, 9), false), None);
        assert_eq!(advance(1, 1, (9, 7), (8, 8), false), None);
        assert_eq!(advance(1, 1, (9, 7), (10, 6), false), None);
    }
}
