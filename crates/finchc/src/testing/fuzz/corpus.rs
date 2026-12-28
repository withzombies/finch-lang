//! The lists of one test that were worth keeping. For each class of counts at each
//! place, the shortest list that came there wins, and a list that wins nowhere
//! goes. So the lists stay as few as the program has places, and short.

use std::array;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use finch_abi::counts::Known;
use finch_abi::draws::{Choice, dice::Dice, list_from_bytes, list_to_bytes, size};

use crate::testing::outcome::New;

/// The most bytes of the lists of one test in `target/fuzz/`.
const MOST_STORED: usize = 64 << 20;

/// How many lists are looked at for the next one to change.
const SOME: usize = 3;

/// The first bytes of such a file. Another version starts from nothing.
const HEADER: &[u8] = b"finch lists 1\n";

pub(super) struct Corpus {
    lists: BTreeMap<usize, Kept>,
    next: usize,
    /// The list that wins at each place and class.
    winners: BTreeMap<(u32, u8), (u32, usize)>,
    /// What the programs have to know, by the number of the place.
    known: Vec<Known>,
}

struct Kept {
    choices: Vec<Choice>,
    /// Where it wins.
    wins: usize,
    /// How often a changed form of it was tried.
    changed: u64,
}

impl Corpus {
    pub(super) fn new(places: usize) -> Self {
        Self {
            lists: BTreeMap::new(),
            next: 0,
            winners: BTreeMap::new(),
            known: vec![Known::default(); places],
        }
    }

    pub(super) fn known(&self) -> &[Known] {
        &self.known
    }

    /// How many places some list came to.
    pub(super) fn reached(&self) -> usize {
        self.known.iter().filter(|known| known.classes != 0).count()
    }

    pub(super) fn len(&self) -> usize {
        self.lists.len()
    }

    /// A list by chance. Of a few, it is the one that was changed least so far, so
    /// that a new list gets its turn soon.
    pub(super) fn next_to_change(&mut self, dice: &mut Dice) -> Vec<Choice> {
        let some: [_; SOME] = array::from_fn(|_| self.any(dice));
        let some = some.into_iter().flatten();
        let next = some.min_by_key(|number| self.lists[number].changed);
        let Some(kept) = next.and_then(|number| self.lists.get_mut(&number)) else {
            return Vec::new();
        };
        kept.changed += 1;
        kept.choices.clone()
    }

    /// The choices of any list.
    pub(super) fn other(&self, dice: &mut Dice) -> &[Choice] {
        let number = self.any(dice);
        let kept = number.and_then(|number| self.lists.get(&number));
        kept.map_or(&[], |kept| &kept.choices)
    }

    fn any(&self, dice: &mut Dice) -> Option<usize> {
        // A list that goes leaves a gap in the numbers. The next one after it is
        // as good.
        let (first, _) = self.lists.first_key_value()?;
        let number = dice.up_to((self.next - 1 - first) as u64);
        let number = first + usize::try_from(number).ok()?;
        self.lists.range(number..).next().map(|(number, _)| *number)
    }

    /// Keep what a try drew, if it wins somewhere. Another process may have found
    /// the same in the meantime.
    pub(super) fn add(&mut self, new: New) {
        let size = size(&new.list);
        let number = self.next;
        let mut wins = 0;
        for (place, class) in new.reached {
            let Some(known) = self.known.get_mut(place as usize) else {
                continue;
            };
            known.add(class, size);
            let winner = self.winners.get(&(place, class));
            if winner.is_some_and(|(shortest, _)| *shortest <= size) {
                continue;
            }
            wins += 1;
            let before = self.winners.insert((place, class), (size, number));
            if let Some((_, before)) = before
                && let Some(kept) = self.lists.get_mut(&before)
            {
                kept.wins -= 1;
                if kept.wins == 0 {
                    self.lists.remove(&before);
                }
            }
        }
        if wins > 0 {
            self.next += 1;
            let choices = new.list;
            self.lists.insert(
                number,
                Kept {
                    choices,
                    wins,
                    changed: 0,
                },
            );
        }
    }

