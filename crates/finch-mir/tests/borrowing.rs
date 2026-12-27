//! Which arguments and variables are read without counting a reference.
//!
//! Each program is lowered with borrowing on and has to pass the verifier.
//! The refused cases then break one rule in the finished MIR.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use finch_abi::builtins::BuiltinId;
use finch_diagnostics::Span;
use finch_mir::{
    AggregateKind, Borrow, LocalDecl, LocalId, LocalKind, LowerOptions, MirCallee, MirConst,
    MirFunction, MirModule, MirType, Operand, Place, Rvalue, ScopeId, Statement, StatementKind,
    TerminatorKind, VerifyErrorKind, format_module, lower_typed_package, verify_module,
};
use finch_sema::check_source;

fn lower(source: &str) -> MirModule {
    lower_at(source, Borrow::All)
}

fn lower_at(source: &str, borrow: Borrow) -> MirModule {
    let checked = check_source("test.finch", source);
    assert!(checked.is_ok(), "{:?}", checked.diagnostics.diagnostics());
    let options = LowerOptions {
        borrow,
        ..LowerOptions::default()
    };
    lower_typed_package(&checked.package, &options)
        .unwrap_or_else(|bag| panic!("{:?}", bag.diagnostics()))
        .into_module()
}

fn index_of(module: &MirModule, name: &str) -> usize {
    module
        .functions
        .iter()
        .position(|f| {
            f.symbol
                .strip_prefix(name)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with("$d"))
                && !f.symbol.ends_with("$entry")
        })
        .unwrap_or_else(|| panic!("no `{name}` in\n{}", format_module(module)))
}

/// Which parameters of a function are lent to it.
fn lent(module: &MirModule, name: &str) -> Vec<bool> {
    let func = &module.functions[index_of(module, name)];
    func.params.iter().map(|&p| func.is_borrowed(p)).collect()
}

fn statements(func: &MirFunction) -> impl Iterator<Item = &StatementKind> {
    func.blocks
        .iter()
        .flat_map(|block| &block.statements)
        .map(|stmt| &stmt.kind)
}

/// Places in a function that take or give back a reference.
fn counted(module: &MirModule, name: &str) -> usize {
    statements(&module.functions[index_of(module, name)])
        .filter(|stmt| matches!(stmt, StatementKind::RcInc(_) | StatementKind::RcDec { .. }))
        .count()
}

/// Break the finished MIR of `name` and expect the verifier to notice.
fn refused(source: &str, name: &str, reason: &str, change: impl FnOnce(&mut MirFunction)) {
    let mut module = lower(source);
    verify_module(&module).expect("the unchanged program is accepted");
    let index = index_of(&module, name);
    change(&mut module.functions[index]);
    expect(&module, reason);
}

fn expect(module: &MirModule, reason: &str) {
    let errors = verify_module(module).expect_err("the broken program has to be refused");
    assert!(
        errors
            .iter()
            .any(|e| matches!(e.kind, VerifyErrorKind::InvalidBorrow { .. })
                && e.kind.code() == "MIR017"
                && e.message.contains(reason)),
        "expected `{reason}` in {errors:#?}"
    );
}

fn first() -> LocalId {
    LocalId::new(1)
}

fn push(func: &mut MirFunction, at: usize, kind: StatementKind) {
    let stmt = Statement {
        kind,
        ..Statement::rc_inc(Place::local(first()), Span::DUMMY)
    };
    func.blocks[0].statements.insert(at, stmt);
}

fn release(local: LocalId) -> StatementKind {
    Statement::rc_dec(Place::local(local), false, Span::DUMMY).kind
}

/// Position of the first statement that reads a value into a borrower.
fn first_borrow(func: &MirFunction) -> (usize, usize, LocalId) {
    for (b, block) in func.blocks.iter().enumerate() {
        for (s, stmt) in block.statements.iter().enumerate() {
            if let StatementKind::Assign { dest, .. } = &stmt.kind
                && let Some(local) = dest.whole()
                && func.is_borrowed(local)
            {
                return (b, s, local);
            }
        }
    }
    panic!("{} borrows nothing", func.symbol);
}

fn call(func: &mut MirFunction, wanted: impl Fn(&MirCallee) -> bool) -> &mut Vec<Operand> {
    func.blocks
        .iter_mut()
        .find_map(
            |block| match block.terminator.as_mut().map(|t| &mut t.kind) {
                Some(TerminatorKind::Call { callee, args, .. }) if wanted(callee) => Some(args),
                _ => None,
            },
        )
        .expect("a call")
}

fn direct(callee: &MirCallee) -> bool {
    matches!(callee, MirCallee::Direct(_))
}

