//! Find the call that takes a value over, and break the code around it.
//! For tests of `x = x.method(...)`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use finch_diagnostics::Span;
use finch_mir::{
    BlockId, LocalId, LocalKind, MirFunction, MirModule, MirType, Place, Rvalue, Statement,
    StatementKind, TerminatorKind,
};

pub fn closure_of<'a>(module: &'a mut MirModule, name: &str) -> &'a mut MirFunction {
    let mut functions = module.functions.iter_mut();
    functions
        .find(|f| f.symbol.starts_with(&format!("{name}$d")) && f.symbol.contains("$closure"))
        .expect("a closure")
}

/// The storage that gives up its value on a path that a run can take.
pub fn vacated(func: &MirFunction) -> Vec<Place> {
    let mut reached = vec![false; func.blocks.len()];
    let mut pending = vec![BlockId::ENTRY];
    let mut found = Vec::new();
    while let Some(at) = pending.pop() {
        if std::mem::replace(&mut reached[at.index()], true) {
            continue;
        }
        let block = func.block(at).unwrap();
        found.extend(block.statements.iter().filter_map(|stmt| match &stmt.kind {
            StatementKind::Vacated(place) => Some(place.clone()),
            _ => None,
        }));
        pending.extend(block.terminator.iter().flat_map(|t| t.kind.successors()));
    }
    found
}

/// The block with the first call after something was emptied.
pub fn handing(func: &mut MirFunction) -> BlockId {
    let vacates = |stmt: &Statement| matches!(stmt.kind, StatementKind::Vacated(_));
    let mut blocks = func.blocks.iter();
    let start = blocks.find(|block| block.statements.iter().any(vacates));
    let mut at = start.expect("storage that gives up its value").id;
    loop {
        match &func.blocks[at.index()].terminator.as_ref().unwrap().kind {
            TerminatorKind::Goto(next) => at = *next,
            TerminatorKind::Call { .. } => return at,
            other => panic!("no call that takes a value over: {other:?}"),
        }
    }
}

pub fn exits(func: &mut MirFunction, at: BlockId) -> (&mut BlockId, &mut Option<BlockId>) {
    match func.blocks[at.index()]
        .terminator
        .as_mut()
        .map(|t| &mut t.kind)
    {
        Some(TerminatorKind::Call { ok, cancel, .. }) => (ok, cancel),
        other => panic!("no call: {other:?}"),
    }
}

/// Look at `place` at the start of a block.
pub fn read(func: &mut MirFunction, at: BlockId, place: Place) {
    let mut decl = func.locals[1].clone();
    (decl.kind, decl.ty, decl.is_borrowed) = (LocalKind::Temp, MirType::Bool, false);
    let flag = LocalId::new(func.locals.len() as u32);
    func.locals.push(decl);
    let read = Statement::assign(Place::local(flag), Rvalue::IsUnique(place), Span::DUMMY);
    func.blocks[at.index()].statements.insert(0, read);
}
