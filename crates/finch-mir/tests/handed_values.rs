//! `x = x.method(...)` hands the value of `x` to the method.
//!
//! The first test looks at what gives up its value. The others break one rule
//! in the finished MIR. Each fault would show an empty value to the program,
//! or leave one in a mutex, so the verifier has to refuse it.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod programs;

use finch_diagnostics::Span;
use finch_mir::{
    BlockId, Borrow, LocalKind, MirFunction, MirModule, MirType, Place, Rvalue, Statement,
    StatementKind, Terminator, TerminatorKind, format_module, verify_module,
};
use programs::{function, part, refused};

const PROGRAM: &str = "
import tasks
struct Bag { let items: [Int]; let tag: Int = 0 }
impl Bag {
    func adding(_ n: Int) -> Bag {
        let items = self.items.appending(n)
        return self.copy(items: items)
    }
    func waiting(_ n: Int) -> Bag { tasks.yieldNow(); return self.adding(n) }
    func with(_ make: () -> Int) -> Bag { self.adding(make()) }
}
impl Addable for Bag {
    func adding(_ other: Bag) -> Bag { self.adding(other.tag) }
}
func plus(_ more: Bag) -> [Bag] {
    var row = [Bag(items: [1])]
    row[0] = row[0] + more
    return row
}
func plusAssign(_ more: Bag) -> [Bag] {
    var row = [Bag(items: [1])]
    row[0] += more
    return row
}
func twice() -> Bag {
    var x = Bag(items: [1])
    x += x
    return x
}
func lockedPlus(_ m: Mutex<Bag>, _ more: Bag) { m.withLock { x in (x + more, ()) } }
func mapped() -> [[Int]?] {
    var row: [[Int]?] = [.some([1])]
    row[0] = row[0].map { list in list.appending(2) }
    return row
}
func lockedMap(_ m: Mutex<[Int]?>) {
    m.withLock { x in (x.map { list in list.appending(2) }, ()) }
}
func whole() -> Bag {
    var x = Bag(items: [1])
    x = x.adding(x.tag)
    return x
}
func once() -> Bag {
    var x = Bag(items: [1])
    x = x.adding(1)
    return x
}
func element() -> [Bag] {
    var row = [Bag(items: [1])]
    row[0] = row[0].adding(1)
    return row
}
func boxed() -> Bag {
    var x = Bag(items: [1])
    let change = { x = x.adding(x.tag) }
    change()
    return x
}
func locked(_ m: Mutex<Bag>) { m.withLock { x in (x.adding(1), ()) } }
func waits(_ m: Mutex<Bag>) { m.withLock { x in (x.waiting(1), ()) } }
func unknown(_ m: Mutex<Bag>, _ make: () -> Int) { m.withLock { x in (x.with(make), ()) } }
func reads(_ m: Mutex<Bag>) -> Int { m.withLock { x in (x.adding(1), x.items.count) } }
func main() {
    let m = Mutex(whole())
    locked(m)
    waits(m)
    unknown(m) { 2 }
    let last = once() + twice()
    lockedPlus(m, last)
    let slot: [Int]? = .some([1])
    lockedMap(Mutex(slot))
    print(plus(last).count + plusAssign(last).count + mapped().count)
    print(element().count + last.tag + reads(m) + boxed().tag)
}
";

fn program() -> MirModule {
    programs::lower(PROGRAM, Borrow::All)
}

fn closure_of<'a>(module: &'a mut MirModule, name: &str) -> &'a mut MirFunction {
    let mut functions = module.functions.iter_mut();
    functions
        .find(|f| f.symbol.starts_with(&format!("{name}$d")) && f.symbol.contains("$closure"))
        .expect("a closure")
}