const RECORDS: &str = r#"
class Inner { let tags: [String] }
class Settings { let name: String; let inner: Inner }
class Holder { var settings: Settings }
func length(_ settings: Settings) -> Int { settings.name.utf8.count }
func twice(_ settings: Settings) -> Int { length(settings) + length(settings) }
func tags(_ settings: Settings) -> Int {
    let inner = settings.inner
    let tags = inner.tags
    return tags.count + inner.tags.count
}
func replaced(_ holder: Holder) -> Int { length(holder.settings) }
func local(_ name: String) -> Int {
    let settings = Settings(name: name, inner: Inner(tags: []))
    return twice(settings) + tags(settings)
}
func main() {
    let settings = Settings(name: "birds", inner: Inner(tags: ["a"]))
    print(twice(settings) + tags(settings) + local("x"))
    print(replaced(Holder(settings: settings)))
}
"#;

#[test]
fn reading_an_argument_and_its_let_fields_counts_nothing() {
    let module = lower(RECORDS);
    for name in ["length", "twice", "tags"] {
        assert_eq!(lent(&module, name), [true], "{name}");
        assert_eq!(counted(&module, name), 0, "{}", format_module(&module));
    }
    // Another function could replace a `var` field during the call.
    assert_eq!(lent(&module, "replaced"), [true]);
    assert_eq!(
        counted(&module, "replaced"),
        3,
        "{}",
        format_module(&module)
    );
}

/// `if let x = cart.items` and the longer pattern look into the field and
/// claim only what they bind.
#[test]
fn a_condition_reads_a_stored_optional_in_place() {
    let module = lower(
        r#"
class Cart { var items: [Int]?  var pair: (String, [Int])? }
func short(_ cart: Cart) -> Int { if let x = cart.items { x.count } else { 0 } }
func long(_ cart: Cart) -> Int { if case .some(let x) = cart.items { x.count } else { 0 } }
func parts(_ cart: Cart) -> Int { if let (_, x) = cart.pair { x.count } else { 0 } }
func main() {
    let cart = Cart(items: .some([1]), pair: nil)
    print(short(cart) + long(cart) + parts(cart))
}
"#,
    );
    for name in ["short", "long", "parts"] {
        let shown = format_module(&module);
        assert_eq!(counted(&module, name), 2, "{name}\n{shown}");
    }
}

#[test]
fn a_function_owns_what_it_stores_returns_or_changes() {
    let module = lower(
        r#"
class Box { let names: [String] }
func stored(_ names: [String]) -> Box { Box(names: names) }
func returned(_ names: [String], _ other: [String]) -> [String] {
    if other.count > 2 { return other }
    return names
}
func appended(_ names: [String], _ name: String) -> [String] { names.appending(name) }
func through(_ names: [String]) -> [String] { appended(names, "x") }
func captured(_ names: [String]) -> () -> Int { { () in names.count } }
func called(_ names: [String], _ body: ([String]) -> Int) -> Int { body(names) }
func recursive(_ names: [String], _ n: Int) -> Int {
    if n == 0 { return names.count }
    return recursive(names, n - 1) + 1
}
func grows(_ names: [String], _ n: Int) -> Int {
    if n == 0 { return names.count }
    return grows(names.appending("x"), n - 1) + 1
}
func main() {
    let names = ["a"]
    print(stored(names).names.count + returned(names, names).count + through(names).count)
    print(captured(names)() + called(names) { all in all.count } + recursive(names, 3) + grows(names, 3))
}
"#,
    );
    for (name, expected) in [
        ("stored", vec![false]),
        ("returned", vec![false, false]),
        ("appended", vec![false, true]),
        ("through", vec![false]),
        ("captured", vec![false]),
        ("called", vec![false, true]),
        ("recursive", vec![true, false]),
        ("grows", vec![false, false]),
    ] {
        assert_eq!(
            lent(&module, name),
            expected,
            "{name}\n{}",
            format_module(&module)
        );
    }
}

