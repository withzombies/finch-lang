//! `self.page = self.page.method(...)` hands the value of the field to the
//! method, if nothing can look at the field before the new value is there.
//!
//! The first tests look at which methods are quiet and why the others are not.
//! The rest break one rule in the finished MIR. Each fault would show an empty
//! field to somebody, or leave one behind, so the verifier has to refuse it.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "programs/handing.rs"]
mod handing;
mod programs;

use finch_diagnostics::Span;
use finch_mir::{
    Borrow, FuncId, MirCallee, MirFunction, MirModule, Noise, Place, Rvalue, Statement,
    StatementKind, Terminator, TerminatorKind,
};
use handing::{closure_of, exits, handing, read, vacated};
use programs::{function, part, refused};

const PROGRAM: &str = r#"
import tasks

class Shop {
    var page: Page = Page()
    var other: Page = Page()
    var pages: [Int: Page] = [:]
    var rows: [Page] = [Page()]
    var room: Room = Room()
    var slot: Page? = nil
    var boxes: Boxes = Boxes()
}
struct Room { var page: Page = Page()
    let tag: Int = 0 }
struct Page { let items: [Int] = []
    let shop: Shop? = nil }
impl Page {
    func adding(_ n: Int) -> Page {
        let items = self.items.appending(n)
        return self.copy(items: items)
    }
    func peeking(_ n: Int) -> Page {
        let seen = if let shop = self.shop { shop.page.items.count } else { 0 }
        return self.adding(n + seen)
    }
    func glancing(_ n: Int) -> Page {
        let seen = if let shop = self.shop { shop.other.items.count } else { 0 }
        return self.adding(n + seen)
    }
    func waiting(_ n: Int) -> Page { tasks.yieldNow(); return self.adding(n) }
    func with(_ make: (Int) -> Int) -> Page { self.adding(make(1)) }
    func through(_ make: (Int) -> Int) -> Page { self.with { n in make(n) + 1 } }
    func shown(_ thing: any Display) -> Page { self.adding(thing.description().count) }
    func failing(_ n: Int) -> Result<Page, String> {
        if n > 1 { return .err("no") }
        return .ok(self.adding(n))
    }
}
impl Addable for Page { func adding(_ other: Page) -> Page { self.adding(other.items.count) } }

class Log { var ends: Int = 0 }
class Quiet { let log: Log }
impl Drop for Quiet { func drop() { self.log.ends += 1 } }
class Nosy { weak var shop: Shop? = nil
    let log: Log }
impl Drop for Nosy {
    func drop() { if let shop = self.shop { self.log.ends += shop.boxes.names.count } }
}
struct Boxes { let names: [String] = []
    let quiet: [Quiet] = []
    let nosy: [Nosy] = [] }
impl Boxes {
    func growing() -> Boxes { let names = self.names.appending("a"); return self.copy(names: names) }
}
class Crate { var boxes: Plain = Plain() }
struct Plain { let quiet: [Quiet] = [] }
impl Plain {
    func shrinking() -> Plain { let quiet = self.quiet.dropFirst(1); return self.copy(quiet: quiet) }
}

func plain(_ s: Shop) { s.page = s.page.adding(1) }
func plus(_ s: Shop, _ p: Page) { s.page = s.page + p }
func plusAssign(_ s: Shop, _ p: Page) { s.page += p }
func nested(_ s: Shop) { s.room.page = s.room.page.adding(1) }
func entry(_ s: Shop) { s.pages[1] = (s.pages[1] ?? Page()).adding(1) }
func element(_ s: Shop) { s.rows[0] = s.rows[0].adding(1) }
func chain(_ s: Shop) { s.page = s.page.adding(1).adding(2) }
func mapped(_ s: Shop) { s.slot = s.slot.map { page in page.adding(1) } }
func glances(_ s: Shop) { s.page = s.page.glancing(1) }
func closure(_ s: Shop) { s.page = s.page.with { n in n + 1 } }
func captures(_ s: Shop, _ k: Int) { let add = { (n: Int) in n + k }; s.page = s.page.through(add) }
func readsOther(_ s: Shop) { s.page = s.page.with { n in s.other.items.count } }
func alias(_ s: Shop, _ t: Shop) { s.page = t.page.adding(1) }
func dropping(_ c: Crate) { c.boxes = c.boxes.shrinking() }
func boxed() -> Page {
    var x = Page()
    let change = { x = x.adding(1) }
    change()
    return x
}

