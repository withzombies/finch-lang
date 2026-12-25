//! Which SQLite statements are certain to be short.
//!
//! SQLite translates a statement into a program, which `EXPLAIN` shows. A program
//! that never jumps back runs each instruction once at most. If each of them also
//! touches only a few pages, the statement ends soon, whatever the tables hold.
//!
//! One instruction can still take long: `Clear` empties a table and `Vacuum` copies
//! a database. So the names below are those that are known to be short. An unknown
//! one, perhaps of a later SQLite, is not.
//!
//! Two loops are short as well. `RETURNING` reads a table that the statement has just
//! filled with a row or two, and `AUTOINCREMENT` reads `sqlite_sequence`, which has
//! one row for each table of that kind.

/// Instructions that go on with the next one. `Halt` ends the program.
const STRAIGHT: &[&str] = &[
    "Add",
    "AddImm",
    "Affinity",
    "Blob",
    "Cast",
    "CollSeq",
    "Column",
    "Concat",
    "Copy",
    "DeferredSeek",
    "Delete",
    "Divide",
    "Explain",
    "FinishSeek",
    "FkCheck",
    "FkCounter",
    "Halt",
    "HaltIfNull",
    "IdxDelete",
    "IdxInsert",
    "IdxRowid",
    "Insert",
    "Int64",
    "IntCopy",
    "Integer",
    "MakeRecord",
    "MemMax",
    "Move",
    "Multiply",
    "NewRowid",
    "Noop",
    "Null",
    "OpenEphemeral",
    "OpenRead",
    "OpenWrite",
    "Real",
    "RealAffinity",
    "ReleaseReg",
    "Remainder",
    "ResetCount",
    "ResultRow",
    "Rowid",
    "SCopy",
    "SoftNull",
    "String",
    "String8",
    "Subtract",
    "TableLock",
    "Transaction",
    "TypeCheck",
    "Variable",
    "Close",
];

/// Instructions that can go on at their second operand instead.
const JUMPS: &[&str] = &[
    "Eq",
    "FkIfZero",
    "Found",
    "Ge",
    "Goto",
    "Gt",
    "IdxGE",
    "IdxGT",
    "IdxLE",
    "IdxLT",
    "If",
    "IfNot",
    "IfNullRow",
    "IsNull",
    "Le",
    "Lt",
    "MustBeInt",
    "Ne",
    "NoConflict",
    "NotExists",
    "NotFound",
    "NotNull",
    "Once",
    "Rewind",
    "SeekGE",
    "SeekGT",
    "SeekLE",
    "SeekLT",
    "SeekRowid",
];

/// For these, a second operand of 0 means that the statement fails instead.
const FAILS_AT_0: &[&str] = &["MustBeInt", "SeekRowid"];

/// Functions of SQLite that take no longer than reading their arguments. Others make
/// a long text from a number, or compare a text with a pattern.
const FUNCTIONS: &[&str] = &[
    "abs",
    "changes",
    "coalesce",
    "date",
    "datetime",
    "hex",
    "ifnull",
    "julianday",
    "last_insert_rowid",
    "length",
    "lower",
    "ltrim",
    "max",
    "min",
    "nullif",
    "octet_length",
    "random",
    "round",
    "rtrim",
    "sign",
    "strftime",
    "substr",
    "substring",
    "time",
    "trim",
    "typeof",
    "unixepoch",
    "upper",
];

/// One instruction with its operands.
#[derive(Clone)]
pub(crate) struct Instruction {
    pub(crate) name: String,
    pub(crate) p1: i64,
    pub(crate) p2: i64,
    pub(crate) p3: i64,
    /// The function with the number of its arguments, such as `max(-3)`.
    pub(crate) p4: String,
}

impl Instruction {
    /// The first address of the loop that ends here at `at`.
    fn back(&self, at: usize) -> Option<usize> {
        let to = usize::try_from(self.p2).ok().filter(|to| *to <= at)?;
        (self.name == "Next").then_some(to)
    }
}

/// Whether this program is certain to be short. `sequence` is the first page of
/// the table `sqlite_sequence`, if there is one.
///
/// The first instruction, `Init`, jumps to the end of the program. There it takes
/// the locks and goes back to the second one. Apart from short loops, that is the
/// only way back.
pub(crate) fn is_short(program: &[Instruction], sequence: Option<i64>) -> bool {
    let Some((init, rest)) = program.split_first() else {
        return false;
    };
    let Ok(start) = usize::try_from(init.p2) else {
        return false;
    };
    let ends = start.checked_sub(1).and_then(|last| program.get(last));
    init.name == "Init"
        && ends.is_some_and(|last| last.name == "Halt")
        && rest.iter().zip(1_usize..).all(|(step, at)| {
            let name = step.name.as_str();
            let forward = usize::try_from(step.p2).is_ok_and(|to| to > at);
            if name == "Goto" && step.p2 == 1 {
                return at >= start && at == rest.len();
            }
            if step.p2 == 0 && FAILS_AT_0.contains(&name) {
                return true;
            }
            if let Some(first) = step.back(at) {
                return is_short_loop(program, first, at, sequence);
            }
            if name == "Function" || name == "PureFunc" {
                let function = step.p4.split('(').next().unwrap_or_default();
                return FUNCTIONS.contains(&function);
            }
            // It begins a transaction if its first operand is 0, and else ends one.
            STRAIGHT.contains(&name)
                || (name == "AutoCommit" && step.p1 == 0)
                || (JUMPS.contains(&name) && forward && (at >= start || step.p2 < init.p2))
        })
}