#[test]
fn a_program_that_can_see_a_drop_sees_it_at_the_same_time() {
    let module = lower(
        r#"
let log = Atomic(0)
class Ticket { let n: Int }
impl Drop for Ticket { func drop() { _ = log.add(self.n) } }
func seen(_ ticket: Ticket) -> Int { ticket.n + log.read() }
func passed(_ ticket: Ticket) -> Int { seen(ticket) + log.read() }
func kept(_ a: Ticket, _ b: Ticket, _ c: String) -> Ticket { if b.n > c.utf8.count { print("b") }; return a }
func order(_ a: Ticket, _ b: Ticket) -> Ticket { if a.n > 5 { print("a") }; return b }
func inner(_ a: Ticket, _ b: Ticket) -> Int { if a.n > 5 { let same = a; return same.n }; return b.n }
func main() {
    print(inner(Ticket(n: 6), Ticket(n: 7)))
    print(seen(Ticket(n: 1)) + passed(Ticket(n: 2)))
    print(kept(Ticket(n: 3), Ticket(n: 4), "c").n + order(Ticket(n: 3), Ticket(n: 4)).n)
}
"#,
    );
    // The end of `seen` releases its ticket. The caller does so right after.
    assert_eq!(lent(&module, "seen"), [true]);
    // `passed` reads the log after the call that releases its ticket.
    assert_eq!(lent(&module, "passed"), [false]);
    // `kept` releases `b` before it gives up `a`. The text is not visible.
    assert_eq!(lent(&module, "kept"), [false, false, true]);
    assert_eq!(lent(&module, "order"), [true, false]);
    // `a` ends with the variable `same`, before `b`. No work follows there.
    assert_eq!(lent(&module, "inner"), [false, false]);

    // A weak reference shows it too. Nothing watches a `Leaf`.
    let module = lower(
        r#"
class Leaf { let n: Int }
class Node { let n: Int }
class Watch { weak var node: Node? }
func read(_ node: Node) -> Int { node.n }
func passed(_ node: Node, _ watch: Watch) -> Int { read(node) + (if watch.node == nil { 1 } else { 0 }) }
func leaf(_ leaf: Leaf) -> Int { leaf.n }
func through(_ value: Leaf) -> Int { leaf(value) + 1 }
func main() {
    let node = Node(n: 1)
    print(passed(node, Watch(node: .some(node))) + through(Leaf(n: 2)))
}
"#,
    );
    assert_eq!(lent(&module, "passed"), [false, true]);
    assert_eq!(lent(&module, "through"), [true]);
}

#[test]
fn trait_tables_and_closures_get_functions_that_own_their_arguments() {
    let source = r#"
class Named { let name: String }
trait Reader { func read(_ named: Named) -> Int }
struct A { let extra: Int }
struct B { let extra: Int }
impl Reader for A { func read(_ named: Named) -> Int { named.name.utf8.count + self.extra } }
impl Reader for B { func read(_ named: Named) -> Int { self.extra - named.name.utf8.count } }
func main() {
    let named = Named(name: "tree")
    let reader: any Reader = if named.name == "" { A(extra: 1) } else { B(extra: 2) }
    print(reader.read(named) + A(extra: 1).read(named))
    let look = { (named: Named) -> Int in named.name.utf8.count }
    print(look(named))
}
"#;
    let mut module = lower(source);
    let mut entries = 0;
    for &method in module
        .witness_tables
        .iter()
        .flat_map(|table| &table.methods)
    {
        let func = module.function(method).unwrap();
        assert!(!func.params.iter().any(|&p| func.is_borrowed(p)));
        entries += usize::from(func.symbol.ends_with("$entry"));
    }
    assert_eq!(entries, 1, "only `A.read` is also called by name");

    // Put the function that borrows back into the table.
    let entry = module
        .functions
        .iter()
        .find(|f| f.symbol.ends_with("$entry"))
        .unwrap();
    let method = entry.symbol.trim_end_matches("$entry");
    let borrows = module.functions.iter().find(|f| f.symbol == method);
    let (entry, borrows) = (entry.id, borrows.unwrap().id);
    for table in &mut module.witness_tables {
        for method in table.methods.iter_mut().filter(|id| **id == entry) {
            *method = borrows;
        }
    }
    expect(&module, "a call through a table or a closure hands it over");
}

#[test]
fn a_borrower_cannot_give_its_value_away() {
    refused(RECORDS, "length", "release of borrowed _1", |func| {
        push(func, 0, release(first()));
    });
    refused(
        RECORDS,
        "twice",
        "moves into a borrowed parameter",
        |func| {
            call(func, direct)[0] = Operand::move_local(first());
        },
    );
    refused(RECORDS, "tags", "move out of borrowed", |func| {
        let (b, s, local) = first_borrow(func);
        let ty = func.local_decl(local).unwrap().ty.clone();
        let owner = func.add_local(ty, LocalKind::Temp, false, None, Span::DUMMY, ScopeId::ROOT);
        let stmt = Statement::assign(
            Place::local(owner),
            Rvalue::Use(Operand::move_local(local)),
            Span::DUMMY,
        );
        func.blocks[b].statements.insert(s + 1, stmt);
    });
}

