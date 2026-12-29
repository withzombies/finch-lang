use std::fmt::Write as _;

use finch_diagnostics::{DiagnosticBag, SourceMap};

use super::{FilePlaces, MarkUse, PlaceKind, find};
use crate::parse_source;

fn places(source: &str) -> FilePlaces {
    places_for(source, MarkUse::Tell)
}

fn places_for(source: &str, mark_use: MarkUse) -> FilePlaces {
    let mut sources = SourceMap::new();
    let id = sources.add_file("app.finch", source);
    let mut bag = DiagnosticBag::new();
    let ast = parse_source(id, source, &mut bag);
    assert!(!bag.has_errors(), "{:?}", bag.diagnostics());
    let (places, anchors) = find(&sources, &ast, mark_use).unwrap();
    for number in 0..places.places.len() {
        let is_marked = |(_, of): &(_, u32)| *of as usize == number;
        assert!(anchors.iter().any(is_marked), "{number}");
    }
    places
}

/// One line for each place: its depth, lines, kind and text.
fn shown(source: &str) -> String {
    let places = places(source).places;
    let mut out = String::new();
    for place in &places {
        let mut depth = 0;
        let mut around = place.parent;
        while let Some(parent) = around {
            depth += 1;
            around = places[parent as usize].parent;
        }
        let (first, last) = (place.first, place.last);
        let text = place.text.split_whitespace().collect::<Vec<_>>().join(" ");
        let indent = "  ".repeat(depth);
        writeln!(out, "{indent}{first}-{last} {:?} {text}", place.kind).unwrap();
    }
    out
}

#[track_caller]
fn check(source: &str, expected: &str) {
    let shown = shown(source);
    assert!(shown == expected, "{shown}");
}

#[test]
fn declarations_with_a_body_have_a_place() {
    check(
        "pub func one() -> Int {
    1
}

struct Point {
    let x: Int = 3
    var double: Int { self.x * 2 }
}

impl Point {
    static let zero = 4
    init(_ x: Int) { self.x = x }
    pub func moved(by step: Int = 2) -> Int { self.x + step }
}

trait Named {
    func name() -> String
    var size: Int { 1 }
}

@Test
func isNoPlace() { if true { print(1) } }
",
        "1-3 Function func one
7-7 Function var Point.double
12-12 Function init of Point
13-13 Function func Point.moved
18-18 Function var Named.size
",
    );
}

#[test]
fn a_branch_that_leaves_gives_the_rest_to_the_other_one() {
    check(
        "func f(_ a: Int) -> Int {
    if a > 1 {
        return 1
    }
    if a > 0 { print(1) } else { print(2) }
    guard a < 0 else { return 2 }
    print(3)
    return 4
}
",
        "1-9 Function func f
  3-3 Then if a > 1
  5-8 PastIf if a > 1
    5-5 Then if a > 0
    5-5 Else if a > 0
    6-6 Else guard a < 0
    7-8 Rest guard a < 0
",
    );
}

#[test]
fn an_operator_that_can_skip_its_right_side_has_a_place() {
    check(
        "func f(_ a: Int?, _ s: Point?) -> Bool {
    let b = a ?? 1
    let c = s?.x
    let d = s?.moved(by: a ?? 2)
    return b == 1 &&
        c == nil || d == nil
}
",
        "1-7 Function func f
  2-2 AfterNil a ??
  3-3 Chain s?.x
  3-3 PastChain s?.x
  4-4 Chain s?.moved
    4-4 AfterNil a ??
  4-4 PastChain s?.moved
  6-6 AfterAnd b == 1 &&
  6-6 AfterOr b == 1 && c == nil ||
",
    );
}

