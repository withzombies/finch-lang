//! Which objects get a cache line of their own, seen in the program and not
//! in its speed.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::collections::BTreeSet;

use finch_mir::{LowerOptions, MirModule, TaskCaptures, lower_typed_package};
use finch_sema::check_source;

/// The marked classes, closures and boxed types of a program, by name. A
/// closure is called by the function that contains its literal.
fn marked(source: &str) -> BTreeSet<String> {
    let checked = check_source("test.finch", source);
    assert!(checked.is_ok(), "{:?}", checked.diagnostics.diagnostics());
    let module = lower_typed_package(&checked.package, &LowerOptions::default())
        .unwrap_or_else(|bag| panic!("{:?}", bag.diagnostics()))
        .into_module();
    names(&module)
}

fn names(module: &MirModule) -> BTreeSet<String> {
    let found = TaskCaptures::of(module);
    let classes = found.classes.iter().map(|id| {
        let class = module.class_def(*id).unwrap();
        class.name.clone()
    });
    let closures = found.closures.iter().map(|id| {
        let symbol = &module.function(*id).unwrap().symbol;
        format!("closure in {}", symbol.split('$').next().unwrap())
    });
    let boxes = found.boxes.iter().map(|id| {
        let table = module.witness_table(*id).unwrap();
        format!("box {}", finch_mir::format_type(module, &table.concrete_ty))
    });
    classes.chain(closures).chain(boxes).collect()
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

const CLASSES: &str = "
class Named { let name: String }
class Quiet { let name: String }
func size(_ n: Named) -> Int { n.name.utf8.count }
";

#[test]
fn both_ways_to_start_a_task_mark_the_class_that_it_captures() {
    let par_let = format!(
        "{CLASSES}
func main() {{
    let named = Named(name: \"a\")
    let quiet = Quiet(name: \"b\")
    par let n = size(named)
    print(n + quiet.name.utf8.count)
}}"
    );
    assert_eq!(marked(&par_let), set(&["Named"]));
    let spawn = format!(
        "{CLASSES}
func main() {{
    let named = Named(name: \"a\")
    let quiet = Quiet(name: \"b\")
    withScope {{ scope in
        scope.spawn {{ print(size(named)) }}
    }}
    print(quiet.name)
}}"
    );
    assert_eq!(marked(&spawn), set(&["Named"]));
}

#[test]
fn a_program_without_a_spawn_marks_nothing() {
    let source = format!(
        "{CLASSES}
func main() {{
    let named = Named(name: \"a\")
    let look: (Int) -> Int = {{ n in n + size(named) }}
    print(look(1))
}}"
    );
    assert_eq!(marked(&source), set(&[]));
}

/// The class behind the captured one stays small. So do the elements of a
/// captured array: there can be a million of them.
#[test]
fn only_the_capture_itself_is_marked() {
    let source = "
class Leaf { let n: Int }
class Tree { let leaf: Leaf }
class Item { let n: Int }
func total(_ tree: Tree, _ items: [Item]) -> Int {
    var n = tree.leaf.n
    for item in items { n += item.n }
    return n
}
func main() {
    let tree = Tree(leaf: Leaf(n: 1))
    let items = [Item(n: 1), Item(n: 2)]
    par let n = total(tree, items)
    print(n)
}";
    assert_eq!(marked(source), set(&["Tree"]));
}

/// A tuple, a struct and an optional have no count. What they hold does.
#[test]
fn values_are_looked_through() {
    let source = "
class First { let n: Int }
class Second { let n: Int }
class Third { let n: Int }
struct Pair { let first: First; let count: Int }
func total(_ pair: Pair, _ both: (Second, Int), _ maybe: Third?) -> Int {
    let (second, n) = both
    return pair.first.n + second.n + n + (maybe?.n ?? 0)
}
func main() {
    let pair = Pair(first: First(n: 1), count: 1)
    let both = (Second(n: 2), 2)
    let maybe: Third? = .some(Third(n: 3))
    par let n = total(pair, both, maybe)
    print(n)
}";
    assert_eq!(marked(source), set(&["First", "Second", "Third"]));
}

/// The two closures have the same type and capture the same types. Only one
/// of them reaches a task, through a helper that passes it on.
#[test]
fn a_closure_is_followed_to_the_place_that_makes_it() {
    let source = "
func apply(_ look: ((Int) -> Int) & Send) -> Int { look(1) }
func pass(_ look: ((Int) -> Int) & Send) -> Int {
    par let n = apply(look)
    return n
}
func shared(_ by: Int) -> ((Int) -> Int) & Send { { n in n + by } }
func private(_ by: Int) -> ((Int) -> Int) & Send { { n in n + by + 1 } }
func main() {
    let mine = private(2)
    print(pass(shared(1)) + mine(1) + apply(mine))
}";
    assert_eq!(marked(source), set(&["closure in shared"]));
}

/// Once a closure is stored in a collection, the type is all that is known.
#[test]
fn a_stored_closure_is_found_by_its_type() {
    let source = "
func plus(_ by: Int) -> (() -> Int) & Send { { by + 1 } }
func text(_ by: Int) -> (() -> String) & Send { { f\"{by}\" } }
func main() {
    let jobs = [plus(1), plus(2)]
    let words = [text(1)]
    withScope { scope in
        for job in jobs { scope.spawn { print(job()) } }
    }
    for word in words { print(word()) }
}";
    assert_eq!(marked(source), set(&["closure in plus"]));
}

/// The task that runs a closure captures what the closure captures, also
/// when a helper starts the task. The closure that the task runs is its own.
#[test]
fn the_captures_of_a_task_body_are_followed_too() {
    let source = format!(
        "{CLASSES}
func start(_ work: (() -> Void) & Send) {{
    withScope {{ scope in scope.spawn(work) }}
}}
func look(_ by: Int) -> ((Int) -> Int) & Send {{ {{ n in n + by }} }}
func main() {{
    let named = Named(name: \"a\")
    let plus = look(1)
    start {{ print(size(named) + plus(1)) }}
}}"
    );
    assert_eq!(marked(&source), set(&["Named", "closure in look"]));
}

#[test]
fn a_trait_value_marks_its_own_box() {
    let source = "
trait Sized { func size() -> Int }
trait Other { func other() -> Int }
struct Small { let n: Int }
struct Unused { let n: Int }
class Object { let n: Int }
impl Sized for Small { func size() -> Int { self.n } }
impl Sized for Object { func size() -> Int { self.n } }
impl Other for Unused { func other() -> Int { self.n } }
func measure(_ value: any Sized & Send) -> Int { value.size() }
func main() {
    let small: any Sized & Send = Small(n: 1)
    let object: any Sized & Send = Object(n: 2)
    let unused: any Other & Send = Unused(n: 3)
    par let a = measure(small)
    par let b = measure(object)
    print(a + b + unused.other())
}";
    assert_eq!(marked(source), set(&["Object", "box Object", "box Small"]));
}

/// Eight actors of eight tasks can lie in one cache line like any object.
/// There can be a million small messages, and those stay small.
#[test]
fn a_captured_actor_is_marked_and_its_messages_are_not() {
    let source = "
class Message { let n: Int }
actor Counter { var total: Int; var last: Message? }
actor Quiet { var total: Int }
impl Counter {
    func add(_ message: Message) -> Int {
        self.total += message.n
        self.last = .some(message)
        return self.total
    }
}
impl Quiet { func read() -> Int { self.total } }
func send(_ counter: Counter) -> Int { counter.add(Message(n: 1)) }
func main() {
    let counter = Counter(total: 0, last: nil)
    let quiet = [Quiet(total: 1), Quiet(total: 2)]
    par let n = send(counter)
    print(n + quiet[0].read())
}";
    assert_eq!(marked(source), set(&["Counter"]));
}

/// A task that captures a mutex takes and releases the lock in it. A mutex
/// behind another captured object is not marked.
#[test]
fn a_captured_mutex_is_marked_and_one_in_a_field_is_not() {
    let captured = "
func main() {
    let gate = Mutex(1)
    withScope { scope in
        scope.spawn { gate.withLock { n in (n + 1, ()) } }
    }
    print(gate.read())
}";
    assert_eq!(marked(captured), set(&["MutexBox"]));
    let field = "
class Shard { let gate: Mutex<Int> }
func main() {
    let shard = Shard(gate: Mutex(1))
    withScope { scope in
        scope.spawn { shard.gate.withLock { n in (n + 1, ()) } }
    }
    print(shard.gate.read())
}";
    assert_eq!(marked(field), set(&["Shard"]));
}

/// Whether the one `par let` of `body` runs on the stack of its parent.
fn child_runs_on_the_parents_stack(body: &str) -> bool {
    let source = format!(
        "func slow() -> Bool {{ true }}\nfunc number() -> Int {{ 1 }}\n\
         func work(_ flag: Bool, _ maybe: Int?) -> Bool {{\n{body}\n}}\n\
         func main() {{ print(work(true, nil)) }}\n"
    );
    let checked = check_source("test.finch", &source);
    assert!(checked.is_ok(), "{:?}", checked.diagnostics.diagnostics());
    let module = lower_typed_package(&checked.package, &LowerOptions::default())
        .unwrap_or_else(|bag| panic!("{:?}", bag.diagnostics()))
        .into_module();
    let symbols = module.functions.iter().map(|function| &function.symbol);
    assert!(symbols.clone().any(|s| s.contains("$par_")), "{body}");
    module
        .functions
        .iter()
        .any(|function| function.parent_waits)
}

#[test]
fn a_child_first_read_after_a_lazy_operator_keeps_its_own_stack() {
    // The parent reads the child next and has nothing else to do.
    assert!(child_runs_on_the_parents_stack(
        "par let c = slow()\nreturn c"
    ));
    assert!(child_runs_on_the_parents_stack(
        "par let c = slow()\nreturn c && flag"
    ));
    assert!(child_runs_on_the_parents_stack(
        "par let c = slow()\nreturn flag == c"
    ));
    // A lazy operator that only reads two locals gives the parent no work.
    assert!(child_runs_on_the_parents_stack(
        "par let c = slow()\nreturn (flag || flag) == c"
    ));
    // The right side of `&&`, `||` and `??` can be skipped. The parent then
    // goes on while the child still runs, so the child needs its own stack.
    assert!(!child_runs_on_the_parents_stack(
        "par let c = slow()\nreturn flag && c"
    ));
    assert!(!child_runs_on_the_parents_stack(
        "par let c = slow()\nreturn flag || c"
    ));
    assert!(!child_runs_on_the_parents_stack(
        "par let c = number()\nlet n = maybe ?? c\nreturn n == 1"
    ));
}