#[test]
fn storing_a_borrowed_value_needs_a_claim_of_its_own() {
    let source = r#"
class Named { let name: String }
class Pair { let a: Named; let b: Named }
func pair(_ named: Named, _ often: Bool) -> Pair? {
    if often { return .some(Pair(a: named, b: named)) }
    return nil
}
func either(_ named: Named) -> Int {
    let first = named
    let pair = Pair(a: first, b: first)
    return pair.a.name.utf8.count + first.name.utf8.count
}
func main() {
    let named = Named(name: "a")
    print(either(named))
    if let p = pair(named, true) { print(p.a.name) }
}
"#;
    refused(
        source,
        "either",
        "is kept without a claim of its own",
        |func| {
            for block in &mut func.blocks {
                let retain = |stmt: &Statement| matches!(stmt.kind, StatementKind::RcInc(_));
                if let Some(at) = block.statements.iter().position(retain) {
                    block.statements.remove(at);
                    return;
                }
            }
            panic!("no retain");
        },
    );
}

#[test]
fn a_holder_has_to_keep_its_value_for_as_long_as_it_is_read() {
    let source = r#"
class Named { let name: String }
func read(_ n: Int) -> Int {
    let named = Named(name: f"{n}")
    let name = named.name
    return name.utf8.count
}
func either(_ named: Named, _ n: Int) -> Int {
    var total = 0
    if n > 1 {
        let name = named.name
        total = name.utf8.count
    }
    return total
}
func main() { print(read(1) + either(Named(name: "a"), 2)) }
"#;
    let module = lower(source);
    let read = &module.functions[index_of(&module, "read")];
    assert!(read.locals.iter().any(|decl| decl.is_borrowed));

    refused(
        source,
        "read",
        "after its holder gave the value up",
        |func| {
            // Release the object and only then read its name.
            let (b, s, borrower) = first_borrow(func);
            let StatementKind::Assign { value, .. } = &func.blocks[b].statements[s].kind else {
                panic!("a borrow is an assignment")
            };
            let mut holder = None;
            value.for_each_place(|place| holder = Some(place.local));
            assert_ne!(holder, Some(borrower));
            let stmt = Statement::rc_dec(Place::local(holder.unwrap()), false, Span::DUMMY);
            func.blocks[b].statements.insert(s + 1, stmt);
        },
    );
}

#[test]
fn a_variable_is_replaced_only_after_the_last_read_of_its_old_value() {
    let source = r#"
class Named { let name: String }
func length(_ named: Named) -> Int { named.name.utf8.count }
func late(_ n: Int) -> Int {
    var current = Named(name: f"{n}")
    let old = current
    current = Named(name: "new")
    return length(old) + length(current)
}
func main() { print(late(1)) }
"#;
    let module = lower(source);
    let late = &module.functions[index_of(&module, "late")];
    let is_old = |decl: &LocalDecl| decl.name.as_deref() == Some("old");
    let old = LocalId::new(late.locals.iter().position(is_old).expect("a local `old`") as u32);
    assert!(
        !late.is_borrowed(old),
        "`old` has to own what `current` lets go"
    );

    // Borrow it all the same, and expect the verifier to notice.
    refused(
        source,
        "late",
        "after its holder gave the value up",
        |func| {
            func.locals[old.index()].is_borrowed = true;
            for block in &mut func.blocks {
                block.statements.retain(|stmt| match &stmt.kind {
                    StatementKind::RcInc(_) => false,
                    StatementKind::RcDec { place, .. } => place.local != old,
                    _ => true,
                });
            }
        },
    );
}

