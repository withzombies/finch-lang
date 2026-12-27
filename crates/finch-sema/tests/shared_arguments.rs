//! A function that uses another task cannot hide that behind an ordinary
//! function type. Generic code passes values to a callback from many places,
//! and its caller sees only their types.

use finch_sema::check_source;

const SETUP: &str = "
class Box { var n: Int = 0 }
func spin(_ b: Box) -> Int { b.n += 1\n return b.n }
func both(_ job: () -> Int) -> Int { par let a = job()\n par let b = job()\n return a + b }
struct Wrap { let box: Box }
func bothWrap(_ w: Wrap) -> Int { par let a = spin(w.box)\n par let b = spin(w.box)\n return a + b }
class Held<T> { let v: T }
class Bag<T> { let vs: [T] }
enum Maybe<T> { case one(T); case none }
struct Tag<T> { let v: T }
impl<T> Tag<T> { func each(_ f: (T) -> Int) -> Int { f(self.v) } }
trait Each { func each(_ f: (Self) -> Int) -> Int { f(self) } }
impl Each for Wrap {}
trait Source { associatedtype Job\n func job() -> Self.Job }
class Maker { let box: Box }
impl Source for Maker { func job() -> () -> Int { let box = self.box\n return { () -> Int in spin(box) } } }
";
const MESSAGE: &str = "cannot hide that a function shares its argument with another task";

/// Each body calls `USE` with a value that its caller cannot check.
const ROUTES: &[(&str, &str)] = &[
    (
        "func go<T>(_ h: Held<T>, _ f: (T) -> Int) -> Int { f(h.v) }",
        "go(Held(v: job), USE)",
    ),
    (
        "func go<T>(_ h: (T, Int), _ f: (T) -> Int) -> Int { f(h.0) }",
        "go((job, 1), USE)",
    ),
    (
        "func go<T>(_ h: Maybe<T>, _ f: (T) -> Int) -> Int { match h { case .one(x) => f(x)\n case .none => 0 } }",
        "go(value, USE)",
    ),
    (
        "func go<S: Source>(_ s: S, _ f: (S.Job) -> Int) -> Int { f(s.job()) }",
        "go(Maker(box: box), USE)",
    ),
    (
        "func go<T>(_ make: () -> T, _ f: (T) -> Int) -> Int { f(make()) }",
        "go({ job }, USE)",
    ),
    (
        "func go<T>(_ h: Bag<T>, _ f: (T) -> Int) -> Int { h.vs.map(f).count }",
        "go(Bag(vs: [job]), USE)",
    ),
    (
        "func go<T>(_ h: Bag<T>, _ f: (T) -> Int) -> Int { h.vs.map { x in f(x) }.count }",
        "go(Bag(vs: [job]), USE)",
    ),
    (
        "func go<T>(_ h: Bag<T>, _ f: (T) -> Int) -> Int { for x in h.vs { return f(x) }\n return 0 }",
        "go(Bag(vs: [job]), USE)",
    ),
    (
        "func go<T>(_ h: Held<T>, _ x: T, _ f: (T) -> Int) -> Int { var y = x\n y = h.v\n return f(y) }",
        "go(Held(v: job), { 1 }, USE)",
    ),
    (
        "func one<T>(_ h: Held<T>, _ f: (T) -> Int) -> Int { f(h.v) }
         func go<T>(_ h: Held<T>, _ f: (T) -> Int) -> Int { let g = f\n return one(h, g) }",
        "go(Held(v: job), USE)",
    ),
    (
        "func go<T>(_ h: Held<T>, _ f: (T) -> Int) -> Int { let run = { () -> Int in f(h.v) }\n return run() }",
        "go(Held(v: job), USE)",
    ),
    ("", "Tag(v: job).each(USE)"),
];

fn errors(declaration: &str, call: &str) -> Vec<String> {
    let source = format!(
        "{SETUP}{declaration}
        func test(_ box: Box) -> Int {{
            let job = {{ () -> Int in spin(box) }}
            let value: Maybe<() -> Int> = .one(job)
            return {call}
        }}
        func main() {{ print(test(Box())) }}"
    );
    check_source("shared.finch", &source)
        .diagnostics
        .diagnostics()
        .iter()
        .map(|d| d.message.clone())
        .collect()
}

