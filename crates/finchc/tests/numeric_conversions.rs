//! Every Finch integer fits inside a Rust i128. Compute representability and
//! the low-bit result independently of Finch's conversion implementation.

#![allow(clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;
use std::fmt::Write;
use std::os::unix::process::ExitStatusExt;
use std::process::Command;
use std::time::Duration;

pub mod common;

fn kinds() -> impl Iterator<Item = (String, i128, i128)> {
    ["", "8", "16", "32", "64"].into_iter().flat_map(|suffix| {
        let width = suffix.parse::<u32>().unwrap_or(64);
        let half = 1_i128 << (width - 1);
        [
            (format!("Int{suffix}"), -half, half - 1),
            (format!("UInt{suffix}"), 0, half * 2 - 1),
        ]
    })
}

#[test]
fn literals_in_patterns_and_expressions_must_fit_before_lowering() {
    for (kind, min, max) in kinds() {
        for literal in [
            (min - 1).to_string(),
            (max + 1).to_string(),
            i128::MIN.to_string(),
            u128::MAX.to_string(),
        ] {
            for source in [
                format!("func value() -> {kind} {{ {literal} }}"),
                format!("let value: {kind} = {literal}\nfunc main() {{ print(value) }}"),
                format!(
                    "func check(_ n: {kind}) -> Bool {{ match n {{ case {literal} => true case _ => false }} }}"
                ),
            ] {
                let result = finch_sema::check_source("literal.finch", &source);
                let diagnostics = result.diagnostics.diagnostics();
                assert_eq!(
                    result.diagnostics.error_count(),
                    1,
                    "{source}\n{diagnostics:?}"
                );
                assert!(
                    diagnostics.iter().any(|d| {
                        d.code.is_some_and(|c| c.as_str() == "E0347")
                            && d.primary_span().and_then(|s| source.get(s.range()))
                                == Some(literal.as_str())
                    }),
                    "{source}\n{diagnostics:?}"
                );
            }
        }
    }
}

#[test]
fn valid_extremes_survive_constant_evaluation_and_pattern_matching() {
    let mut source = String::new();
    let mut main = String::from("func main() {\n");
    for (kind, min, max) in kinds() {
        writeln!(
            source,
            r#"let low{kind}: {kind} = {min}
func classify{kind}(_ n: {kind} = {max}) -> Int {{
    match n {{
        case {min} => 1
        case {max} => 2
        case _ => 3
    }}
}}"#
        )
        .expect("generate classifier");
        writeln!(
            main,
            r#"    precondition(low{kind} == {kind}.min)
    precondition(classify{kind}(low{kind}) == 1)
    precondition(classify{kind}() == 2)
    precondition(classify{kind}({kind}.max) == 2)
    precondition(classify{kind}(1) == 3)"#
        )
        .expect("generate boundary checks");
    }
    source.push_str(&main);
    source.push_str("}\n");
    for release in [false, true] {
        let (dir, bin) = common::build_finch_profile("literal_limits", &source, release);
        let output = common::run_bounded(
            Command::new(bin).current_dir(dir.path()),
            Duration::from_secs(15),
        );
        assert!(output.status.success(), "release={release}, {output:?}");
    }
}