#[test]
fn an_element_is_borrowed_while_its_array_stays_the_same() {
    let source = r#"
class Leaf { let id: Int }
class Shelf { let fixed: [Leaf]
    var open: [Leaf] }
func id(_ items: [Leaf], _ at: Int) -> Int { items[at].id }
func each(_ items: [Leaf]) -> Int {
    var total = 0
    for item in items { total = total + item.id }
    return total
}
func fixed(_ shelf: Shelf) -> Int { shelf.fixed[0].id }
func open(_ shelf: Shelf) -> Int { shelf.open[0].id }
func replaced(_ first: String) -> Int {
    var items = [first, "b"]
    let old = items[0]
    items[0] = "new"
    return old.utf8.count + items.count
}
func grown(_ first: String) -> Int {
    var items = [first, "b"]
    let old = items[0]
    items = items.appending("c")
    return old.utf8.count + items.count
}
func kept(_ items: [String]) -> String { items[0] }
func main() {
    let leaves = [Leaf(id: 1)]
    let shelf = Shelf(fixed: leaves, open: leaves)
    print(id(leaves, 0) + each(leaves) + fixed(shelf) + open(shelf))
    print(f"{replaced("a")} {grown("a")} {kept(["a"])}")
}
"#;
    let module = lower(source);
    // An element of an array that can change, or that is kept, has a claim.
    assert_eq!(counted(&module, "id"), 0);
    assert_eq!(counted(&module, "each"), 0);
    assert_eq!(counted(&module, "fixed"), 0);
    for name in ["open", "replaced", "grown", "kept"] {
        assert!(counted(&module, name) > 0, "{name}");
    }

    // Borrow it all the same, and expect the verifier to notice.
    let old = |func: &MirFunction| {
        let at = func
            .locals
            .iter()
            .position(|decl| decl.name.as_deref() == Some("old"));
        LocalId::new(at.expect("a local `old`") as u32)
    };
    for name in ["replaced", "grown"] {
        refused(source, name, "after its holder gave the value up", |func| {
            let mut borrowers = vec![old(func)];
            // The element can pass through a temporary value.
            for stmt in statements(func) {
                if let StatementKind::Assign { dest, value } = stmt
                    && dest.whole() == Some(borrowers[0])
                    && let Rvalue::Use(Operand::Move(from)) = value
                {
                    borrowers.push(from.local);
                }
            }
            for &local in &borrowers {
                func.locals[local.index()].is_borrowed = true;
            }
            for block in &mut func.blocks {
                block.statements.retain(|stmt| {
                    !matches!(&stmt.kind, StatementKind::RcDec { place, .. }
                        if borrowers.contains(&place.local))
                });
                for stmt in &mut block.statements {
                    stmt.kind.for_each_operand_mut(|op| {
                        if let Some(local) = op.moved()
                            && borrowers.contains(&local)
                        {
                            *op = Operand::copy_local(local);
                        }
                    });
                }
            }
        });
    }
    refused(source, "open", "which can be replaced", |func| {
        let element = statements(func).find_map(|stmt| match stmt {
            StatementKind::Assign {
                dest,
                value: Rvalue::Use(Operand::Copy(from)),
            } if from.is_array_element() => dest.whole(),
            _ => None,
        });
        func.locals[element.expect("an element").index()].is_borrowed = true;
    });
}

#[test]
fn a_literal_needs_no_claim_where_it_is_only_read() {
    let source = r#"
class Box { var text: String }
func same(_ k: String) -> Bool { k == "GET" }
func which(_ k: String) -> Int { match k { case "GET" => 1
    case "PUT" => 2
    case _ => 3 } }
func holds(_ k: String) -> Bool { k.contains("x") || k.hasPrefix("ab") }
func glued(_ n: Int) -> String { f"item {n} of" }
func looked(_ all: [String: Int]) -> Int { all["key"] ?? 0 }
func kept() -> String { "kept" }
func stored(_ box: Box) { box.text = "stored" }
func both(_ k: String) -> String { let name = "both"
    if k == name { return name }
    return k }
func main() {
    let box = Box(text: "")
    stored(box)
    print(same("GET"))
    print(which("PUT") + looked(["key": 1]))
    print(holds(glued(1)))
    print(f"{kept()} {both("a")} {box.text}")
}
"#;
    let module = lower(source);
    let strings = |name: &str| {
        let func = &module.functions[index_of(&module, name)];
        statements(func)
            .filter(|stmt| {
                matches!(stmt, StatementKind::Assign { dest, value: Rvalue::Use(Operand::Const(MirConst::String(text))) }
                    if !text.is_empty() && !dest.whole().is_some_and(|id| func.is_borrowed(id)))
            })
            .count()
    };
    let names = [
        "same", "which", "holds", "glued", "looked", "kept", "stored", "both",
    ];
    assert_eq!(names.map(strings), [0, 0, 0, 0, 0, 1, 1, 0]);
    assert_eq!(counted(&module, "same"), 0);

    // Nothing may release or hand out what belongs to the program.
    refused(source, "kept", "move out of borrowed", |func| {
        let text = LocalId::new(func.locals.len() as u32);
        let mut decl = func.locals[0].clone();
        decl.kind = LocalKind::Temp;
        decl.is_borrowed = true;
        func.locals.push(decl);
        for block in &mut func.blocks {
            let at = block.statements.iter().position(|stmt| {
                matches!(
                    &stmt.kind,
                    StatementKind::Assign {
                        value: Rvalue::Use(Operand::Const(MirConst::String(_))),
                        ..
                    }
                )
            });
            let Some(at) = at else { continue };
            let mut first = block.statements[at].clone();
            if let StatementKind::Assign { dest, .. } = &mut first.kind {
                *dest = Place::local(text);
            }
            if let StatementKind::Assign { value, .. } = &mut block.statements[at].kind {
                *value = Rvalue::Use(Operand::Move(Place::local(text)));
            }
            block.statements.insert(at, first);
        }
    });
}

