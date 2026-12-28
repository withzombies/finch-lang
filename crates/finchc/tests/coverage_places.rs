//! The marks of `finch test --coverage` against a second opinion: a small
//! evaluator that runs random programs line by line.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;

use finch_mir::{LowerOptions, lower_marked_package, lower_typed_package};
use finch_sema::{ImportGraph, PackageInput, SemaConfig, check_loaded_package_for};
use finch_syntax::places::{self, MarkUse, Marks, Place, PlaceKind};

/// The places of a program and which of them it came to.
fn run(source: &str, optimize: bool) -> Vec<(Place, bool)> {
    let input = PackageInput::single_file("app.finch", source);
    let config = SemaConfig::default();
    let (loaded, package, bag) = check_loaded_package_for(&input, config, ImportGraph::Production);
    assert!(!bag.has_errors(), "{source}\n{:?}", bag.diagnostics());
    let file = loaded.written_files(&input.package_name).next().unwrap();
    let (found, anchors) = places::find(&loaded.source_map, file, MarkUse::Tell).unwrap();
    let mut marks = Marks::default();
    marks.add(&found, &anchors);
    let options = LowerOptions {
        optimize,
        ..LowerOptions::default()
    };
    let mir = lower_marked_package(&package, &options, Some(&marks)).unwrap();
    let ran = finch_interp::run(mir.as_module(), &finch_interp::Options::default());
    assert_eq!(ran.status, Ok(0), "{source}\n{:?}", ran.status);
    let plain = lower_typed_package(&package, &options).unwrap();
    let plain = finch_interp::run(plain.as_module(), &finch_interp::Options::default());
    assert_eq!((plain.stdout, plain.marks.len()), (ran.stdout, 0));
    let numbered = (0..).zip(found.places);
    numbered
        .map(|(number, place)| (place, ran.marks.contains(&number)))
        .collect()
}

enum Test {
    /// `n % of < below`
    Less {
        of: i64,
        below: i64,
    },
    /// The line of the right side.
    And(Box<Test>, u32, Box<Test>),
    Or(Box<Test>, u32, Box<Test>),
}

/// Each statement begins at a line of its own.
struct Step(u32, Kind);

enum Kind {
    Count,
    If(Test, Vec<Step>, Option<Vec<Step>>),
    Guard(Test, Vec<Step>),
    For(Vec<Step>),
    /// Ends when `n` is larger.
    Endless(i64, Vec<Step>),
    Match(Vec<Vec<Step>>),
    /// The line of the default.
    Default(u32),
    Try,
    Return,
    Break,
    Continue,
}

/// Writes a random program and remembers what stands where.
struct Writer {
    random: u64,
    source: String,
    line: u32,
}

impl Writer {
    fn number(&mut self, below: u64) -> u64 {
        self.random ^= self.random << 13;
        self.random ^= self.random >> 7;
        self.random ^= self.random << 17;
        self.random % below
    }

    /// Add a line and return its number.
    fn write(&mut self, text: &str) -> u32 {
        self.source.push_str(text);
        self.source.push('\n');
        self.line += 1;
        self.line
    }

    fn test(&mut self, depth: u32) -> Test {
        let kind = self.number(5);
        if depth == 0 || kind < 3 {
            let of = 2 + self.number(4);
            let below = self.number(of + 1);
            self.source.push_str(&format!("n % {of} < {below}"));
            return Test::Less {
                of: of as i64,
                below: below as i64,
            };
        }
        self.source.push('(');
        let left = Box::new(self.test(depth - 1));
        let line = 1 + self.write(if kind == 3 { " &&" } else { " ||" });
        let right = Box::new(self.test(depth - 1));
        self.source.push(')');
        if kind == 3 {
            Test::And(left, line, right)
        } else {
            Test::Or(left, line, right)
        }
    }