/// Walk windows at both ends of each type, and across 2^63. Rust computes
/// what every form of the walk must yield.
#[test]
fn ranges_of_every_integer_type_are_walked_up_to_their_limits() {
    let list = |values: Vec<i128>| format!("{values:?}");
    let mut source = String::from(
        "import ranges\nimport streams\n\
         func text<T: Display>(_ items: [T]) -> String { f\"[{items.map { n in f\"{n}\" }.join(\", \")}]\" }\n\
         func collect<S: Sequence>(_ source: S) -> [S.Item] {\n    var items: [S.Item] = []\n    \
         for item in source { items = items.appending(item) }\n    return items\n}\n",
    );
    let mut main = String::from("func main() {\n");
    let mut expected = Vec::new();
    for (kind, min, max) in kinds() {
        for operator in ["...", "..<"] {
            writeln!(
                source,
                r#"func walk{kind}{name}(_ low: {kind}, _ high: {kind}) {{
    let range = low{operator}high
    var seen: [{kind}] = []
    for n in range {{ seen = seen.appending(n) }}
    let cursor = range.iter()
    var pulled: [{kind}] = []
    while let n = cursor.next() {{ pulled = pulled.appending(n) }}
    precondition(cursor.next().isNone && pulled == seen && collect(range) == seen)
    precondition(range.view().toArray() == seen && range.stream().toArray() == seen)
    precondition(range.reversed().reversed().toArray() == seen)
    precondition(range.stream().parMapOrdered {{ n in n }}.toArray() == seen)
    precondition(streams.chain(range, low..<low).toArray() == seen)
    precondition(streams.merge([range]).toArray() == seen)
    let edges = f"{{range.contains(low)}} {{range.contains(high)}} {{range.isEmpty}}"
    print(f"{{text(seen)}} {{range.exactCount()!r}} {{edges}}")
    print(f"{{text(range.reversed().toArray())}} {{text(range.view().stepBy(2).toArray())}}")
}}"#,
                name = if operator == "..." { "Closed" } else { "Open" },
            )
            .expect("generate walk");
        }
        let half = 1_i128 << 63;
        let mut windows = vec![(min, min + 3), (max - 3, max), (max, max), (max, min)];
        if max > half {
            windows.push((half - 2, half + 1));
        }
        for (low, high) in windows {
            for (name, end) in [("Closed", high + 1), ("Open", high)] {
                writeln!(main, "    walk{kind}{name}({low}, {high})").expect("generate call");
                let all: Vec<_> = (low..end).collect();
                expected.push(format!(
                    "{} some({}) {} {} {}",
                    list(all.clone()),
                    all.len(),
                    all.contains(&low),
                    all.contains(&high),
                    all.is_empty()
                ));
                expected.push(format!(
                    "{} {}",
                    list(all.iter().rev().copied().collect()),
                    list(all.iter().step_by(2).copied().collect())
                ));
            }
        }
        writeln!(
            main,
            "    print(f\"{{({kind}.min...{kind}.max).exactCount()!r}}\")"
        )
        .expect("generate count");
        expected.push(match i64::try_from(max - min + 1) {
            Ok(count) => format!("some({count})"),
            Err(_) => "nil".to_owned(),
        });
    }
    source.push_str(&main);
    source.push_str("}\n");
    for release in [false, true] {
        let (dir, bin) = common::build_finch_profile("range_walks", &source, release);
        let output = common::run_bounded(
            Command::new(bin).current_dir(dir.path()),
            common::PROGRAM_LIMIT,
        );
        assert!(output.status.success(), "release={release}, {output:?}");
        let text = String::from_utf8(output.stdout).expect("UTF-8 output");
        assert_eq!(
            text.lines().collect::<Vec<_>>(),
            expected,
            "release={release}"
        );
    }
}