#[test]
fn a_var_field_or_a_new_value_cannot_be_borrowed() {
    refused(RECORDS, "replaced", "which it borrows", |func| {
        let field = statements(func)
            .find_map(|stmt| match stmt {
                StatementKind::RcInc(place) => Some(place.clone()),
                _ => None,
            })
            .unwrap();
        call(func, direct)[0] = Operand::Copy(field);
    });
    let source = r#"
class Named { let name: String }
func size(_ named: Named) -> Int { let name = named.name; return name.utf8.count }
func main() { print(size(Named(name: "a"))) }
"#;
    refused(
        source,
        "size",
        "takes a value that nobody else holds",
        |func| {
            let (b, s, local) = first_borrow(func);
            func.blocks[b].statements[s] = Statement::assign(
                Place::local(local),
                Rvalue::Aggregate {
                    kind: AggregateKind::Tuple,
                    operands: vec![Operand::Copy(Place::local(LocalId::new(1)))],
                },
                Span::DUMMY,
            );
        },
    );
    refused(RECORDS, "replaced", "which can be replaced", |func| {
        let temp = func
            .locals
            .iter()
            .position(|decl| decl.kind == LocalKind::Temp && matches!(decl.ty, MirType::Class(_)))
            .unwrap();
        func.locals[temp].is_borrowed = true;
    });
}

#[test]
fn one_call_cannot_take_an_object_and_borrow_from_it() {
    let source = r#"
class Named { let name: String }
class Box { let named: Named }
func both(_ name: String, _ named: Named) -> Box { if name == "" { print("none") }; return Box(named: named) }
func start(_ text: String) -> Int {
    let named = Named(name: text)
    return both(named.name, named).named.name.utf8.count
}
func main() { print(start("a")) }
"#;
    assert_eq!(lent(&lower(source), "both"), [true, false]);
    refused(source, "start", "and borrows from it", |func| {
        let args = call(func, direct);
        let owner = args[1].place().unwrap().local;
        let field = finch_mir::Projection::ClassField(0);
        args[0] = Operand::Copy(Place {
            local: owner,
            projections: vec![field],
        });
        args[1] = Operand::move_local(owner);
    });
}

#[test]
fn an_operation_that_writes_into_a_buffer_cannot_borrow_it() {
    let source = r#"
func size(_ bytes: [UInt8]) -> Int { bytes.count }
func main() { print(size([1, 2])) }
"#;
    refused(source, "size", "this call writes into it", |func| {
        for block in &mut func.blocks {
            if let Some(TerminatorKind::Call { callee, .. }) =
                block.terminator.as_mut().map(|t| &mut t.kind)
            {
                *callee = MirCallee::Builtin(BuiltinId::rt_mem_wipe_handle);
            }
        }
    });
}

#[test]
fn nothing_writes_to_a_let_field() {
    refused(RECORDS, "local", "which is a `let` field", |func| {
        let class = func
            .locals
            .iter()
            .position(|decl| decl.kind == LocalKind::User)
            .unwrap();
        let place = Place {
            local: LocalId::new(class as u32),
            projections: vec![finch_mir::Projection::ClassField(0)],
        };
        let last = func.blocks.len() - 1;
        let text = Rvalue::Use(Operand::Const(MirConst::String(String::new())));
        func.blocks[last]
            .statements
            .insert(0, Statement::assign(place, text, Span::DUMMY));
    });
}

#[test]
fn code_that_gives_an_argument_to_another_task_owns_it() {
    let source = r#"
class Named { let name: String }
func spawned(_ named: Named) -> Int {
    par let count = named.name.utf8.count
    return count
}
actor Store { var names: [String] = [] }
impl Store {
    func add(_ named: Named) { self.names = self.names.appending(named.name) }
}
func main() {
    print(spawned(Named(name: "a")))
    let store = Store()
    store.add(Named(name: "b"))
}
"#;
    let module = lower(source);
    assert_eq!(lent(&module, "spawned"), [false]);
    for func in module.functions.iter().filter(|f| f.actor_guard.is_some()) {
        assert!(!func.params.iter().any(|&p| func.is_borrowed(p)));
    }
    let mut module = module;
    let method = module
        .functions
        .iter_mut()
        .find(|f| f.actor_guard.is_some())
        .unwrap();
    let param = *method.params.last().unwrap();
    method.locals[param.index()].is_borrowed = true;
    expect(&module, "until the next task wakes");
}