    fn block(&mut self, depth: u32, in_loop: bool) -> Vec<Step> {
        let count = 1 + self.number(3);
        let mut steps: Vec<_> = (0..count).map(|_| self.step(depth, in_loop)).collect();
        // Nothing can stand after one of these.
        let (text, kind) = match self.number(6) {
            0 => ("return .ok(n)", Kind::Return),
            1 if in_loop => ("break", Kind::Break),
            2 if in_loop => ("continue", Kind::Continue),
            _ => return steps,
        };
        steps.push(Step(self.write(text), kind));
        steps
    }

    fn step(&mut self, depth: u32, in_loop: bool) -> Step {
        let line = self.line + 1;
        let choice = if depth == 0 { 0 } else { self.number(11) };
        let kind = match choice {
            1 | 2 => {
                self.source.push_str("if ");
                let test = self.test(2);
                self.write(" {");
                let then = self.block(depth - 1, in_loop);
                let other = (choice == 1).then(|| {
                    self.write("} else {");
                    self.block(depth - 1, in_loop)
                });
                self.write("}");
                Kind::If(test, then, other)
            }
            3 => {
                self.source.push_str("guard ");
                let test = self.test(1);
                self.write(" else {");
                let mut steps = self.block(depth - 1, in_loop);
                if !matches!(
                    steps.last(),
                    Some(Step(_, Kind::Return | Kind::Break | Kind::Continue))
                ) {
                    steps.push(Step(self.write("return .ok(n)"), Kind::Return));
                }
                self.write("}");
                Kind::Guard(test, steps)
            }
            4 => {
                self.write("for _ in 0..<3 {");
                let body = self.block(depth - 1, true);
                self.write("}");
                Kind::For(body)
            }
            5 => {
                let most = self.number(20) as i64;
                self.write("while true {");
                let mut body = vec![Step(self.write("n += 1"), Kind::Count)];
                let head = self.write(&format!("if n > {most} {{"));
                let leave = Step(self.write("break"), Kind::Break);
                self.write("}");
                body.push(Step(head, Kind::Count));
                body.push(leave);
                body.extend(self.block(depth - 1, true));
                self.write("}");
                Kind::Endless(most, body)
            }
            6 => {
                self.write("match n % 3 {");
                let arms = ["case 0 => {", "case 1 => {", "case _ => {"].map(|head| {
                    self.write(head);
                    let steps = self.block(depth - 1, in_loop);
                    self.write("}");
                    steps
                });
                self.write("}");
                Kind::Match(arms.into())
            }
            7 | 8 => {
                self.write("n += even(n) ??");
                Kind::Default(self.write("7"))
            }
            9 => {
                self.write("n += small(n)?");
                Kind::Try
            }
            _ => {
                self.write("n += 1");
                Kind::Count
            }
        };
        Step(line, kind)
    }
}

#[derive(PartialEq)]
enum End {
    Next,
    Break,
    Continue,
    Return,
}

/// Runs what [`Writer`] wrote.
#[derive(Default)]
struct Evaluator {
    n: i64,
    lines: BTreeSet<u32>,
    /// Ways without code, by the line that decides.
    ways: BTreeSet<(u32, &'static str)>,
}

impl Evaluator {
    fn test(&mut self, test: &Test) -> bool {
        match test {
            Test::Less { of, below } => self.n % of < *below,
            Test::And(left, line, right) => self.test(left) && self.right(*line, right),
            Test::Or(left, line, right) => self.test(left) || self.right(*line, right),
        }
    }

    fn right(&mut self, line: u32, test: &Test) -> bool {
        self.lines.insert(line);
        self.test(test)
    }

    fn block(&mut self, steps: &[Step]) -> End {
        for step in steps {
            let end = self.step(step);
            if end != End::Next {
                return end;
            }
        }
        End::Next
    }

