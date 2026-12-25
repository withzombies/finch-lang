//! Which SQLite statements are certain to be short.
//!
//! SQLite translates a statement into a program, which `EXPLAIN` shows. A program
//! that never jumps back runs each instruction once at most. If each of them also
//! touches only a few pages, the statement ends soon, whatever the tables hold.
//!
//! One instruction can still take long: `Clear` empties a table, `Vacuum` copies a
//! database and `Function` calls anything. So the names below are those that are
//! known to be short. An unknown one, perhaps of a later SQLite, is not.

/// Instructions that go on with the next one. `Halt` ends the program.
const STRAIGHT: &[&str] = &[
    "Add",
    "AddImm",
    "Affinity",
    "Blob",
    "Cast",
    "Column",
    "Concat",
    "Copy",
    "DeferredSeek",
    "Delete",
    "Divide",
    "Explain",
    "FinishSeek",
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
    "Move",
    "Multiply",
    "NewRowid",
    "Noop",
    "Null",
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
    "SeekGE",
    "SeekGT",
    "SeekLE",
    "SeekLT",
    "SeekRowid",
];

/// For these, a second operand of 0 means that the statement fails instead.
const FAILS_AT_0: &[&str] = &["MustBeInt", "SeekRowid"];

/// One instruction with its first two operands.
pub(crate) struct Instruction {
    pub(crate) name: String,
    pub(crate) p1: i64,
    pub(crate) p2: i64,
}

/// Whether this program is certain to be short.
///
/// The first instruction, `Init`, jumps to the end of the program. There it takes
/// the locks and goes back to the second one. That is the only way back.
pub(crate) fn is_short(program: &[Instruction]) -> bool {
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
            // It begins a transaction if its first operand is 0, and else ends one.
            STRAIGHT.contains(&name)
                || (name == "AutoCommit" && step.p1 == 0)
                || (JUMPS.contains(&name) && forward && (at >= start || step.p2 < init.p2))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn short(program: &[(&str, i64, i64)]) -> bool {
        let step = |&(name, p1, p2): &(&str, i64, i64)| Instruction {
            name: name.to_owned(),
            p1,
            p2,
        };
        is_short(&program.iter().map(step).collect::<Vec<_>>())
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
}