const UNNAMED: &str = r#"
class Named { let name: String }
class Box { let named: Named }
struct Page { let named: Named; let lines: [Int] }
struct Pair { let a: Named; let b: Named }
trait Reader { func read(_ named: Named, _ text: String) -> Int }
struct A { let named: Named }
struct B { let extra: Int }
impl Reader for A { func read(_ named: Named, _ text: String) -> Int { self.named.name.utf8.count + named.name.utf8.count } }
impl Reader for B { func read(_ named: Named, _ text: String) -> Int { Box(named: named).named.name.utf8.count } }
func called(_ look: (Named) -> Int, _ named: Named) -> Int { look(named) }
func stored(_ keep: (Named) -> Box, _ named: Named) -> Int { keep(named).named.name.utf8.count }
func pages(_ size: (Page) -> Int, _ page: Page) -> Int { size(page) }
func pairs(_ size: (Pair) -> Int, _ pair: Pair) -> Int { size(pair) }
func boxed(_ reader: any Reader, _ named: Named) -> Int { reader.read(named, "") }
func main() {
    let named = Named(name: "tree")
    let extra = named.name.utf8.count
    print(called({ n in n.name.utf8.count + extra }, named))
    print(stored({ n in Box(named: n) }, named))
    print(pages({ p in p.lines.count }, Page(named: named, lines: [extra])))
    print(pairs({ p in p.a.name.utf8.count }, Pair(a: named, b: named)))
    print(boxed(if extra == 1 { A(named: named) } else { B(extra: 1) }, named))
}
"#;

#[test]
fn a_call_through_a_closure_or_a_trait_lends_only_what_its_caller_holds_anyway() {
    let module = lower_at(UNNAMED, Borrow::All);
    // The closure or the reader is lent. Its function gets the argument.
    for name in ["called", "pages", "pairs", "boxed"] {
        let dump = format_module(&module);
        assert_eq!(lent(&module, name), [true, false], "{name}\n{dump}");
        assert_eq!(counted(&module, name), 0, "{name}\n{dump}");
    }
    let off = lower_at(UNNAMED, Borrow::Off);
    assert_eq!(lent(&off, "called"), [false, false]);
    verify_module(&off).unwrap();
}

#[test]
fn both_sides_of_a_call_without_a_name_agree_on_who_owns_what() {
    let mut module = lower_at(UNNAMED, Borrow::All);
    verify_module(&module).expect("the unchanged program is accepted");
    let method = module.witness_tables[0].methods[0];
    let method = &mut module.functions[method.index()];
    let receiver = method.params[0];
    assert!(method.is_borrowed(receiver));
    method.locals[receiver.index()].is_borrowed = false;
    expect(&module, "a call through a table or a closure lends it");

    let mut module = lower_at(UNNAMED, Borrow::All);
    let method = module.witness_tables[0].methods[0];
    let method = &mut module.functions[method.index()];
    let text = method.params[2];
    method.locals[text.index()].is_borrowed = true;
    expect(&module, "a call through a table or a closure hands it over");
}

#[test]
fn a_closure_is_held_while_it_runs() {
    let source = r#"
class Owner { var look: (Int) -> Int }
func use(_ owner: Owner) -> Int { let look = owner.look; return look(1) }
func main() { let n = "a".utf8.count; print(use(Owner(look: { x in x + n }))) }
"#;
    let mut module = lower_at(source, Borrow::All);
    verify_module(&module).expect("the unchanged program is accepted");
    let index = index_of(&module, "use");
    let func = &mut module.functions[index];
    let field = Place {
        local: first(),
        projections: vec![finch_mir::Projection::ClassField(0)],
    };
    for block in &mut func.blocks {
        if let Some(TerminatorKind::Call { callee, .. }) =
            block.terminator.as_mut().map(|t| &mut t.kind)
        {
            *callee = MirCallee::Closure(field.clone());
        }
    }
    expect(&module, "the called function could replace");
}

#[test]
fn a_recursion_that_stops_releases_only_what_its_function_owns() {
    let source = r#"
class Plain { let id: Int }
class Shelf { var last: Plain }
func walk(_ n: Int, _ read: Plain, _ kept: Plain, _ shelf: Shelf) -> Int {
    if n < 2 { return read.id }
    shelf.last = kept
    return walk(n - 1, read, Plain(id: n), shelf) + walk(n - 2, read, Plain(id: n), shelf)
}
func main() {
    let first = Plain(id: 1)
    print(walk(5, first, first, Shelf(last: first)))
}
"#;
    let mut module = lower(source);
    let walk = &module.functions[index_of(&module, "walk")];
    let stop = &module.functions[walk.stop.expect("a stop function").index()];
    let lent = |func: &MirFunction| -> Vec<_> {
        func.params.iter().map(|&p| func.is_borrowed(p)).collect()
    };
    assert_eq!(lent(walk), [false, true, false, true]);
    assert_eq!(lent(stop), lent(walk));
    let released: Vec<_> = statements(stop)
        .filter_map(|stmt| match stmt {
            StatementKind::RcDec { place, .. } => Some(place.local),
            _ => None,
        })
        .collect();
    assert_eq!(released, [stop.params[2]]);

    // The caller releases `read`, and now the stop function would do it too.
    let (index, read) = (stop.id.index(), stop.params[1]);
    module.functions[index].locals[read.index()].is_borrowed = false;
    expect(&module, "disagree on who owns");
}