#[test]
fn a_function_that_shares_its_argument_stays_visible() {
    for (declaration, call) in ROUTES {
        for hidden in ["both", "{ job in both(job) }"] {
            assert_eq!(
                errors(declaration, &call.replace("USE", hidden)),
                [MESSAGE],
                "{declaration}\n{call}"
            );
        }
        // The closure may be used freely by the task that owns it.
        for local in ["{ job in job() }", "{ job in job() + job() }"] {
            assert_eq!(
                errors(declaration, &call.replace("USE", local)),
                [""; 0],
                "{declaration}\n{call}"
            );
        }
    }
}

#[test]
fn a_struct_that_is_its_own_receiver_stays_on_its_task() {
    for call in [
        "Wrap(box: box).each(bothWrap)",
        "Tag(v: Wrap(box: box)).each(bothWrap)",
    ] {
        assert_eq!(errors("", call), [MESSAGE], "{call}");
        let local = call.replace("bothWrap", "{ w in spin(w.box) }");
        assert_eq!(errors("", &local), [""; 0], "{local}");
    }
}

#[test]
fn a_local_or_a_checked_parameter_can_hold_such_a_function() {
    let relay = "func relay<T>(_ x: T, _ f: (T) -> Int) -> Int { f(x) }";
    for call in [
        "relay({ 1 }, both)",
        "[{ () -> Int in 1 }].map(both).count",
        "{ let f = both\n return f({ 1 }) }()",
        "{ var f = { (job: () -> Int) in job() }\n f = both\n return f({ 1 }) }()",
        "{ let f = if box.n == 0 { both } else { { (job: () -> Int) in job() } }\n return f({ 1 }) }()",
    ] {
        assert_eq!(errors(relay, call), [""; 0], "{call}");
    }
    let hold = "class Stage { let run: (() -> Int) -> Int }
        func one<T>(_ h: Held<T>, _ f: (T) -> Int) -> Int { f(h.v) }";
    for call in [
        "Stage(run: both).run({ 1 })",
        "{ var f = { (job: () -> Int) in job() }\n for _ in 0..<2 { _ = one(Held(v: job), f)\n f = both }\n return 1 }()",
        "{ let f = if box.n == 0 { both } else { { (job: () -> Int) in job() } }\n return one(Held(v: job), f) }()",
    ] {
        assert!(errors(hold, call).contains(&MESSAGE.to_string()), "{call}");
    }
}

/// The parameter can state the promise. The function is then an ordinary
/// value, and each closure is checked where it takes the type.
#[test]
fn a_marked_parameter_needs_no_other_proof() {
    let marked = "func pair(_ job: (() -> Int) & Send) -> Int { par let a = job()\n par let b = job()\n return a + b }
        func go<T>(_ h: Held<T>, _ f: (T) -> Int) -> Int { f(h.v) }
        class Stage { let run: ((() -> Int) & Send) -> Int }";
    for (closure, legal) in [("{ 1 }", true), ("{ spin(box) }", false)] {
        for call in [
            "{ let job: (() -> Int) & Send = CLOSURE\n return go(Held(v: job), pair) }()",
            "Stage(run: pair).run(CLOSURE)",
        ] {
            let call = call.replace("CLOSURE", closure);
            assert_eq!(errors(marked, &call).is_empty(), legal, "{call}");
        }
    }
}