/// The `String` loop once compiled and released memory that it did not own.
#[test]
fn walking_a_range_without_a_next_value_is_rejected_at_the_range() {
    const POINT: &str = "struct Point: Equatable, Debug { let x: Int }\n";
    for (range, element) in [
        (r#""a"..."c""#, "String"),
        (r#""a"..<"c""#, "String"),
        ("0.5...2.0", "Float64"),
        ("false...true", "Bool"),
        ("Point(x: 1)...Point(x: 3)", "Point"),
        ("low...high", "T"),
    ] {
        for (body, marked) in [
            (
                format!("for n in {range} {{ let _ = n }}"),
                range.to_owned(),
            ),
            (format!("let _ = ({range}).iter()"), range.to_owned()),
            (format!("let _ = ({range}).view()"), range.to_owned()),
            (format!("let _ = ({range}).reversed()"), range.to_owned()),
            (
                format!("({range}).withCursor {{ it in }}"),
                range.to_owned(),
            ),
            (
                format!("let _ = ({range}).stream()"),
                format!("({range}).stream()"),
            ),
            (
                format!("let _ = ({range}).exactCount()"),
                format!("({range}).exactCount()"),
            ),
            (format!("walk({range})"), format!("walk({range})")),
            (
                format!("let _ = streams.merge({range}, {range})"),
                format!("streams.merge({range}, {range})"),
            ),
            (
                format!("let _ = ranges.take({range}, 1)"),
                format!("ranges.take({range}, 1)"),
            ),
            (
                format!(
                    "let _ = ranges.{}({range})",
                    if range.contains("..<") {
                        "halfOpenView"
                    } else {
                        "closedView"
                    }
                ),
                format!("({range})"),
            ),
        ] {
            let source = format!(
                "import ranges\nimport streams\n{POINT}func walk<S: Iterable>(_ source: S) {{}}\n\
                 func test<T: Display & Send>(low: T, high: T) {{ {body} }}\n"
            );
            let result = finch_sema::check_source("range.finch", &source);
            let errors: Vec<_> = result
                .diagnostics
                .diagnostics()
                .iter()
                .filter(|d| d.is_error())
                .collect();
            let [error] = errors.as_slice() else {
                panic!("{source}\n{errors:?}");
            };
            assert_eq!(error.code.map(|c| c.as_str()), Some("E0334"), "{source}");
            assert!(
                error.message.contains("cannot be walked")
                    && error.message.contains(&format!("Range<{element}>")),
                "{source}\n{error:?}"
            );
            let at = error
                .primary_span()
                .and_then(|span| source.get(span.range()));
            assert!(
                at.is_some_and(|at| at.contains(&marked)),
                "{source}\n{at:?}"
            );
        }
    }
}

#[test]
fn contains_takes_the_element_type_of_a_range() {
    let source = r#"
struct Version: Equatable, Debug { let major: Int }
impl Comparable for Version {
    func compare(to other: Version) -> Ordering { self.major.compare(to: other.major) }
}
func inside<T: Comparable>(_ range: ClosedRange<T>, _ value: T) -> Bool { range.contains(value) }
func main() {
    let names = "ab"..."cd"
    print(f"{names.contains("ab")} {names.contains("cd")} {names.contains("ce")} {("a"..<"c").contains("c")}")
    let shares = 0.25...0.75
    let nan = 0.0 / 0.0
    print(f"{shares.contains(0.25)} {shares.contains(0.75)} {(0.25..<0.75).contains(0.75)}")
    print(f"{shares.contains(nan)} {(nan...1.0).contains(0.5)} {(0.0...nan).contains(0.5)}")
    let versions = Version(major: 2)..<Version(major: 4)
    print(f"{versions.contains(Version(major: 3))} {versions.contains(Version(major: 4))}")
    print(f"{inside("a"..."c", "b")} {inside(1...3, 4)}")
}
"#;
    let expected =
        "true true false false\ntrue true false\nfalse false false\ntrue false\ntrue false\n";
    for release in [false, true] {
        let (dir, bin) = common::build_finch_profile("range_contains", source, release);
        let output = common::run_bounded(
            Command::new(bin).current_dir(dir.path()),
            Duration::from_secs(15),
        );
        assert!(output.status.success(), "release={release}, {output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
    }
    for (body, code, at) in [
        (r#"("a"..."c").contains(2)"#, "E0371", "2"),
        (
            "(Set.from([1])...Set.from([2])).contains(Set.from([1]))",
            "E0369",
            "(Set.from([1])...Set.from([2])).contains(Set.from([1]))",
        ),
    ] {
        let source = format!("func test() {{ let _ = {body} }}");
        let result = finch_sema::check_source("contains.finch", &source);
        let error = result
            .diagnostics
            .diagnostics()
            .iter()
            .find(|d| d.is_error())
            .expect("an error");
        assert_eq!(error.code.map(|c| c.as_str()), Some(code), "{error:?}");
        let marked = error
            .primary_span()
            .and_then(|span| source.get(span.range()));
        assert_eq!(marked, Some(at));
    }
}

#[test]
fn all_integer_pairs_agree_on_sign_width_and_boundaries() {
    let mut source = String::new();
    let mut main = String::from("func main() {\n");
    // Record every result in order. A total baked into the generated program
    // could still match if a call went missing or two calls traded places.
    let mut expected = Vec::new();
    for (from, low, high) in kinds() {
        for (to, min, max) in kinds() {
            let name = format!("{from}To{to}");
            writeln!(
                source,
                r#"func check{name}(_ n: {from}, _ fits: Bool) {{
    let bits = {to}(truncatingIfNeeded: n)
    let exact = {to}(exactly: n)
    let values = f"{name}({{n}}) truncating={{bits}} exact={{exact!r}}"
    if fits {{
        let checked = {to}(n)
        print(f"{{values}} checked={{checked}}")
    }} else {{
        print(values)
    }}
}}
func run{name}() {{"#
            )
            .expect("generate conversion");
            let mut inputs = BTreeSet::from([
                -65281,
                258,
                4,
                0x77,
                0x83,
                0xbaba,
                0x4222222222,
                0xffff88888,
                1 << 63,
                (1 << 63) + 1,
            ]);
            for pivot in [0, low, high, min, max] {
                inputs.extend([pivot - 1, pivot, pivot + 1]);
            }
            for n in inputs.range(low..=high) {
                let bits = (n - min).rem_euclid(max - min + 1) + min;
                let fits = (min..=max).contains(n);
                writeln!(source, "    check{name}({n}, {fits})").expect("write case");
                let values = if fits {
                    format!("exact=some({n}) checked={n}")
                } else {
                    String::from("exact=nil")
                };
                expected.push(format!("{name}({n}) truncating={bits} {values}"));
            }
            source.push_str("}\n");
            writeln!(main, "    run{name}()").expect("run pair");
        }
    }
    main.push_str("}\n");
    source.push_str(&main);
    let source = common::folded(&source);

    for release in [false, true] {
        let (dir, bin) = common::build_finch_profile("integer_pairs", &source, release);
        let out = common::run_bounded(
            Command::new(bin).current_dir(dir.path()),
            Duration::from_secs(15),
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let mut actual = stdout.lines();
        for (i, answer) in expected.iter().enumerate() {
            assert_eq!(
                actual.next(),
                Some(answer.as_str()),
                "case {} of {}, release={release}, {}: {stderr}",
                i + 1,
                expected.len(),
                out.status
            );
        }
        assert_eq!(actual.next(), None, "extra conversion, release={release}");
        assert!(
            out.status.success() && stderr.is_empty(),
            "release={release}, {}: {stderr}",
            out.status
        );
    }
}

#[test]
fn constant_arithmetic_reports_the_operation_that_would_trap() {
    let reject = |expr: &str, reason: &str| {
        for (source, code) in [
            (format!("let value = {expr}"), "E0405"),
            (format!("func f(_ n: Bool = ({expr}) == 0) {{}}"), "E0301"),
        ] {
            let out = finch_sema::check_source("arithmetic.finch", &source);
            let errors = out.diagnostics.diagnostics();
            assert!(
                errors.iter().any(|d| {
                    d.code.is_some_and(|c| c.as_str() == code)
                        && d.labels.iter().any(|label| {
                            label
                                .message
                                .as_ref()
                                .is_some_and(|msg| msg.contains(reason))
                                && source
                                    .get(label.span.range())
                                    .is_some_and(|s| s.contains(expr))
                        })
                }),
                "{source}\n{errors:?}"
            );
        }
    };
    for (kind, min, _) in kinds() {
        if min < 0 {
            reject(&format!("{kind}.min % -1"), "remainder overflows");
            reject(&format!("{kind}.min / -1"), "division overflows");
        }
        reject(&format!("{kind}.max % 0"), "remainder by zero");
        reject(&format!("{kind}.max / 0"), "division by zero");
    }
    reject("UInt8(255 &+ 1)", "conversion overflows");
    reject("Int8(127 &+ 1)", "conversion overflows");
}

#[test]
fn checked_conversions_trap_before_losing_bits_in_both_profiles() {
    let expressions = [
        "Int.min % -1",
        "Int8.min % -1",
        "Int16.min % -1",
        "Int32.min % -1",
        "Int64.min % -1",
        "UInt8(255 &+ 1)",
        "Int8(127 &+ 1)",
        "UInt8(256)",
        "Int8(128)",
        "Int8(-129)",
        "Int16(-32769)",
        "Int32(2147483648)",
        "Int8(UInt8(255))",
        "Int64(top)",
        "UInt16(Int8(-1))",
        "UInt64(-1)",
        "UInt8(256.25)",
        "Int8(-129.0)",
        "UInt32(4294967296.0)",
        "Int32(-2147483649.0)",
        "UInt64(18446744073709551616.0)",
        "Int(0.0 / 0.0)",
        "Int(1.0 / 0.0)",
    ];
    let mut source = String::from(
        "import process\nfunc main() {\n    let args = process.args()\n    let top: UInt64 = 18446744073709551615\n",
    );
    // Use the platform's ordinary checked overflow as the trap reference.
    source.push_str("    if args.contains(\"overflow\") { print(top + UInt64(1)) }\n");
    for (index, expression) in expressions.iter().enumerate() {
        writeln!(
            source,
            "    if args.contains(\"case{index}\") {{ print({expression}) }}"
        )
        .expect("write trap case");
    }
    source.push_str("    print(\"finished\")\n}\n");
    for release in [false, true] {
        let (dir, bin) = common::build_finch_profile("integer_traps", &source, release);
        let run = |flag: &str| {
            common::run_bounded(
                Command::new(&bin).arg(flag).current_dir(dir.path()),
                Duration::from_secs(10),
            )
        };
        // The control takes an argument too. Otherwise a crash when reading
        // an extra argument could pass for the expected trap in every case.
        let control = run("control");
        assert!(
            control.status.success()
                && control.stdout == b"finished\n"
                && control.stderr.is_empty(),
            "control release={release}: {control:?}"
        );
        let overflow = run("overflow");
        let trap = overflow.status.signal().unwrap_or_else(|| {
            panic!("checked addition must trap, release={release}: {overflow:?}")
        });
        assert!(
            overflow.stdout.is_empty()
                && String::from_utf8_lossy(&overflow.stderr)
                    .starts_with("finch runtime trap: integer overflow at "),
            "checked addition release={release}: {overflow:?}"
        );
        for (index, expression) in expressions.iter().enumerate() {
            let out = run(&format!("case{index}"));
            assert!(
                out.status.signal() == Some(trap)
                    && out.stdout.is_empty()
                    && out.stderr.starts_with(b"finch runtime trap: "),
                "{expression} release={release}: {out:?}"
            );
        }
    }
}
#[test]
fn integer_limits_are_typed_constants_in_both_profiles() {
    let mut source = String::from(
        "typealias UserId = UInt64\n\
         let missing: UserId = UserId.max\n\
         struct Window { let lo: Int = Int.min }\n\
         struct Local { let max: Int }\n\
         func limit(_ n: UInt8 = UInt8.max) -> UInt8 { n }\n",
    );
    let mut main = String::from("func main() {\n");
    for (name, low, high) in kinds() {
        writeln!(
            source,
            "let low{name} = {name}.min\nlet high{name}: {name} = {name}.max"
        )
        .expect("module constants");
        writeln!(main, "    precondition({name}.min == {low})\n    precondition({name}.max == {high})\n    precondition(low{name} == {low})\n    precondition(high{name} == {high})")
            .expect("checks");
    }
    main.push_str(
        "    precondition(UserId.min == 0)\n\
             precondition(missing == UInt64.max)\n\
             let UserId = Local(max: 7)\n\
             precondition(UserId.max == 7)\n\
             precondition(Window().lo == Int.min)\n\
             let Int = Local(max: 4)\n\
             precondition(Int.max == 4)\n\
             let UInt8 = Local(max: 9)\n\
             precondition(limit() == 255)\n\
             precondition(UInt8.max == 9)\n}\n",
    );
    source.push_str(&main);
    for release in [false, true] {
        let (dir, bin) = common::build_finch_profile("limits", &source, release);
        let out = common::run_bounded(
            Command::new(bin).current_dir(dir.path()),
            Duration::from_secs(10),
        );
        assert!(out.status.success(), "release={release}, {out:?}");
    }
}

#[test]
fn integer_limits_are_read_only_and_require_explicit_conversions() {
    for (source, message) in [
        ("func f() { let n: UInt8 = Int.max }", "type mismatch"),
        ("let n: Int = UInt8.max", "type mismatch"),
        ("struct S { let n: Int8 = UInt8.max }", "type mismatch"),
        ("func f(_ n: UInt8 = Int.min) {}", "type mismatch"),
        ("func f() { UInt8.max = 0 }", "read-only"),
    ] {
        let checked = finch_sema::check_source("reject.finch", source);
        assert!(
            checked
                .diagnostics
                .diagnostics()
                .iter()
                .any(|d| d.is_error() && d.message.contains(message)),
            "{source}: {:?}",
            checked.diagnostics
        );
    }
}
#[test]
fn json_integer_widths_round_trip_without_truncation_or_floats() {
    let mut source = String::from("import json\n");
    let mut main = String::from("func main() {\n");
    for (name, low, high) in kinds() {
        writeln!(main, "    check{name}()").expect("dispatch");
        writeln!(source, "func check{name}() {{").expect("helper");
        for (index, number) in [low - 1, low, 0, high, high + 1].into_iter().enumerate() {
            let label = format!("v{name}{index}");
            writeln!(
                source,
                "    let {label}: Result<{name}, JsonError> = json.decode(\"{number}\")"
            )
            .expect("decode");
            if (low..=high).contains(&number) {
                writeln!(source, "    precondition({label} == .ok({number}))\n    precondition(json.encode({label}.unwrapOr(0)) == .ok(\"{number}\"))").expect("round trip");
            } else {
                writeln!(source, "    precondition({label}.isErr)").expect("overflow");
            }
        }
        source.push_str("}\n");
    }
    source.push_str(&main);
    source.push_str("}\n");
    for release in [false, true] {
        let (dir, bin) = common::build_finch_profile("json_integers", &source, release);
        let out = common::run_bounded(
            Command::new(bin).current_dir(dir.path()),
            Duration::from_secs(15),
        );
        assert!(out.status.success(), "release={release}, {out:?}");
    }
}

#[test]
fn float_constants_preserve_signed_zero_but_use_numeric_equality() {
    let source = r#"
let negative = -0.0
let same = 0.0 == negative
let distinct = (0.0, 1.0) != (negative, 1.0)
let smallest = -5e-324
let largest = 1.7976931348623157e308
func zero(_ value: Float64 = -1e-999) -> Float64 { value }
func isZero(_ n: Float64) -> Bool {
    match n {
        case -0.0 if n.toBits() == 0 => true
        case 0.0 => true
        case _ => false
    }
}
func main() {
    precondition(same && !distinct)
    precondition(negative.toBits() == 0x8000_0000_0000_0000)
    precondition(zero().toBits() == negative.toBits())
    precondition(smallest.toBits() == 0x8000_0000_0000_0001)
    precondition(largest.toBits() == 0x7FEF_FFFF_FFFF_FFFF)
    precondition(isZero(0e999) && isZero(negative) && !isZero(smallest))
}
"#;
    for release in [false, true] {
        let (dir, bin) = common::build_finch_profile("float_literals", source, release);
        let output = common::run_bounded(
            Command::new(bin).current_dir(dir.path()),
            Duration::from_secs(10),
        );
        assert!(output.status.success(), "release={release}: {output:?}");
    }
}

#[test]
fn arithmetic_that_cannot_trap_matches_exact_integers() {
    let mut source = String::new();
    let mut main = String::from("func main() {\n");
    for (kind, min, max) in kinds() {
        writeln!(
            source,
            r#"func check{kind}(_ a: {kind}, _ b: {kind}, _ checked: [{kind}?], _ clamped: [{kind}]) {{
    precondition([a.checkedAdd(b), a.checkedSubtract(b), a.checkedMultiply(b), a.checkedDivide(b)] == checked)
    precondition([a.saturatingAdd(b), a.saturatingSubtract(b), a.saturatingMultiply(b), a.min(b), a.max(b)] == clamped)
    precondition(a.clamped(to: b.min(0)...b.max(0)) == a.max(b.min(0)).min(b.max(0)))
}}"#
        )
        .expect("write source");
        let root = 1_i128 << ((128 - (max as u128).leading_zeros()) / 2);
        let values: BTreeSet<_> = [min, min + 1, -root - 1, -root, -1, 0, 1, 2]
            .into_iter()
            .chain([root - 1, root, root + 1, max / 2, max / 2 + 1, max - 1, max])
            .filter(|value| (min..=max).contains(value))
            .collect();
        writeln!(main, "    all{kind}()").expect("write call");
        writeln!(source, "func all{kind}() {{").expect("write source");
        for &a in &values {
            for &b in &values {
                let exact = [Some(a + b), Some(a - b), a.checked_mul(b), a.checked_div(b)];
                let checked = exact.map(|value| match value {
                    Some(value) if (min..=max).contains(&value) => format!(".some({value})"),
                    _ => "nil".into(),
                });
                let clamped = [a + b, a - b, a.saturating_mul(b), a.min(b), a.max(b)]
                    .map(|value| value.clamp(min, max).to_string());
                writeln!(
                    source,
                    "    check{kind}({a}, {b}, [{}], [{}])",
                    checked.join(", "),
                    clamped.join(", ")
                )
                .expect("write case");
            }
        }
        source.push_str("}\n");
    }
    source.push_str(&main);
    source.push_str("}\n");
    let source = common::folded(&source);
    for release in [false, true] {
        let (dir, bin) = common::build_finch_profile("exact_integers", &source, release);
        let output = common::run_bounded(
            Command::new(bin).current_dir(dir.path()),
            Duration::from_secs(10),
        );
        assert!(output.status.success(), "release={release}: {output:?}");
    }
}

#[test]
fn overflow_cannot_turn_a_json_number_into_infinity() {
    let source = r#"
import json

func main() {
    for literal in ["1e500", "-1e999"] {
        let value: Result<Float64, JsonError> = json.decode(literal)
        precondition(value.isErr)
    }
    let max: Result<Float64, JsonError> = json.decode("1.7976931348623157e308")
    precondition(max.unwrapOr(0.0).toBits() == 0x7FEF_FFFF_FFFF_FFFF)
    let min: Result<Float64, JsonError> = json.decode("5e-324")
    precondition(min.unwrapOr(0.0).toBits() == 1)
}
"#;
    for release in [false, true] {
        let (dir, bin) = common::build_finch_profile("json_overflow", source, release);
        let out = common::run_bounded(
            Command::new(bin).current_dir(dir.path()),
            Duration::from_secs(15),
        );
        assert!(out.status.success(), "release={release}, {out:?}");
    }
}