/// Whether the loop from `first` to the `Next` at `at` goes over a few rows only.
fn is_short_loop(program: &[Instruction], first: usize, at: usize, sequence: Option<i64>) -> bool {
    let Some(cursor) = program.get(at).map(|next| next.p1) else {
        return false;
    };
    let steps = || program.iter().zip(0_usize..);
    let loops = || steps().filter_map(|(step, end)| Some((step.back(end)?, end)));
    // A loop in a loop could multiply the rows.
    if loops().any(|(other, end)| end != at && other <= at && first <= end) {
        return false;
    }
    let opened: Vec<_> = steps()
        .filter(|(step, _)| step.p1 == cursor && step.name.starts_with("Open"))
        .collect();
    if opened.is_empty() {
        return false;
    }
    if opened.iter().all(|(step, _)| step.name == "OpenEphemeral") {
        // Each instruction outside of a loop adds one row at most.
        return steps()
            .filter(|(step, _)| step.p1 == cursor && step.name.ends_with("Insert"))
            .all(|(_, row)| !loops().any(|(from, to)| (from..=to).contains(&row)));
    }
    // The program uses the number of this cursor for one table after the other.
    opened
        .iter()
        .rfind(|(_, open)| *open < first)
        .is_some_and(|(step, _)| step.p3 == 0 && Some(step.p2) == sequence)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn short(program: &[(&str, i64, i64)]) -> bool {
        is_short(&program.iter().map(step).collect::<Vec<_>>(), Some(4))
    }

    fn step(&(name, p1, p2): &(&str, i64, i64)) -> Instruction {
        Instruction {
            name: name.to_owned(),
            p1,
            p2,
            p3: 0,
            p4: String::new(),
        }
    }

    #[test]
    fn a_program_that_can_run_an_instruction_twice_is_not_short() {
        let end = [("Halt", 0, 0), ("Transaction", 0, 1), ("Goto", 0, 1)];
        let with = |body: &[(&'static str, i64, i64)]| {
            let init = ("Init", 0, body.len() as i64 + 2);
            short(&[&[init], body, &end].concat())
        };
        assert!(with(&[("NotExists", 0, 3), ("Insert", 0, 9)]));
        // Back, to itself, and over the end of the program to its last jump.
        for to in [0, 1, 2, 4, 5] {
            let ok = to == 3;
            assert_eq!(with(&[("Null", 0, 0), ("Eq", 0, to)]), ok, "{to}");
        }
        assert!(!with(&[("Goto", 0, 1)]));
        assert!(with(&[("SeekRowid", 0, 0)]) && !with(&[("NotExists", 0, 0)]));
        assert!(!with(&[("Next", 0, 1)]));
        assert!(!with(&[("Clear", 0, 0)]));
        assert!(!with(&[("SomethingNew", 0, 0)]));
        assert!(with(&[("AutoCommit", 0, 0)]) && !with(&[("AutoCommit", 1, 0)]));
        assert!(!short(&[]) && !short(&[("Init", 0, 0)]) && !short(&[("Init", 0, -1)]));
        // Nothing may run into the end from above.
        assert!(!short(&[("Init", 0, 2), ("Null", 0, 0), ("Goto", 0, 1)]));
    }

    #[test]
    fn a_loop_is_short_if_it_reads_a_few_rows() {
        let with = |body: &[(&'static str, i64, i64)], tail: (&'static str, i64, i64)| {
            let init = ("Init", 0, body.len() as i64 + 2);
            let end = [("Halt", 0, 0), tail, ("Goto", 0, 1)];
            short(&[&[init], body, &end].concat())
        };
        let own = ("OpenEphemeral", 3, 1);
        let read = [("Rewind", 3, 5), ("Column", 3, 0), ("Next", 3, 3)];
        assert!(with(&[&[("Insert", 3, 1)], &read[..]].concat(), own));
        // The rows of a table are without number, and so are those from a loop.
        assert!(!with(
            &[&[("Insert", 3, 1)], &read[..]].concat(),
            ("OpenRead", 3, 7)
        ));
        assert!(!with(
            &[&[("Insert", 3, 1)], &read[..]].concat(),
            ("Noop", 0, 0)
        ));
        assert!(!with(
            &[("Rewind", 3, 4), ("Insert", 3, 1), ("Next", 3, 2)],
            own
        ));
        // One loop in another, on the same few rows.
        assert!(!with(
            &[
                ("Rewind", 3, 6),
                ("Rewind", 3, 5),
                ("Column", 3, 0),
                ("Next", 3, 3),
                ("Next", 3, 2)
            ],
            own
        ));
        // Page 4 belongs to `sqlite_sequence`. The cursor had another table before.
        let sequence = |page| {
            [
                ("OpenWrite", 0, 9),
                ("OpenRead", 0, page),
                ("Column", 0, 0),
                ("Next", 0, 3),
            ]
        };
        assert!(with(&sequence(4), ("Noop", 0, 0)));
        assert!(!with(&sequence(9), ("Noop", 0, 0)));
        let main = sequence(4).iter().map(step).collect::<Vec<_>>();
        let mut other = [
            &[step(&("Init", 0, 6))],
            &main[..],
            &[step(&("Halt", 0, 0)), step(&("Goto", 0, 1))],
        ]
        .concat();
        assert!(is_short(&other, Some(4)) && !is_short(&other, None));
        // The same page of an attached database.
        other[2].p3 = 2;
        assert!(!is_short(&other, Some(4)));
    }
}