func peeks(_ s: Shop) { s.page = s.page.peeking(1) }
func waits(_ s: Shop) { s.page = s.page.waiting(1) }
func unknown(_ s: Shop, _ f: (Int) -> Int) { s.page = s.page.with(f) }
func unknownInside(_ s: Shop, _ f: (Int) -> Int) { s.page = s.page.with { n in f(n) } }
func looks(_ s: Shop) { s.page = s.page.with { n in s.page.items.count } }
func shows(_ s: Shop) { s.page = s.page.shown(s.room.tag) }
func fails(_ s: Shop) -> Result<Int, String> { s.page = s.page.failing(1)?; return .ok(1) }
func nosy(_ s: Shop) { s.boxes = s.boxes.growing() }
func chainPeeks(_ s: Shop) { s.page = s.page.adding(1).peeking(2) }

func main() {
    let s = Shop()
    plain(s); plus(s, Page()); plusAssign(s, Page()); nested(s); entry(s); element(s); chain(s)
    mapped(s); glances(s); closure(s); captures(s, 2); readsOther(s); alias(s, s); dropping(Crate())
    peeks(s); waits(s); unknown(s) { n in n }; unknownInside(s) { n in n }; looks(s); shows(s)
    nosy(s); chainPeeks(s)
    print(f"{fails(s)!r} {boxed().items.count}")
}
"#;

fn program() -> MirModule {
    programs::lower(PROGRAM, Borrow::All)
}

#[test]
fn a_field_gives_its_value_to_a_quiet_method() {
    let mut module = program();
    for name in [
        "plain",
        "plus",
        "plusAssign",
        "nested",
        "entry",
        "element",
        "chain",
        "mapped",
        "glances",
        "closure",
        "captures",
        "readsOther",
        "alias",
        "dropping",
    ] {
        let found = vacated(function(&mut module, name));
        assert_eq!(found.len(), 1, "{name}");
        assert!(found[0].is_in_object(), "{name}");
    }
    // A variable that a closure changes is in an object too.
    assert_eq!(vacated(closure_of(&mut module, "boxed")).len(), 1);
}

#[test]
fn a_field_keeps_its_value_if_something_could_look_at_it() {
    let mut module = program();
    for (name, noise) in [
        ("peeks", Noise::Reads),
        ("waits", Noise::Waits),
        ("unknown", Noise::Closure),
        ("unknownInside", Noise::Closure),
        ("looks", Noise::Reads),
        ("shows", Noise::TraitObject),
        ("fails", Noise::Leaves),
        ("nosy", Noise::Reads),
        ("chainPeeks", Noise::Reads),
    ] {
        let func = function(&mut module, name);
        assert_eq!(vacated(func), [], "{name}");
        let id = func.id;
        let kept: Vec<_> = module
            .kept_values
            .iter()
            .filter(|kept| kept.function == id)
            .map(|kept| kept.noise)
            .collect();
        assert_eq!(kept, [noise], "{name}");
    }
}

/// Call another function with the same parameters while the field is empty.
fn call_instead(module: &mut MirModule, caller: &str, other: &str) {
    let other = function(module, other).id;
    let func = function(module, caller);
    let at = handing(func);
    match func.blocks[at.index()]
        .terminator
        .as_mut()
        .map(|t| &mut t.kind)
    {
        Some(TerminatorKind::Call { callee, .. }) => *callee = MirCallee::Direct(other),
        found => panic!("no call: {found:?}"),
    }
}

#[test]
fn a_method_that_looks_at_the_field_is_noticed() {
    refused(program(), "looks at the field", |module| {
        call_instead(module, "plain", "peeking");
    });
}

#[test]
fn a_method_that_waits_is_noticed() {
    refused(program(), "waits", |module| {
        call_instead(module, "plain", "waiting");
    });
}

#[test]
fn a_later_call_that_looks_at_the_field_is_noticed() {
    // `chainPeeks` calls `peeking` last. Give up the value before its first call.
    refused(program(), "looks at the field", |module| {
        let field = vacated(function(module, "plain")).remove(0);
        let func = function(module, "chainPeeks");
        let calls = |block: &finch_mir::BasicBlock| {
            matches!(
                block.terminator.as_ref().map(|t| &t.kind),
                Some(TerminatorKind::Call { .. })
            )
        };
        let first = func.blocks.iter_mut().find(|block| calls(block)).unwrap();
        for kind in [
            StatementKind::SetKeyCallback(true),
            StatementKind::Vacated(field),
        ] {
            first.statements.push(Statement::new(kind, Span::DUMMY));
        }
    });
}

