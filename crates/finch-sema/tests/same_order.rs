//! A hash map has another order each time. None of these orders may reach the
//! typed program, because the ids in it name functions and decide their order.

#![allow(clippy::unwrap_used)]

use finch_sema::check_source;

const PROGRAM: &str = r#"import collections

struct Scores { let points: [String: Int] = [:] }
impl Keyed for Scores {
    func get(_ name: String) -> Int? { self.points[name] }
    func updating(_ name: String, _ change: (Int?) -> Int) -> Scores {
        var points = self.points
        points[name] = change(points[name])
        return self.copy(points: points)
    }
    func removing(_ name: String) -> Scores { self.copy(points: self.points.removing(name)) }
}
trait Sized { var count: Int
    var limit: Int }
trait Named: Sized { func name() -> String }
struct Nest { let eggs: [Int]
    let limit: Int = 3
    var count: Int { self.eggs.count } }
struct Bird { let name: String = "Wren"
    let nest: Nest = Nest(eggs: []) }
struct Flock { let birds: [Bird] = []
    let limit: Int = 7
    var count: Int { self.birds.count } }
class Keeper { let flock: Flock = Flock()
    var visits: [String: [Int]] = [:] }
class Warden { var keepers: [Keeper] = [] }
enum Visit { case none
    case some(times: Int = 2, by: String = "Ada") }
impl Sized for Nest {}
impl Sized for Flock {}
impl Named for Flock { func name() -> String { "flock" } }
func total<T: Named>(_ item: T) -> Int { item.count + item.limit + item.name().count }
func twice(_ first: () -> Int, _ second: () -> Int, limit: Int = 4) -> Int { first() + second() + limit }
func main() {
    let keeper = Keeper()
    var scores = Scores()
    scores["Ada"] = match scores["Ada"] {
        case .some(old) => { let a = old + 1
            let b = a + 1
            let c = b + 1
            let d = c + 1
            a + b + c + d }
        case .none => 0
    }
    print(total(Flock()) + twice({ scores.points.count }, { keeper.visits.count }))
}
"#;

#[test]
fn a_program_has_the_same_types_and_ids_each_time() {
    let typed = || {
        let sema = check_source("main.finch", PROGRAM);
        assert!(sema.is_ok(), "{:#?}", sema.diagnostics.diagnostics());
        let package = sema.package;
        let mut names: Vec<_> = package.def_names.into_iter().collect();
        names.sort();
        format!("{names:?}\n{:?}", package.modules)
    };
    let first = typed();
    for _ in 0..10 {
        assert!(typed() == first, "the ids or the order have changed");
    }
}

/// Each of these mistakes is found in a table of declarations.
#[test]
fn a_faulty_program_gets_the_same_errors_each_time() {
    let source = r#"
struct Hidden { let a: Int }
pub struct A { pub let a: Hidden }
pub struct B { pub let a: Hidden }
pub enum C { case one(Hidden) }
pub func d(_ a: Hidden) -> Hidden { a }
pub trait E { func e(_ a: Hidden) }
class F { weak var f: Int? }
class G { weak var g: String? }
struct H { let h: Int = "one" }
struct I { let i: Int = "two" }
func same<T: Loud & Quiet>(_ a: T) { a.speak() }
trait Loud { func speak() }
trait Quiet { func speak() }
struct J { let k: K }
struct K { let l: L }
struct L { let j: J }
"#;
    let found = || format!("{:?}", check_source("main.finch", source).diagnostics);
    let first = found();
    assert!(first.matches("Error").count() > 8, "{first}");
    for _ in 0..10 {
        assert_eq!(found(), first);
    }
}

/// The first two values differ. Only a call at runtime can compare the others.
#[test]
fn the_first_pair_decides_whether_a_constant_can_compare_dictionaries() {
    let program = |first: &str| {
        format!(
            "struct Odd {{ let n: Int }}
impl Equatable for Odd {{ func equals(_ other: Odd) -> Bool {{ self.n % 2 == other.n % 2 }} }}
let odd: Odd? = .some(Odd(n: 1))
let birds: [Int: Odd?] = [1: {first}, 2: odd, 3: odd, 4: odd]
let same = birds == [1: odd, 2: odd, 3: odd, 4: odd]
func main() {{ print(same) }}"
        )
    };
    for _ in 0..10 {
        let differs = check_source("main.finch", program("nil"));
        assert!(differs.is_ok(), "{:?}", differs.diagnostics);
        assert!(!check_source("main.finch", program("odd")).is_ok());
    }
}