/// A test that misses `b` also misses what needs `b`, and one entry is enough.
#[test]
fn what_needs_a_right_side_is_inside_it() {
    check(
        "func f(_ a: Bool, _ b: Bool, _ c: Int?) {
    let d = a || b || a
    if a && !(b || d) { print(1) } else { print(2) }
    if a && b || d { print(3) } else { print(4) }
    let e = c ?? c ?? 1
    guard !(a || b) else { return }
    print(e)
}
",
        "1-8 Function func f
  2-2 AfterOr a ||
    2-2 AfterOr a || b ||
  3-3 AfterAnd a &&
    3-3 AfterOr b ||
      3-3 Then if a && !(b || d)
  3-3 Else if a && !(b || d)
  4-4 AfterAnd a &&
  4-4 AfterOr a && b ||
  4-4 Then if a && b || d
    4-4 Else if a && b || d
  5-5 AfterNil c ??
    5-5 AfterNil c ??
  6-6 AfterOr a ||
  6-6 Else guard !(a || b)
    7-7 Rest guard !(a || b)
",
    );
}

#[test]
fn an_early_return_of_an_error_and_what_follows_have_places() {
    check(
        "func f() -> Result<Int, Oops> {
    let a = g(h()?)?
    let c = { x in x + 1 }
    par let b = g(a)?
    print(1)
    print(2)
    return .ok(c(b))
}
",
        "1-8 Function func f
  2-2 Error h()?
  2-2 Error g(h()?)?
  3-7 Rest let a = g(h()?)?
    3-3 Closure { x in x + 1 }
    4-4 Error g(a)?
    5-7 Rest par let b = g(a)?
      6-7 Rest print(1)
        7-7 Rest print(2)
",
    );
}

#[test]
fn arms_and_loops_have_places() {
    check(
        "func f(_ a: Int) -> Int {
    for i in 0..<a {
        if i == 3 { break }
        print(i)
    }
    while true {
        if a == 2 { break }
        if a == 3 { return 1 }
    }
    while a == 4 { return 7 }
    match a {
        case 1 => { return 1 }
        case 2 if a > 3 || a < 0 => print(2)
        case _ => return9()
    }
    print(4)
    while true { print(5) }
}
",
        "1-18 Function func f
  3-4 Loop for i in 0..<a
    3-3 Then if i == 3
    4-4 PastIf if i == 3
  7-7 Then if a == 2
  8-8 PastIf if a == 2
    8-8 Then if a == 3
    8-8 PastIf if a == 3
  10-17 Rest while true
    10-10 Loop while a == 4
    11-17 Rest while a == 4
      12-12 Arm case 1
      13-13 AfterOr a > 3 ||
      13-13 Arm case 2 if a > 3 || a < 0
      14-14 Arm case _
      16-17 Rest match a
",
    );
}

#[test]
fn a_comment_allows_a_place() {
    let source = "func f(_ a: Int) -> Int {
    match a {
        // Only on a full disk.
        // finch-coverage: allow(untested)
        case 1 => a + 1
        case _ => 2
    }
}

// finch-coverage: allow(all)
func g(_ a: Int) -> Int { if a > 1 { 3 } else { 4 } }
";
    let places = places(source).places;
    let allowed = places.iter().filter(|place| place.is_allowed);
    let allowed: Vec<_> = allowed.map(|place| (place.first, place.kind)).collect();
    let of = [PlaceKind::Function, PlaceKind::Then, PlaceKind::Else];
    let mut expected = vec![(5, PlaceKind::Arm)];
    expected.extend(of.map(|kind| (11, kind)));
    assert_eq!(allowed, expected);
}

/// A line belongs to the smallest place around its code.
#[test]
fn only_lines_with_code_belong_to_a_place() {
    let source = "func f(
    _ a: Int,
) -> Int {
    // A comment.
    let b = [
        a,
        a + 1
    ]

    if a > 1 {
        print(1)
    } else {
        print(b.count)
    }
    return a
}
";
    let places = places(source).places;
    let lines: Vec<_> = places.iter().map(|place| place.lines.clone()).collect();
    assert_eq!(lines, [vec![1, 5, 6, 7, 10, 15], vec![11], vec![13]]);
}

/// `finch fuzz` learns from the way through a test, and coverage does not ask for it.
#[test]
fn only_a_program_that_counts_has_places_in_its_tests() {
    let text = "func one() {}\n@Test\nfunc two() { if true { one() } }\n";
    let names = |mark_use| places_for(text, mark_use).places.len();
    assert_eq!(names(MarkUse::Tell), 1);
    assert!(names(MarkUse::Count) > 2);
}