    /// The lists for a file, the shortest first until it is full.
    pub(super) fn to_bytes(&self) -> Vec<u8> {
        let mut lists: Vec<_> = self.lists.values().collect();
        lists.sort_by_key(|kept| size(&kept.choices));
        let mut out = HEADER.to_vec();
        for kept in lists {
            let bytes = list_to_bytes(&kept.choices);
            if out.len() + bytes.len() > MOST_STORED {
                break;
            }
            out.extend((bytes.len() as u64).to_le_bytes());
            out.extend(bytes);
        }
        out
    }
}

/// Replace the file, so that a reader never finds half of it.
pub(super) fn store(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let folder = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(folder)?;
    let mut file = tempfile::NamedTempFile::new_in(folder)?;
    io::Write::write_all(&mut file, bytes)?;
    file.persist(path)?;
    Ok(())
}

/// The lists of an earlier run. A file that is damaged or not there has none, as
/// this folder is only a cache.
pub(super) fn load(path: &Path) -> Vec<Vec<Choice>> {
    let bytes = fs::read(path).unwrap_or_default();
    read(&bytes).unwrap_or_default()
}

fn read(bytes: &[u8]) -> Option<Vec<Vec<Choice>>> {
    let mut rest = bytes.strip_prefix(HEADER)?;
    let mut lists = Vec::new();
    while !rest.is_empty() {
        let (length, after) = rest.split_first_chunk()?;
        let length = usize::try_from(u64::from_le_bytes(*length)).ok()?;
        let (list, after) = after.split_at_checked(length)?;
        lists.push(list_from_bytes(list)?);
        rest = after;
    }
    Some(lists)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new(reached: &[(u32, u8)], items: u64) -> New {
        let list = (0..items).map(|list| Choice::Item { list }).collect();
        let reached = reached.to_vec();
        New { reached, list }
    }

    #[test]
    fn the_shortest_list_wins_and_one_that_wins_nowhere_goes() {
        let mut corpus = Corpus::new(4);
        let mut dice = Dice::new(1, 1);
        assert_eq!(corpus.next_to_change(&mut dice), []);
        corpus.add(new(&[(0, 1), (1, 1)], 5));
        corpus.add(new(&[(0, 1)], 5));
        assert_eq!((corpus.len(), corpus.reached()), (1, 2));
        corpus.add(new(&[(0, 1)], 3));
        assert_eq!(corpus.len(), 2);
        corpus.add(new(&[(1, 1), (1, 2)], 4));
        assert_eq!(corpus.len(), 2);
        let sizes: Vec<_> = (0..9)
            .map(|_| corpus.next_to_change(&mut dice).len())
            .collect();
        assert!(sizes.contains(&3) && sizes.contains(&4) && !sizes.contains(&5));
        assert_eq!(corpus.known()[1].classes, 3);
        assert_eq!(corpus.known()[0].shortest, 3);
        // A place that the program does not have.
        corpus.add(new(&[(9, 1)], 1));
        assert_eq!(corpus.len(), 2);
    }

    #[test]
    fn a_file_reads_back_and_damage_leaves_nothing() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("lib").join("sorts");
        assert_eq!(load(&path), Vec::<Vec<_>>::new());
        let mut corpus = Corpus::new(4);
        corpus.add(new(&[(0, 1)], 2));
        corpus.add(new(&[(1, 1)], 0));
        let bytes = corpus.to_bytes();
        store(&path, &bytes).unwrap();
        let lists = load(&path);
        assert_eq!(lists.iter().map(Vec::len).collect::<Vec<_>>(), [0, 2]);
        assert!(HEADER.len() < bytes.len());
        for end in 0..bytes.len() {
            assert!(read(&bytes[..end]).is_none_or(|lists| lists.len() < 2));
        }
    }
}