/// A helper can move its callback through a tuple, a collection, a pattern
/// or a branch before calling it. The caller must still learn about it.
#[test]
fn a_helper_cannot_lose_track_of_its_callback() {
    for body in [
        "let (g, _) = (f, 1)\n return g(x)",
        "let t = (f, 1)\n return t.0(x)",
        "let g = [f][0]\n return g(x)",
        "let g = [1: f][1]!\n return g(x)",
        "match f { case let g => { return g(x) } }",
        "let g = if n == 0 { f } else { { (y: T) in 0 } }\n return g(x)",
        "return (if n == 0 { f } else { { (y: T) in 0 } })(x)",
        "var g = f\n for _ in 0..<n { g = f }\n return g(x)",
        "let run = { () -> Int in f(x) }\n return run()",
    ] {
        let relay = format!("func relay<T>(_ x: T, _ n: Int, _ f: (T) -> Int) -> Int {{ {body} }}");
        assert_eq!(
            errors(&relay, "relay({ 1 }, 0) { j in j() }"),
            [""; 0],
            "{body}"
        );
        let found = errors(&relay, "relay(job, 0, both)");
        assert!(!found.is_empty(), "{body}");
        assert!(
            found.iter().all(|m| m == MESSAGE || m.contains("across")),
            "{body}: {found:#?}"
        );
    }
}

/// A closure can reach such a function through a variable, a branch or
/// another function. It then shares its own argument.
#[test]
fn a_closure_that_calls_such_a_function_stays_visible() {
    let relay = "func call(_ w: Wrap, _ f: (Wrap) -> Int) -> Int { f(w) }
        func again(_ w: Wrap, _ f: (Wrap) -> Int) -> Int { call(w, f) }
        func lone(_ w: Wrap) -> Int { spin(w.box) }
        func go<T>(_ h: Held<T>, _ f: (T) -> Int) -> Int { f(h.v) }
        func pass(_ b: Box, _ f: (Wrap) -> Int) -> Int { go(Held(v: Wrap(box: b))) { w in call(w, f) } }
        func ask(_ w: Wrap) -> Int { let c = { (f: (Wrap) -> Int) -> Int in f(w) }\n return c(USE) }
        func each(_ ws: [Wrap]) -> Int { let c = { (f: (Wrap) -> Int) -> Int in ws.map(f).count }\n return c(USE) }";
    let held = "go(Held(v: Wrap(box: box)))";
    let start = "{ (w: Wrap) -> Int in 1 }";
    let calls = [
        format!(
            "{{ var f = USE\n if box.n == 1 {{ f = lone }}\n return {held} {{ w in f(w) }} }}()"
        ),
        format!(
            "{{ let f = if box.n == 0 {{ USE }} else {{ lone }}\n return {held} {{ w in f(w) }} }}()"
        ),
        format!("{held} {{ w in (if box.n == 0 {{ USE }} else {{ lone }})(w) }}"),
        format!(
            "{{ var f = {start}\n let c = {{ (w: Wrap) -> Int in f(w) }}\n f = USE\n return go(Held(v: Wrap(box: box)), c) }}()"
        ),
        "{ var f = USE\n if box.n == 1 { f = lone }\n return go(Held(v: [Wrap(box: box)])) { ws in ws.map(f).count } }()".to_string(),
        format!(
            "{{ let c = {{ (w: Wrap, f: (Wrap) -> Int) -> Int in f(w) }}\n return {held} {{ w in c(w, USE) }} }}()"
        ),
        format!("{held} {{ w in call(w, USE) }}"),
        format!("{held} {{ w in again(w, USE) }}"),
        "pass(box, USE)".to_string(),
        "go(Held(v: Wrap(box: box)), ask)".to_string(),
        "go(Held(v: [Wrap(box: box)]), each)".to_string(),
    ];
    for call in &calls {
        let test = |function: &str| {
            errors(
                &relay.replace("USE", function),
                &call.replace("USE", function),
            )
        };
        assert_eq!(test("bothWrap"), [MESSAGE], "{call}");
        // A harmless function takes the same routes, except for a captured
        // argument of a closure that accepts any function.
        if !call.ends_with("ask)") && !call.ends_with("each)") {
            assert_eq!(test("lone"), [""; 0], "{call}");
        }
    }
}