    fn step(&mut self, Step(line, kind): &Step) -> End {
        self.lines.insert(*line);
        match kind {
            Kind::Count => self.n += 1,
            Kind::If(test, then, other) => {
                if self.test(test) {
                    return self.block(then);
                }
                match other {
                    Some(other) => return self.block(other),
                    None => _ = self.ways.insert((*line, "past")),
                }
            }
            Kind::Guard(test, leave) => {
                if !self.test(test) {
                    return self.block(leave);
                }
            }
            Kind::For(body) => {
                for _ in 0..3 {
                    match self.block(body) {
                        End::Next | End::Continue => {}
                        End::Break => break,
                        End::Return => return End::Return,
                    }
                }
            }
            Kind::Endless(most, body) => loop {
                let [first, head, leave, rest @ ..] = &body[..] else {
                    panic!("a loop without its end");
                };
                self.step(first);
                self.lines.insert(head.0);
                if self.n > *most {
                    self.step(leave);
                    break;
                }
                self.ways.insert((head.0, "past"));
                match self.block(rest) {
                    End::Next | End::Continue => {}
                    End::Break => break,
                    End::Return => return End::Return,
                }
            },
            Kind::Match(arms) => return self.block(&arms[(self.n % 3) as usize]),
            Kind::Default(line) => {
                self.n += if self.n % 2 == 0 {
                    2
                } else {
                    self.lines.insert(*line);
                    7
                };
            }
            Kind::Try => {
                if self.n % 7 == 5 {
                    self.ways.insert((*line, "error"));
                    return End::Return;
                }
                self.n += 1;
            }
            Kind::Return => return End::Return,
            Kind::Break => return End::Break,
            Kind::Continue => return End::Continue,
        }
        End::Next
    }
}

const REST: &str = "func main() {
    for a in 0..<3 {
        match f(a) {
            case .ok(let n) => print(n)
            case .err(let why) => print(why)
        }
    }
}
func even(_ n: Int) -> Int? { if n % 2 == 0 { .some(2) } else { nil } }
func small(_ n: Int) -> Result<Int, String> { if n % 7 == 5 { .err(\"five\") } else { .ok(1) } }
";

#[test]
fn a_program_marks_the_places_that_it_comes_to() {
    let (mut reached, mut missed) = (0, 0);
    let mut kinds = BTreeSet::new();
    for seed in 1..=100 {
        let mut writer = Writer {
            random: 0x9E37_79B9_7F4A_7C15_u64.wrapping_mul(seed),
            source: String::new(),
            line: 0,
        };
        writer.write("func f(_ a: Int) -> Result<Int, String> {");
        writer.write("var n = a");
        let steps = writer.block(4, false);
        let end = writer.write("return .ok(n)");
        writer.write("}");
        let source = writer.source + REST;
        let mut known = Evaluator::default();
        for a in 0..3 {
            known.n = a;
            known.lines.extend([1, 2]);
            if known.block(&steps) == End::Next {
                known.lines.insert(end);
            }
        }
        for optimize in [false, true] {
            let found = run(&source, optimize);
            for (place, is_reached) in &found {
                let is_reached = *is_reached;
                if let Some(parent) = place.parent.filter(|_| is_reached) {
                    let (parent, came) = &found[parent as usize];
                    assert!(came, "seed {seed}: {place:?} without {parent:?}\n{source}");
                }
                if place.first > end {
                    continue;
                }
                let way = match place.kind {
                    PlaceKind::PastIf => "past",
                    PlaceKind::Error => "error",
                    _ => "",
                };
                let mut expected: BTreeSet<_> = place
                    .lines
                    .iter()
                    .map(|line| known.lines.contains(line))
                    .collect();
                if !way.is_empty() {
                    expected.insert(known.ways.contains(&(place.decided.0, way)));
                }
                assert_eq!(
                    expected,
                    BTreeSet::from([is_reached]),
                    "seed {seed}, optimize {optimize}: {place:?}\n{source}"
                );
                *(if is_reached {
                    &mut reached
                } else {
                    &mut missed
                }) += 1;
                kinds.insert(place.kind.unreached().to_owned() + &format!("{:?}", place.kind));
            }
        }
    }
    // Both answers are common, and every form that the writer knows came up.
    assert!(reached > 1_000 && missed > 1_000, "{reached} {missed}");
    assert_eq!(kinds.len(), 11, "{kinds:?}");
}