/// The storage that gives up its value on a path that a run can take.
fn vacated(func: &MirFunction) -> Vec<Place> {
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

/// The block that empties something and then calls a method.
fn handing(func: &mut MirFunction) -> BlockId {
    let vacates = |stmt: &Statement| matches!(stmt.kind, StatementKind::Vacated(_));
    let mut blocks = func.blocks.iter();
    let found = blocks.find(|block| {
        block.statements.iter().any(vacates)
            && matches!(
                block.terminator.as_ref().map(|t| &t.kind),
                Some(TerminatorKind::Call { .. })
            )
    });
    found.expect("a call that takes a value over").id
}

fn exits(func: &mut MirFunction, at: BlockId) -> (&mut BlockId, &mut Option<BlockId>) {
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
fn read(func: &mut MirFunction, at: BlockId, place: Place) {
    let mut decl = func.locals[1].clone();
    (decl.kind, decl.ty, decl.is_borrowed) = (LocalKind::Temp, MirType::Bool, false);
    let flag = finch_mir::LocalId::new(func.locals.len() as u32);
    func.locals.push(decl);
    let read = Statement::assign(Place::local(flag), Rvalue::IsUnique(place), Span::DUMMY);
    func.blocks[at.index()].statements.insert(0, read);
}

#[test]
fn a_call_takes_over_what_nobody_else_can_see() {
    let mut module = program();
    let whole = vacated(function(&mut module, "whole"));
    assert_eq!(whole.len(), 1);
    assert!(whole[0].is_local());
    let element = vacated(function(&mut module, "element"));
    assert_eq!(element.len(), 1);
    assert!(element[0].is_local());
    // The last use of the variable already moves its value.
    assert_eq!(vacated(function(&mut module, "once")), []);
    // A captured variable is in an object that others can hold.
    assert_eq!(vacated(closure_of(&mut module, "boxed")), []);

    let mutex = part(2, &[]).class_field(0);
    assert_eq!(
        vacated(closure_of(&mut module, "locked")),
        [mutex, part(1, &[])]
    );
    // A cancellation could leave the mutex empty.
    assert_eq!(vacated(closure_of(&mut module, "waits")), []);
    assert_eq!(vacated(closure_of(&mut module, "unknown")), []);
    // The reply needs the old value.
    assert_eq!(vacated(closure_of(&mut module, "reads")), []);
}

#[test]
fn an_operator_and_the_closure_of_map_take_over_too() {
    let mut module = program();
    for name in ["plus", "plusAssign", "twice", "mapped"] {
        let found = vacated(function(&mut module, name));
        assert_eq!(found.len(), 1, "{name}");
        assert!(found[0].is_local(), "{name}");
    }
    let mutex = part(2, &[]).class_field(0);
    assert_eq!(
        vacated(closure_of(&mut module, "lockedPlus")),
        [mutex, part(1, &[])]
    );
    // Nothing tells whether the closure comes back.
    assert_eq!(vacated(closure_of(&mut module, "lockedMap")), []);
}

#[test]
fn a_read_after_the_call_is_noticed() {
    for name in ["whole", "element", "plus", "plusAssign"] {
        refused(program(), "is read after", |module| {
            let func = function(module, name);
            let at = handing(func);
            let place = vacated(func).remove(0);
            let next = *exits(func, at).0;
            read(func, next, place);
        });
    }
}

#[test]
fn a_read_after_a_cancelled_call_is_noticed() {
    for name in ["whole", "element"] {
        refused(program(), "is read after", |module| {
            let func = function(module, name);
            let at = handing(func);
            let place = vacated(func).remove(0);
            let exit = exits(func, at).1.expect("a way out for a cancellation");
            read(func, exit, place);
        });
    }
}

#[test]
fn an_element_that_is_written_too_early_is_noticed() {
    refused(program(), "is read after", |module| {
        for block in &mut function(module, "element").blocks {
            let fills = |stmt: &Statement| matches!(stmt.kind, StatementKind::Filled(_));
            block.statements.retain(|stmt| !fills(stmt));
        }
    });
}

#[test]
fn a_mutex_that_a_cancellation_leaves_empty_is_noticed() {
    refused(program(), "if a cancellation stops this call", |module| {
        for block in &mut closure_of(module, "locked").blocks {
            let holds = |stmt: &Statement| matches!(stmt.kind, StatementKind::SetKeyCallback(_));
            block.statements.retain(|stmt| !holds(stmt));
        }
    });
    refused(program(), "if the function leaves here", |module| {
        let func = closure_of(module, "locked");
        let leaves = func.add_block();
        let end = Terminator::new(TerminatorKind::PropagateCancel, Span::DUMMY);
        func.blocks[leaves.index()].terminator = Some(end);
        let at = handing(func);
        *exits(func, at).1 = Some(leaves);
    });
}

#[test]
fn a_field_of_an_object_cannot_give_up_its_value() {
    let mut module = program();
    let func = closure_of(&mut module, "boxed");
    let field = part(1, &[]).class_field(0);
    let vacates = Statement::new(StatementKind::Vacated(field), Span::DUMMY);
    func.blocks[0].statements.insert(0, vacates);
    let errors = verify_module(&module).expect_err("only a mutex is locked");
    assert!(
        errors
            .iter()
            .any(|e| e.message.contains("cannot give up its value to a call")),
        "{errors:?}\n{}",
        format_module(&module)
    );
}