fn swap_body(module: &mut MirModule, from: FuncId, to: FuncId) {
    for func in &mut module.functions {
        for stmt in func
            .blocks
            .iter_mut()
            .flat_map(|block| &mut block.statements)
        {
            if let StatementKind::Assign {
                value: Rvalue::AllocClosure { func, .. },
                ..
            } = &mut stmt.kind
                && *func == from
            {
                *func = to;
            }
        }
    }
}

#[test]
fn a_closure_that_looks_at_the_field_is_noticed() {
    // Both capture the shop.
    refused(program(), "looks at the field", |module| {
        let (from, to) = (
            closure_of(module, "readsOther").id,
            closure_of(module, "looks").id,
        );
        let class = |func: &MirFunction| func.locals[func.params[0].index()].ty.clone();
        let env = class(closure_of(module, "readsOther"));
        let looks = closure_of(module, "looks");
        let first = looks.params[0].index();
        looks.locals[first].ty = env;
        swap_body(module, from, to);
    });
}

#[test]
fn a_drop_method_that_looks_at_the_field_is_noticed() {
    refused(program(), "looks at the field", |module| {
        let func = function(module, "dropping");
        let field = vacated(func).remove(0);
        let root = Place::local(field.local);
        let quiet = module.classes.iter().find(|c| c.name == "Quiet").unwrap();
        let drop = quiet.drop_fn.unwrap();
        // The end of a `Quiet` looks at the length of the array in the crate.
        let (id, ty) = {
            let func = function(module, "dropping");
            (drop, func.locals[root.local.index()].clone())
        };
        let func = &mut module.functions[id.index()];
        let crate_ = finch_mir::LocalId::new(func.locals.len() as u32);
        func.locals.push(ty);
        let place = Place {
            local: crate_,
            ..field
        };
        let count = Statement::new(StatementKind::RcInc(place), Span::DUMMY);
        func.blocks[0].statements.insert(0, count);
    });
}

#[test]
fn a_read_of_the_field_before_the_store_is_noticed() {
    for name in ["plain", "entry", "element", "nested"] {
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
fn a_read_through_another_name_is_noticed() {
    refused(program(), "is read after", |module| {
        let func = function(module, "alias");
        let at = handing(func);
        // `t` is another parameter that can be the same shop.
        let other = part(2, &[]).class_field(0);
        read(func, at, other);
        let block = &mut func.blocks[at.index()].statements;
        let moved = block.remove(0);
        block.push(moved);
    });
}

#[test]
fn a_cancellation_that_does_not_wait_is_noticed() {
    refused(program(), "if a cancellation stops this call", |module| {
        for block in &mut function(module, "plain").blocks {
            let holds = |stmt: &Statement| matches!(stmt.kind, StatementKind::SetKeyCallback(_));
            block.statements.retain(|stmt| !holds(stmt));
        }
    });
}

#[test]
fn a_way_out_that_leaves_the_field_empty_is_noticed() {
    refused(program(), "if the function leaves here", |module| {
        let func = function(module, "plain");
        let leaves = func.add_block();
        let end = Terminator::new(TerminatorKind::PropagateCancel, Span::DUMMY);
        func.blocks[leaves.index()].terminator = Some(end);
        let at = handing(func);
        *exits(func, at).1 = Some(leaves);
    });
    // Forget the new value.
    refused(program(), "if the function returns", |module| {
        let func = function(module, "plain");
        let place = vacated(func).remove(0);
        let at = handing(func);
        let next = *exits(func, at).0;
        func.blocks[next.index()].statements.retain(
            |stmt| !matches!(&stmt.kind, StatementKind::Assign { dest, .. } if *dest == place),
        );
    });
}

#[test]
fn an_entry_that_is_written_too_early_is_noticed() {
    for name in ["entry", "element"] {
        refused(program(), "is read after", |module| {
            for block in &mut function(module, name).blocks {
                let fills = |stmt: &Statement| matches!(stmt.kind, StatementKind::Filled(_));
                block.statements.retain(|stmt| !fills(stmt));
            }
        });
    }
}