/// A helper can give its callback a private object. Its callers then pass
/// only functions that keep the object on the calling task.
#[test]
fn a_helper_can_call_back_with_a_private_value() {
    const HELPERS: &str = "
        trait Runner { func run(_ job: () -> Int) -> Int }
        struct Once {}
        impl Runner for Once { func run(_ job: () -> Int) -> Int { job() } }
        func lone(_ w: Wrap) -> Int { spin(w.box) }
        func one<T>(_ h: Held<T>, _ f: (T) -> Int) -> Int { f(h.v) }
        func made(_ b: Box, _ f: (Wrap) -> Int) -> Int { f(Wrap(box: b)) }
        func twice(_ w: Wrap, _ b: Box, _ f: (Wrap) -> Int) -> Int { f(w) + f(Wrap(box: b)) }
        func inside<R: Runner>(_ r: R, _ b: Box, _ f: (Wrap) -> Int) -> Int { r.run { f(Wrap(box: b)) } }
        func outer(_ b: Box, _ f: (Wrap) -> Int) -> Int { made(b, f) }
        func wrapped(_ b: Box, _ f: (Wrap) -> Int) -> Int { made(b) { w in f(w) } }
        struct Meter<DB> { let db: DB\n let box: Box }
        func again<DB>(_ db: DB, _ b: Box, _ f: (Meter<DB>) -> Int) -> Int { f(Meter(db: db, box: b)) }";
    for call in [
        "made(box, USE)",
        "twice(Wrap(box: box), box, USE)",
        "inside(Once(), box, USE)",
        "outer(box, USE)",
        "wrapped(box, USE)",
        "made(box) { w in one(Held(v: w), USE) }",
        "made(box) { w in made(w.box, USE) }",
    ] {
        let test = |function: &str| errors(HELPERS, &call.replace("USE", function));
        for local in ["lone", "{ w in spin(w.box) }", "{ w in lone(w) + lone(w) }"] {
            assert_eq!(test(local), [""; 0], "{call} with {local}");
        }
        for sharing in [
            "bothWrap",
            "{ w in bothWrap(w) }",
            "{ w in both { spin(w.box) } }",
        ] {
            assert!(!test(sharing).is_empty(), "{call} with {sharing}");
        }
        assert!(test("bothWrap").iter().all(|m| m == MESSAGE), "{call}");
    }
    assert_eq!(
        errors(
            HELPERS,
            "again(Wrap(box: box), box) { m in lone(m.db) + spin(m.box) }"
        ),
        [""; 0]
    );
    assert_eq!(
        errors(
            HELPERS,
            "again(1, box) { m in par let a = spin(m.box)\n return a }"
        )
        .len(),
        1
    );
}

/// Only a part that needs a proof says anything about the value it came from.
#[test]
fn a_part_that_can_be_sent_leaves_its_source_behind() {
    const PARTS: &str = "
class Rounds { var left: Int = 2 }
impl Rounds { func again() -> Rounds { Rounds() } }
impl Cursor for Rounds { func next() -> Int? { if self.left == 0 { return nil }\n self.left -= 1\n return .some(self.left) } }
func other(_ job: (() -> Int) & Send) -> Int { par let a = job()\n return a }
func loops(_ r: Rounds) -> Int { var all = 0\n for i in r.again() { all += other { i * 2 } }\n return all }
func splits(_ pair: (Int, Box)) -> Int { let (i, _) = pair\n return other { i * 2 } }
";
    for call in ["loops(Rounds())", "splits((3, box))"] {
        assert_eq!(errors(PARTS, call), Vec::<String>::new(), "{call}");
    }
    const JOBS: &[(&str, &str)] = &[
        (
            "func go(_ all: [() -> Int]) -> Int { for job in all { par let a = job()\n return a }\n return 0 }",
            "go([job])",
        ),
        (
            "func go(_ pair: (() -> Int, Int)) -> Int { let (job, _) = pair\n par let a = job()\n return a }",
            "go((job, 1))",
        ),
        (
            "func go(_ pair: (Box, Int)) -> Int { let (box, _) = pair\n par let a = spin(box)\n return a + box.n }",
            "go((box, 1))",
        ),
    ];
    for (declaration, call) in JOBS {
        let found = errors(declaration, call);
        assert!(
            found.iter().any(|e| e.contains("cannot share")),
            "{declaration}: {found:?}"
        );
    }
}
