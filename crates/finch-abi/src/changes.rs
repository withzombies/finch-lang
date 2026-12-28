//! What a test program that holds changes of itself and its runner tell each
//! other. `finch mutate` makes such a program.

/// What the program should do about its changes. The runner writes it as text
/// into [`crate::symbols::TEST_CHANGE_ENV`]. A program without it uses no change
/// and says nothing about them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeRun {
    /// Use no change, and note what the test meets of each of the first `count`.
    Watch { count: u32 },
    /// Use the change `number`, and stop at a limit.
    Use { number: u32, most: Used },
}

/// What one process took.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Used {
    /// Rounds of all loops together. Up to [`ROUNDS_AT_ONCE`] of each thread are
    /// missing.
    pub rounds: u64,
    /// The most memory at one time, in bytes.
    pub memory: u64,
}

/// Each thread counts this many rounds alone, so that loops on all cores do not
/// meet at one number.
pub const ROUNDS_AT_ONCE: u32 = 1024;

/// What a test met at a change that was not in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ChangeNote {
    /// The test came to its place.
    Reached = 1,
    /// Other code would have run there.
    RunsOther = 2,
    /// The value there would have been another one.
    HasOtherValue = 4,
}

impl ChangeNote {
    pub const ALL: [Self; 3] = [Self::Reached, Self::RunsOther, Self::HasOtherValue];

    /// The note that compiled code passes to the runtime.
    pub fn from_code(code: i64) -> Option<Self> {
        Self::ALL.into_iter().find(|note| *note as i64 == code)
    }
}

impl ChangeRun {
    pub fn to_text(self) -> String {
        match self {
            Self::Watch { count } => format!("watch {count}"),
            Self::Use { number, most } => {
                format!("use {number} {} {}", most.rounds, most.memory)
            }
        }
    }

    pub fn read(text: &str) -> Option<Self> {
        let mut words = text.split(' ');
        let run = match words.next()? {
            "watch" => Self::Watch {
                count: words.next()?.parse().ok()?,
            },
            "use" => Self::Use {
                number: words.next()?.parse().ok()?,
                most: Used {
                    rounds: words.next()?.parse().ok()?,
                    memory: words.next()?.parse().ok()?,
                },
            },
            _ => return None,
        };
        words.next().is_none().then_some(run)
    }
}

/// The text of a [`crate::test_case::RecordKind::Change`].
pub fn change_record(number: u32, note: ChangeNote) -> [u8; 5] {
    let [a, b, c, d] = number.to_le_bytes();
    [note as u8, a, b, c, d]
}

pub fn read_change_record(record: &[u8]) -> Option<(u32, ChangeNote)> {
    let &[note, a, b, c, d] = record else {
        return None;
    };
    let note = ChangeNote::from_code(i64::from(note))?;
    Some((u32::from_le_bytes([a, b, c, d]), note))
}

/// The text of a [`crate::test_case::RecordKind::Used`].
pub fn used_record(used: Used) -> [u8; 16] {
    let mut record = [0; 16];
    let (rounds, memory) = record.split_at_mut(8);
    rounds.copy_from_slice(&used.rounds.to_le_bytes());
    memory.copy_from_slice(&used.memory.to_le_bytes());
    record
}

pub fn read_used_record(record: &[u8]) -> Option<Used> {
    let (rounds, memory) = record.split_first_chunk()?;
    Some(Used {
        rounds: u64::from_le_bytes(*rounds),
        memory: u64::from_le_bytes(memory.try_into().ok()?),
    })
}

#[test]
fn everything_reads_back() {
    let most = Used {
        rounds: u64::MAX,
        memory: 7,
    };
    for run in [
        ChangeRun::Watch { count: 0 },
        ChangeRun::Use { number: 3, most },
    ] {
        assert_eq!(ChangeRun::read(&run.to_text()), Some(run));
    }
    for damaged in ["", "watch", "watch x", "watch 1 2", "use 1 2", "off"] {
        assert_eq!(ChangeRun::read(damaged), None, "{damaged}");
    }
    for note in ChangeNote::ALL {
        let record = change_record(70_000, note);
        assert_eq!(read_change_record(&record), Some((70_000, note)));
        assert_eq!(read_change_record(&record[1..]), None);
    }
    assert_eq!(read_used_record(&used_record(most)), Some(most));
    assert_eq!(read_used_record(&[0; 15]), None);
}
