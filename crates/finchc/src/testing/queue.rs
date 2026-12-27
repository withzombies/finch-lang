//! Which run comes next. Runs that share a name take turns.

use std::cmp::Reverse;
use std::collections::VecDeque;

/// The runs that nobody has started yet, as the numbers of their cases.
pub(super) struct Queue {
    free: VecDeque<usize>,
    shared: Vec<Turns>,
}

/// The runs that share one name.
struct Turns {
    name: String,
    runs: VecDeque<usize>,
    is_busy: bool,
}

/// A run to start now.
#[derive(Debug, PartialEq)]
pub(super) struct Next {
    pub case: usize,
    /// The turn that it holds. Give it back with the next request.
    pub turn: Option<Turn>,
}

/// The place of a name in `Queue::shared`.
#[derive(Debug, PartialEq)]
pub(super) struct Turn(usize);

impl Queue {
    pub fn new<'a>(runs: impl Iterator<Item = (usize, Option<&'a str>)>) -> Self {
        let mut queue = Self {
            free: VecDeque::new(),
            shared: Vec::new(),
        };
        for (case, name) in runs {
            let Some(name) = name else {
                queue.free.push_back(case);
                continue;
            };
            match queue.shared.iter_mut().find(|turns| turns.name == name) {
                Some(turns) => turns.runs.push_back(case),
                None => queue.shared.push(Turns {
                    name: name.to_owned(),
                    runs: VecDeque::from([case]),
                    is_busy: false,
                }),
            }
        }
        queue
    }

    pub fn len(&self) -> usize {
        self.free.len()
            + self
                .shared
                .iter()
                .map(|turns| turns.runs.len())
                .sum::<usize>()
    }

    pub fn clear(&mut self) {
        self.free.clear();
        self.shared.clear();
    }

    /// The next run for a worker that is done with `ended`. The name with the
    /// most runs left comes first, since no number of workers makes it shorter.
    ///
    /// `None` means that this worker can go. What is left then belongs to names
    /// that are busy, and the worker that holds such a name comes back for it.
    pub fn next(&mut self, ended: Option<Turn>) -> Option<Next> {
        if let Some(turns) = ended.and_then(|Turn(at)| self.shared.get_mut(at)) {
            turns.is_busy = false;
        }
        let ready = self.shared.iter_mut().enumerate();
        let ready = ready.filter(|(_, turns)| !turns.is_busy && !turns.runs.is_empty());
        if let Some((at, turns)) = ready.max_by_key(|(at, turns)| (turns.runs.len(), Reverse(*at)))
            && let Some(case) = turns.runs.pop_front()
        {
            turns.is_busy = true;
            let turn = Some(Turn(at));
            return Some(Next { case, turn });
        }
        let case = self.free.pop_front()?;
        Some(Next { case, turn: None })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_longest_name_goes_first_and_no_worker_waits_for_a_busy_one() {
        let names = [None, Some("a"), Some("b"), Some("b"), None, Some("b")];
        let mut queue = Queue::new(names.into_iter().enumerate());
        assert_eq!(queue.len(), 6);
        let mut next = |ended| queue.next(ended).map(|next| (next.case, next.turn));
        let turn = |at| Some(Turn(at));
        assert_eq!(next(None), Some((2, turn(1))));
        assert_eq!(next(None), Some((1, turn(0))));
        // Both names are busy, but other runs are ready.
        assert_eq!(next(None), Some((0, None)));
        assert_eq!(next(turn(1)), Some((3, turn(1))));
        assert_eq!(next(turn(0)), Some((4, None)));
        // One run is left for whoever holds its name.
        assert_eq!(next(None), None);
        assert_eq!(next(turn(1)), Some((5, turn(1))));
        assert_eq!(next(turn(1)), None);
    }
}
