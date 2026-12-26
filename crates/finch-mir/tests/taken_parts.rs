//! The last read of a field moves its collection out of the local.
//!
//! The first tests look at which reads do. The others break one rule in the
//! finished MIR of a program that is right. Each fault would lose data without
//! a message, so the verifier has to refuse it.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use finch_diagnostics::Span;
use finch_mir::{
    Borrow, LocalId, LocalKind, LowerOptions, MirFunction, MirModule, MirType, Operand, Place,
    Rvalue, Statement, StatementKind, TerminatorKind, VerifyError, VerifyErrorKind, format_module,
    lower_typed_package, verify_module,
};
use finch_sema::check_source;

const TYPES: &str = "
struct Bag { let items: [Int]; let names: [String] = []; let tag: Int = 0 }
struct Room { let bag: Bag; let title: String = \"\" }
func checked(_ n: Int) -> Result<Int, String> { if n < 0 { .err(\"negative\") } else { .ok(n) } }
";

fn lower(body: &str, borrow: Borrow) -> MirModule {
    // Only code that runs is compiled, so call each function.
    let calls = body.lines().filter_map(|line| {
        let (name, rest) = line.strip_prefix("func ")?.split_once('(')?;
        let args = match rest.split_once(") ->")?.0 {
            "_ bag: Bag" | "_ start: Bag" => "Bag(items: [1])",
            "_ bag: Bag, _ n: Int" => "Bag(items: [1]), 1",
            "_ room: Room" => "Room(bag: Bag(items: [1]))",
            "_ page: Page" => "Page(tokens: [], lines: [])",
            other => panic!("no arguments for `{other}`"),
        };
        Some(format!("    _ = {name}({args})\n"))
    });
    let calls: String = calls.collect();
    let source = format!("{TYPES}{body}\nfunc main() {{\n{calls}}}\n");
    let checked = check_source("test.finch", &source);
    assert!(checked.is_ok(), "{:?}", checked.diagnostics.diagnostics());
    let options = LowerOptions {
        borrow,
        ..LowerOptions::default()
    };
    lower_typed_package(&checked.package, &options)
        .unwrap_or_else(|bag| panic!("{:?}", bag.diagnostics()))
        .into_module()
}

fn function<'a>(module: &'a mut MirModule, name: &str) -> &'a mut MirFunction {
    let text = format_module(module);
    let wanted = format!("{name}$d");
    let mut functions = module.functions.iter_mut();
    functions
        .find(|f| f.symbol == name || f.symbol.starts_with(&wanted))
        .unwrap_or_else(|| panic!("no `{name}` in\n{text}"))
}

/// The parts that `name` takes, in source order.
fn taken(body: &str, name: &str) -> Vec<Place> {
    let mut module = lower(body, Borrow::All);
    let blocks = &function(&mut module, name).blocks;
    let statements = blocks.iter().flat_map(|block| &block.statements);
    statements
        .filter_map(|stmt| match &stmt.kind {
            StatementKind::Assign {
                value: Rvalue::Take(from),
                ..
            } => Some(from.clone()),
            _ => None,
        })
        .collect()
}

fn part(local: u32, fields: &[usize]) -> Place {
    let place = Place::local(LocalId::new(local));
    fields.iter().fold(place, |place, &i| place.field(i))
}

/// Take `part` at its first read, although the program reads it again. The
/// compiler must have copied it there.
fn take_early(func: &mut MirFunction, part: &Place) {
    func.locals[part.local.index()].is_borrowed = false;
    for block in &mut func.blocks {
        let found = block.statements.iter().position(|stmt| {
            matches!(&stmt.kind, StatementKind::Assign { value, .. }
                if matches!(value, Rvalue::Take(from) | Rvalue::Use(Operand::Copy(from)) if from == part))
        });
        let Some(at) = found else { continue };
        if let StatementKind::Assign { dest, value } = &mut block.statements[at].kind {
            assert_eq!(*value, Rvalue::Use(Operand::Copy(part.clone())));
            *value = Rvalue::Take(part.clone());
            let to = dest.local;
            func.locals[to.index()].is_borrowed = false;
        }
        block
            .statements
            .retain(|stmt| !matches!(&stmt.kind, StatementKind::RcInc(place) if place == part));
        return;
    }
    panic!("nothing reads {part:?}");
}

fn refused(body: &str, name: &str, change: impl FnOnce(&mut MirFunction)) {
    let mut module = lower(body, Borrow::All);
    verify_module(&module).expect("the unchanged program is accepted");
    change(function(&mut module, name));
    let errors = verify_module(&module).expect_err("the broken program has to be refused");
    let read = |e: &VerifyError| matches!(e.kind, VerifyErrorKind::ReadAfterTake { .. });
    let found = errors.iter().find(|e| read(e));
    assert!(
        found.is_some_and(|e| {
            e.kind.code() == "MIR018" && e.message.contains("was taken out of it")
        }),
        "{:#?}\n{}",
        errors.iter().map(ToString::to_string).collect::<Vec<_>>(),
        format_module(&module)
    );
}

/// The program keeps the value because of a later read. A compiler that
/// overlooks this read is refused.
fn kept(body: &str, name: &str, from: &Place) {
    refused(body, name, |func| take_early(func, from));
}

#[test]
fn a_field_is_taken_at_its_last_read() {
    let body = "
func one(_ bag: Bag) -> Bag {
    let items = bag.items.appending(1)
    return bag.copy(items: items)
}
func inner(_ room: Room) -> Room {
    var items = room.bag.items
    for i in 0..<3 { items = items.appending(i) }
    return room.copy(bag: room.bag.copy(items: items))
}
func branches(_ bag: Bag) -> Bag {
    if bag.tag == 0 { return bag.copy(names: bag.names.appending(\"a\")) }
    let items = bag.items.appending(1)
    return Bag(items: items, names: bag.names)
}";
    assert!(taken(body, "one").contains(&part(1, &[0])));
    assert!(taken(body, "inner").contains(&part(1, &[0, 0])));
    let all = taken(body, "branches");
    assert!(all.contains(&part(1, &[0])) && all.contains(&part(1, &[1])));
}

#[test]
fn a_value_that_is_only_read_stays_with_the_caller() {
    let body = "
func count(_ bag: Bag) -> Int {
    let items = bag.items
    return items.count + bag.names.count
}
func total(_ bag: Bag) -> Int {
    var sum = 0
    for i in bag.items { sum += i }
    return sum
}";
    for name in ["count", "total"] {
        assert_eq!(taken(body, name), []);
        let mut module = lower(body, Borrow::All);
        assert!(function(&mut module, name).locals[1].is_borrowed);
    }
}

#[test]
fn nothing_is_taken_without_borrowing() {
    let body = "
func one(_ bag: Bag) -> Bag {
    let items = bag.items.appending(1)
    return bag.copy(items: items)
}";
    let mut module = lower(body, Borrow::Off);
    let blocks = &function(&mut module, "one").blocks;
    let mut statements = blocks.iter().flat_map(|block| &block.statements);
    assert!(!statements.any(|stmt| matches!(
        stmt.kind,
        StatementKind::Assign {
            value: Rvalue::Take(_),
            ..
        }
    )));
}

#[test]
fn an_object_whose_end_can_be_seen_stays_in_its_value() {
    let body = "
let gone = Atomic(0)
class Token { let id: Int }
impl Drop for Token { func drop() { _ = gone.add(1) } }
struct Page { let tokens: [Token]; let lines: [Int] }
func first(_ page: Page) -> Page {
    let tokens = page.tokens.removingFirst()
    let lines = page.lines.appending(1)
    return Page(tokens: tokens, lines: lines)
}";
    let all = taken(body, "first");
    assert!(all.contains(&part(1, &[1])) && !all.contains(&part(1, &[0])));
}

#[test]
fn a_later_read_of_the_field_is_noticed() {
    let body = "
func late(_ bag: Bag) -> Bag {
    let items = bag.items.appending(1)
    let before = bag.items.count
    return bag.copy(items: items, tag: before)
}";
    kept(body, "late", &part(1, &[0]));
}

#[test]
fn a_later_read_of_a_value_around_the_field_is_noticed() {
    let body = "
func around(_ room: Room) -> (Room, [Int]) {
    let items = room.bag.items.appending(1)
    return (room.copy(title: \"b\"), items)
}
func whole(_ bag: Bag) -> (Bag, [Int]) {
    let items = bag.items.appending(1)
    return (bag, items)
}";
    kept(body, "around", &part(1, &[0, 0]));
    kept(body, "whole", &part(1, &[0]));
}

#[test]
fn a_later_read_through_another_name_is_noticed() {
    // The copy is made after the field was read. It has the same empty part.
    let body = "
func renamed(_ bag: Bag) -> (Int, [Int]) {
    let items = bag.items.appending(1)
    let other = bag
    return (other.items.count, items)
}";
    let from = part(1, &[0]);
    assert!(!taken(body, "renamed").contains(&from));
    let mut module = lower(body, Borrow::All);
    let func = function(&mut module, "renamed");
    take_early(func, &from);
    let errors = verify_module(&module).expect_err("the broken program has to be refused");
    assert!(
        errors
            .iter()
            .any(|e| matches!(e.kind, VerifyErrorKind::ReadAfterTake { .. })
                || matches!(e.kind, VerifyErrorKind::InvalidBorrow { .. })),
        "{errors:#?}"
    );
}

#[test]
fn a_read_on_the_path_of_an_error_is_noticed() {
    let body = "
func fails(_ bag: Bag, _ n: Int) -> Bag {
    let items = bag.items.appending(1)
    let found = match checked(n) {
        case .ok(v) => v
        case .err(_) => { return Bag(items: bag.items) }
    }
    return Bag(items: items, tag: found)
}";
    kept(body, "fails", &part(1, &[0]));
}

#[test]
fn a_read_in_the_next_round_of_a_loop_is_noticed() {
    let body = "
func rounds(_ bag: Bag) -> Bag {
    var tag = 0
    for i in 0..<3 {
        let items = bag.items.appending(i)
        tag += items.count
    }
    return Bag(items: [], tag: tag)
}";
    kept(body, "rounds", &part(1, &[0]));
}

#[test]
fn a_read_in_a_closure_is_noticed() {
    let body = "
func captured(_ bag: Bag) -> ([Int], () -> Int) {
    let items = bag.items.appending(1)
    return (items, { bag.items.count })
}";
    kept(body, "captured", &part(1, &[0]));
}

#[test]
fn a_read_after_a_cancelled_call_is_noticed() {
    let body = "
func gone(_ bag: Bag, _ n: Int) -> Result<Bag, String> {
    let items = bag.items.appending(1)
    let tag = checked(n)?
    return .ok(Bag(items: items, tag: tag))
}";
    assert!(taken(body, "gone").contains(&part(1, &[0])));
    refused(body, "gone", |func| {
        let mut calls =
            func.blocks
                .iter()
                .filter_map(|block| match &block.terminator.as_ref()?.kind {
                    TerminatorKind::Call { cancel, .. } => *cancel,
                    _ => None,
                });
        let exit = calls.next_back().expect("a call that can be cancelled");
        let flag = LocalId::new(func.locals.len() as u32);
        let mut decl = func.locals[1].clone();
        (decl.kind, decl.ty) = (LocalKind::Temp, MirType::Bool);
        func.locals.push(decl);
        let read = Rvalue::IsUnique(part(1, &[0]));
        let read = Statement::assign(Place::local(flag), read, Span::DUMMY);
        func.blocks[exit.index()].statements.insert(0, read);
    });
}

#[test]
fn a_new_value_fills_the_part_again() {
    // `x` is a variable, so the assignment comes after the read of its field.
    let body = "
func again(_ start: Bag) -> Bag {
    var x = start
    for i in 0..<3 {
        let items = x.items.appending(i)
        x = Bag(items: items, names: x.names)
    }
    return x
}";
    let module = lower(body, Borrow::All);
    verify_module(&module).expect("the new value is complete");
    assert!(!taken(body, "again").is_empty());
}

#[test]
fn a_new_value_for_one_part_does_not_fill_the_others() {
    let body = "
func one(_ room: Room) -> (Bag, Int) {
    let bag = room.bag
    return (Bag(items: bag.items.appending(1), names: bag.names), room.title.count)
}";
    let from = part(1, &[0]);
    refused(body, "one", |func| {
        if !func.blocks.iter().any(|block| {
            block.statements.iter().any(|stmt| {
                matches!(&stmt.kind, StatementKind::Assign { value: Rvalue::Take(p), .. } if *p == from)
            })
        }) {
            take_early(func, &from);
        }
        // Write the items back and then read the names, which are still gone.
        let last = func.blocks.len() - 1;
        let ends = func.blocks.iter().position(|block| {
            matches!(
                block.terminator.as_ref().map(|t| &t.kind),
                Some(TerminatorKind::Return)
            )
        });
        let block = &mut func.blocks[ends.unwrap_or(last)];
        let empty = Rvalue::Use(Operand::empty(MirType::array(MirType::i64())));
        let write = Statement::assign(from.clone().field(0), empty, Span::DUMMY);
        let unique = Rvalue::IsUnique(from.clone().field(1));
        let flag = func.locals.len() as u32;
        let mut decl = func.locals[1].clone();
        decl.kind = LocalKind::Temp;
        decl.ty = MirType::Bool;
        func.locals.push(decl);
        let read = Statement::assign(Place::local(LocalId::new(flag)), unique, Span::DUMMY);
        block.statements.splice(0..0, [write, read]);
    });
}

#[test]
fn only_a_part_that_the_local_owns_can_be_taken() {
    let body = "
func one(_ bag: Bag) -> Bag {
    let items = bag.items.appending(1)
    return bag.copy(items: items)
}
func count(_ bag: Bag) -> Int {
    let items = bag.items
    return items.count
}";
    let broken = |name: &str, change: &dyn Fn(&mut MirFunction)| {
        let mut module = lower(body, Borrow::All);
        change(function(&mut module, name));
        let errors = verify_module(&module).expect_err("the broken program has to be refused");
        assert!(
            errors.iter().any(|e| e.message.contains("cannot take")),
            "{errors:#?}"
        );
    };
    broken("count", &|func| {
        take_early(func, &part(1, &[0]));
        func.locals[1].is_borrowed = true;
    });
    let changed = |place: Place| {
        move |func: &mut MirFunction| {
            for stmt in func.blocks.iter_mut().flat_map(|b| &mut b.statements) {
                if let StatementKind::Assign {
                    value: Rvalue::Take(from),
                    ..
                } = &mut stmt.kind
                {
                    from.clone_from(&place);
                }
            }
        }
    };
    broken("one", &changed(part(1, &[])));
    broken("one", &changed(part(1, &[1])));
}