const HANDED_ON: &str = r#"
class Body { let text: String }
class Reply { let size: Int }
func size(_ body: Body) -> Int { body.text.utf8.count }
func last(_ body: Body) -> Int { size(body) }
func twice(_ body: Body) -> Int { size(body) + size(body) }
func again(_ body: Body) -> Int { last(body) + 1 }
func waits(_ body: Body, _ other: Body) -> Int { let n = size(body); return n + size(other) }
func above(_ body: Body, _ other: Body) -> Int { waits(body, other) }
func allocates(_ body: Body) -> Reply { let n = size(body); return Reply(size: n) }
func writes(_ body: Body) -> [Int] { let n = size(body); return if n > 1 { [n] } else { [] } }
func loops(_ body: Body, _ n: Int) -> Int {
    var left = size(body)
    while left > n { left = left - n }
    return left
}
func renamed(_ body: Body) -> Int { let same = body; let n = size(same); return n + size(Body(text: "")) }
func onePath(_ body: Body, _ long: Bool) -> Int {
    let n = size(body)
    if long { return twice(Body(text: "")) }
    return n
}
func reads(_ body: Body) -> Int { let n = size(Body(text: "")); return n + body.text.utf8.count }
func main() {
    let body = Body(text: "text")
    print(last(body) + twice(body) + again(body) + above(body, body) + allocates(body).size)
    print(writes(body).count + loops(body, 2) + renamed(body) + reads(body) + onePath(body, false))
}
"#;

/// A lent value stays until the function returns. An owned one would end
/// before the work that follows, so the function has to own it then.
#[test]
fn a_function_that_goes_on_working_owns_what_it_handed_on() {
    let module = lower(HANDED_ON);
    for name in ["size", "last", "twice", "again", "reads"] {
        assert_eq!(lent(&module, name), [true], "{name}");
    }
    for name in ["allocates", "writes", "renamed"] {
        assert_eq!(lent(&module, name), [false], "{name}");
    }
    // The other parameter goes on in the last call.
    assert_eq!(lent(&module, "waits"), [false, true]);
    assert_eq!(lent(&module, "above"), [false, true]);
    assert!(!lent(&module, "loops")[0]);
    assert!(!lent(&module, "onePath")[0], "one path is enough");
}

/// Mark the parameter as lent all the same, with the variable that takes it
/// over, and take out their releases.
#[test]
fn nothing_may_work_after_the_last_use_of_a_lent_argument() {
    for name in [
        "waits",
        "allocates",
        "writes",
        "loops",
        "renamed",
        "onePath",
    ] {
        let mut module = lower(HANDED_ON);
        let index = index_of(&module, name);
        let func = &mut module.functions[index];
        let mut names = vec![first()];
        for block in &mut func.blocks {
            for stmt in &mut block.statements {
                if let StatementKind::Assign { dest, value } = &mut stmt.kind
                    && let Rvalue::Use(Operand::Move(from)) = value
                    && names.contains(&from.local)
                {
                    names.push(dest.local);
                    *value = Rvalue::Use(Operand::Copy(from.clone()));
                }
            }
            block.statements.retain(|stmt| {
                !matches!(&stmt.kind, StatementKind::RcDec { place, .. } if names.contains(&place.local))
            });
        }
        for name in names {
            func.locals[name.index()].is_borrowed = true;
        }
        expect(&module, "goes on working after its last use");
    }
}

/// Every loop calls the scheduler. Take that call out, and the loop is still
/// work that a lent argument must not wait for.
#[test]
fn a_loop_without_a_call_is_work_too() {
    let mut module = lower(HANDED_ON);
    let index = index_of(&module, "loops");
    let func = &mut module.functions[index];
    let mut polls = 0;
    for block in &mut func.blocks {
        block.statements.retain(|stmt| {
            !matches!(&stmt.kind, StatementKind::RcDec { place, .. } if place.local == first())
        });
        let Some(term) = &mut block.terminator else {
            continue;
        };
        if let TerminatorKind::Call {
            callee: MirCallee::Runtime(_),
            ok,
            ..
        } = &term.kind
        {
            term.kind = TerminatorKind::Goto(*ok);
            polls += 1;
        }
    }
    assert_eq!(polls, 1);
    func.locals[first().index()].is_borrowed = true;
    expect(&module, "goes on working after its last use");
}
