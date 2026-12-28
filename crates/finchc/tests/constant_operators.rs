//! Each operator with values at the limits of its type, once in a constant
//! and once in a function that gets the operands as arguments. A program
//! compares the two. Where the function would stop, the constant is an error.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[allow(dead_code)]
mod common;

use std::collections::BTreeMap;
use std::fmt::Write;
use std::ops::Range;
use std::process::Command;
use std::time::Duration;

const TYPES: [&str; 10] = [
    "Int8", "Int16", "Int32", "Int64", "Int", "UInt8", "UInt16", "UInt32", "UInt64", "UInt",
];
const ARITHMETIC: [&str; 13] = [
    "+", "-", "*", "/", "%", "&+", "&-", "&*", "&", "|", "^", "<<", ">>",
];
const COMPARISONS: [&str; 6] = ["==", "!=", "<", "<=", ">", ">="];

fn limits(kind: &str) -> (i128, i128, i128) {
    let bits: i128 = kind
        .trim_start_matches(|c: char| c.is_alphabetic())
        .parse()
        .unwrap_or(64);
    if kind.starts_with('U') {
        (0, (1 << bits) - 1, bits)
    } else {
        (-(1 << (bits - 1)), (1 << (bits - 1)) - 1, bits)
    }
}

/// Independent of the compiler: whether a program stops at `a op b`.
fn stops(op: &str, (min, max): (i128, i128), a: i128, b: i128) -> bool {
    let result = match op {
        "+" => Some(a + b),
        "-" => Some(a - b),
        "*" => a.checked_mul(b),
        "/" | "%" => a.checked_div(b),
        _ => return false,
    };
    result.is_none_or(|value| value < min || value > max)
}

/// Several declarations on each line, because a file has at most 1,500 lines.
fn joined(source: &str) -> String {
    let lines: Vec<_> = source.lines().collect();
    let joined: Vec<_> = lines.chunks(40).map(|chunk| chunk.join("; ")).collect();
    joined.join("\n") + "\n"
}

/// Constants, functions and the comparisons of the two.
#[derive(Default)]
struct Program {
    /// One for each integer that is an operand. A literal in `UInt64(...)`
    /// would have to fit in `Int`.
    values: BTreeMap<(&'static str, i128), String>,
    constants: String,
    functions: String,
    checks: Vec<String>,
    /// Constants that must be errors, by their expression.
    stops: Vec<String>,
    names: BTreeMap<String, usize>,
}

impl Program {
    /// The name of a constant with this value.
    fn value(&mut self, kind: &'static str, value: i128) -> String {
        let next = self.values.len();
        let name = self.values.entry((kind, value));
        name.or_insert_with(|| format!("v{next}")).clone()
    }

    fn values(&self) -> String {
        (self.values.iter())
            .map(|((kind, value), name)| format!("let {name}: {kind} = {value}\n"))
            .collect()
    }

    /// Compare `expression`, in which each `operands` name stands for its
    /// value, with a function that takes them. `same` compares `$c` and `$f`.
    fn compare(&mut self, body: &str, result: &str, operands: &[(&str, &str, &str)], same: &str) {
        let mut written = body.to_owned();
        for (name, _, value) in operands {
            written = written.replace(name, value);
        }
        let parameters: Vec<_> = operands
            .iter()
            .map(|(name, ty, _)| format!("_ {name}: {ty}"))
            .collect();
        let signature = format!("({}) -> {result} {{ {body} }}", parameters.join(", "));
        let next = self.names.len();
        let function = *self.names.entry(signature.clone()).or_insert_with(|| {
            writeln!(self.functions, "func f{next}{signature}").unwrap();
            next
        });
        let values: Vec<_> = operands.iter().map(|(_, _, value)| *value).collect();
        let index = self.checks.len();
        writeln!(self.constants, "let c{index}: {result} = {written}").unwrap();
        let test = same
            .replace("$c", &format!("c{index}"))
            .replace("$f", &format!("f{function}({})", values.join(", ")));
        self.checks.push(format!(
            "if !({test}) {{ print({:?}) }}",
            format!("{written}, {operands:?}").replace(['{', '}'], "")
        ));
    }

    /// The program prints nothing except the number of comparisons.
    fn source(&self) -> String {
        let mut source = format!("{}{}{}", self.values(), self.constants, self.functions);
        let mut main = String::new();
        for (index, checks) in self.checks.chunks(200).enumerate() {
            writeln!(source, "func check{index}() {{ {} }}", checks.join("; ")).unwrap();
            write!(main, "check{index}(); ").unwrap();
        }
        writeln!(
            source,
            "func main() {{ {main}print({}) }}",
            self.checks.len()
        )
        .unwrap();
        joined(&source)
    }

    fn verify(&self, name: &str, at_least: usize) {
        assert!(self.checks.len() >= at_least, "{}", self.checks.len());
        let source = self.source();
        let expected = format!("{}\n", self.checks.len());
        for release in [false, true] {
            let (dir, bin) = common::build_finch_profile(name, &source, release);
            let mut native = Command::new(bin);
            let output = common::run_bounded(native.current_dir(&dir), Duration::from_secs(60));
            assert!(output.status.success(), "{output:?}");
            assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("constants.finch");
        std::fs::write(&path, &source).unwrap();
        let output = common::run_bounded(
            Command::new(env!("CARGO_BIN_EXE_finchc"))
                .arg("interpret")
                .arg(path),
            Duration::from_secs(120),
        );
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), expected);

        // Each stop is one error that covers exactly the operation.
        let mut source = self.values();
        for (index, expression) in self.stops.iter().enumerate() {
            writeln!(source, "let c{index} = {expression}").unwrap();
        }
        let source = joined(&source);
        let checked = finch_sema::check_source("stops.finch", &source);
        let found: Vec<_> = (checked.diagnostics.diagnostics().iter())
            .map(|error| {
                assert_eq!(error.code.map(|c| c.to_string()).as_deref(), Some("E0405"));
                source.get(error.labels[0].span.range()).unwrap()
            })
            .collect();
        assert_eq!(found, self.stops);
    }
}

/// One test for each part, so that they run at the same time.
macro_rules! parts {
    ($run:ident: $($name:ident $part:expr),*) => {
        mod $run {
            $(#[test] fn $name() { super::$run(stringify!($name), $part) })*
        }
    };
}

parts!(integers: int8 "Int8", int16 "Int16", int32 "Int32", int64 "Int64", int "Int",
    uint8 "UInt8", uint16 "UInt16", uint32 "UInt32", uint64 "UInt64", uint "UInt");
parts!(floats: common 0..5, limits 5..10, special 10..15);
parts!(conversions: signed 0..5, unsigned 5..10);

fn integers(name: &str, kind: &'static str) {
    let mut program = Program::default();
    let (min, max, bits) = limits(kind);
    let mut values = vec![min, max, max / 2 + 1, 0, 3, bits - 1, bits];
    values.extend((min < 0).then_some([-1, -3]).into_iter().flatten());
    for &a in &values {
        let left = program.value(kind, a);
        if min < 0 && a != min || a == 0 {
            program.compare("-a", kind, &[("a", kind, &left)], "$c == $f");
        } else {
            program.stops.push(format!("-{left}"));
        }
        program.compare("~a", kind, &[("a", kind, &left)], "$c == $f");
        for &b in &values {
            let right = program.value(kind, b);
            let operands = [("a", kind, left.as_str()), ("b", kind, right.as_str())];
            for op in ARITHMETIC {
                if stops(op, (min, max), a, b) {
                    program.stops.push(format!("{left} {op} {right}"));
                } else {
                    program.compare(&format!("a {op} b"), kind, &operands, "$c == $f");
                }
            }
        }
    }
    // The comparisons need fewer pairs.
    for (a, b) in [(min, max), (max, min), (max, max), (0, max / 2 + 1), (3, 1)] {
        let (left, right) = (program.value(kind, a), program.value(kind, b));
        let operands = [("a", kind, left.as_str()), ("b", kind, right.as_str())];
        for op in COMPARISONS {
            program.compare(&format!("a {op} b"), "Bool", &operands, "$c == $f");
        }
    }
    program.verify(name, 500);
}

fn floats(name: &str, left: Range<usize>) {
    let mut program = Program::default();
    let floats = [
        "0.0",
        "-0.0",
        "1.0",
        "-3.0",
        "0.1",
        "0.7",
        "1e308",
        "-1.7976931348623157e308",
        "5e-324",
        "2.2250738585072014e-308",
        "9007199254740993.0",
        "(1.0 / 0.0)",
        "(-1.0 / 0.0)",
        "(0.0 / 0.0)",
        "(-(0.0 / 0.0))",
    ];
    for &a in &floats[left] {
        let bits = "$c.toBits() == $f.toBits()";
        program.compare("-a", "Float64", &[("a", "Float64", a)], bits);
        for b in floats {
            let operands = [("a", "Float64", a), ("b", "Float64", b)];
            for op in ["+", "-", "*", "/"] {
                program.compare(&format!("a {op} b"), "Float64", &operands, bits);
            }
            for op in COMPARISONS {
                program.compare(&format!("a {op} b"), "Bool", &operands, "$c == $f");
            }
            // Inside another value a NaN equals itself.
            for (whole, ty) in [("(a, 1) == (b, 1)", "Bool"), ("[a] != [b]", "Bool")] {
                program.compare(whole, ty, &operands, "$c == $f");
            }
        }
    }
    program.verify(name, 800);
}

#[test]
fn texts_and_bools_have_the_values_of_a_function() {
    let mut program = Program::default();
    let texts = [
        "\"\"",
        "\"a\"",
        "\"b\"",
        "\"ab\"",
        "\"\u{e9}\"",
        "\"\u{1f426}\"",
        "\"\u{ffff}\"",
    ];
    for a in texts {
        for b in texts {
            for op in COMPARISONS {
                let operands = [("p", "String", a), ("q", "String", b)];
                program.compare(&format!("p {op} q"), "Bool", &operands, "$c == $f");
            }
            for c in texts {
                let operands = [("p", "String", a), ("q", "String", b), ("r", "String", c)];
                program.compare("p + q + r", "String", &operands, "$c == $f");
            }
        }
    }
    for a in ["true", "false"] {
        program.compare("!p", "Bool", &[("p", "Bool", a)], "$c == $f");
        for b in ["true", "false"] {
            for op in ["==", "!=", "&&", "||"] {
                let operands = [("p", "Bool", a), ("q", "Bool", b)];
                program.compare(&format!("p {op} q"), "Bool", &operands, "$c == $f");
            }
        }
    }
    program.verify("constant_texts", 600);
}

#[test]
fn a_missing_value_is_replaced_as_in_a_function() {
    let mut program = Program::default();
    program.constants.push_str(
        "let missing: Int? = nil\nlet seven: Int? = .some(7)\nlet inner: Int?? = .some(nil)\n\
         let outer: Int?? = nil\nlet title: String? = .some(\"wren\")\nlet untitled: String? = nil\n",
    );
    for a in ["missing", "seven"] {
        let one = [("p", "Int?", a), ("q", "Int", "3")];
        program.compare("p ?? q", "Int", &one, "$c == $f");
        for b in ["missing", "seven"] {
            let two = [("p", "Int?", a), ("q", "Int?", b), ("k", "Int", "3")];
            program.compare("p ?? q ?? k", "Int", &two, "$c == $f");
        }
        for b in ["inner", "outer"] {
            let layers = [("q", "Int?", a), ("p", "Int??", b)];
            program.compare("p ?? q", "Int?", &layers, "$c == $f");
        }
    }
    for a in ["title", "untitled"] {
        let operands = [("p", "String?", a), ("q", "String", "\"owl\"")];
        program.compare("(p ?? q) + q", "String", &operands, "$c == $f");
    }
    program.verify("constant_missing", 12);
}

fn conversions(name: &str, targets: Range<usize>) {
    let mut program = Program::default();
    for &to in &TYPES[targets] {
        let (min, max, _) = limits(to);
        for from in TYPES {
            let (low, high, _) = limits(from);
            for value in [low, high, high / 2 + 1, 0, 1, 127, 128, 255, -1, -128, -129] {
                if value < low || value > high {
                    continue;
                }
                let written = program.value(from, value);
                let operand = [("p", from, written.as_str())];
                if value < min || value > max {
                    program.stops.push(format!("{to}({written})"));
                } else {
                    program.compare(&format!("{to}(p)"), to, &operand, "$c == $f");
                }
                let optional = format!("{to}?");
                for (label, result) in [("truncatingIfNeeded", to), ("exactly", &optional)] {
                    let body = format!("{to}({label}: p)");
                    program.compare(&body, result, &operand, "$c == $f");
                }
            }
        }
        for value in [
            0.9,
            -0.9,
            127.5,
            -128.5,
            min as f64,
            max as f64,
            max as f64 + 1.0,
            -1.0,
            1e300,
        ] {
            let written = format!("{value:?}");
            // Rust's cast drops the fraction in the same way.
            if (value as i128) < min || (value as i128) > max {
                program.stops.push(format!("{to}({written})"));
            } else {
                let operand = [("p", "Float64", written.as_str())];
                program.compare(&format!("{to}(p)"), to, &operand, "$c == $f");
            }
        }
        for nan in ["0.0 / 0.0", "1.0 / 0.0"] {
            program.stops.push(format!("{to}({nan})"));
        }
        for value in ["true", "false"] {
            program.compare(&format!("{to}(p)"), to, &[("p", "Bool", value)], "$c == $f");
        }
        // Ties between two `Float64` go to the even one.
        for value in [min, max, (1 << 53) + 1, (1 << 53) + 3, (1 << 62) + 257] {
            if value <= max {
                let written = program.value(to, value);
                let operand = [("p", to, written.as_str())];
                let bits = "$c.toBits() == $f.toBits()";
                program.compare("Float64(p)", "Float64", &operand, bits);
            }
        }
    }
    program.verify(name, 700);
}

/// The errors of the constants above are not stricter than a function: the
/// same operation stops a program too, for the same reason.
#[test]
fn a_function_stops_where_the_constant_is_an_error() {
    let mut cases = Vec::new();
    for kind in TYPES {
        let (min, max, _) = limits(kind);
        for (op, a, b) in [
            ("+", max, 1),
            ("-", min, 1),
            ("*", max, 2),
            ("/", 1, 0),
            ("%", 1, 0),
        ] {
            cases.push((format!("a {op} b"), kind, a, b));
        }
        if min < 0 {
            cases.push(("a / b".into(), kind, min, -1));
            cases.push(("a % b".into(), kind, min, -1));
            cases.push(("b - a - a".into(), kind, min, 1));
        }
    }
    let mut source = String::from("import process\n");
    let mut main = String::from("func main() {\n    let args = process.args()\n");
    for (index, (body, kind, a, b)) in cases.iter().enumerate() {
        writeln!(
            source,
            "func f{index}(_ a: {kind}, _ b: {kind}) -> {kind} {{ {body} }}"
        )
        .unwrap();
        writeln!(
            main,
            "    if args.contains(\"case{index}\") {{ print(f{index}({a}, {b})) }}"
        )
        .unwrap();
    }
    let source = format!("{source}{main}    print(\"end\")\n}}\n");
    let (dir, bin) = common::build_finch_profile("constant_stops", &source, true);
    for (index, (body, kind, a, b)) in cases.iter().enumerate() {
        let mut program = Command::new(&bin);
        program.arg(format!("case{index}")).current_dir(&dir);
        let output = common::run_bounded(&mut program, Duration::from_secs(10));
        let at_runtime = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(!output.status.success(), "{body} {kind} {a} {b}");

        let constant = format!("let a: {kind} = {a}\nlet b: {kind} = {b}\nlet c = {body}\n");
        let checked = finch_sema::check_source("stops.finch", &constant);
        let errors = checked.diagnostics.diagnostics();
        assert_eq!(errors.len(), 1, "{constant}{errors:?}");
        let reason = errors[0].labels[0].message.as_deref().unwrap();
        let (runtime, compiler) = if *b == 0 {
            ("division by zero", "by zero")
        } else {
            ("integer overflow", "overflows")
        };
        assert!(at_runtime.contains(runtime), "{at_runtime}");
        assert!(reason.contains(compiler), "{reason}");
    }
}

fn reason(value: &str) -> (String, String) {
    let source = format!(
        "let zero = 0\nlet title: String? = nil\nfunc now() -> Int {{ 1 }}\nlet value = {value}\n"
    );
    let checked = finch_sema::check_source("reasons.finch", &source);
    let errors = checked.diagnostics.diagnostics();
    assert_eq!(errors.len(), 1, "{value} {errors:?}");
    let label = &errors[0].labels[0];
    let part = source.get(label.span.range()).unwrap();
    (part.to_owned(), label.message.clone().unwrap())
}

#[test]
fn an_error_names_the_operation_and_its_numbers() {
    for (value, part, expected) in [
        (
            "Int(Int8.max + 1) * 2",
            "Int8.max + 1",
            "constant addition overflows `Int8`: `127 + 1` is 128",
        ),
        (
            "7 / zero",
            "7 / zero",
            "division by zero in constant expression: `7 / 0`",
        ),
        (
            "-Int8.min",
            "-Int8.min",
            "negation overflows `Int8`: the result is 128",
        ),
        (
            "Int.min % -1",
            "Int.min % -1",
            "remainder overflows `Int`: the quotient `-9223372036854775808 / -1` is 9223372036854775808",
        ),
        (
            "UInt8(256.5)",
            "UInt8(256.5)",
            "integer conversion overflows `UInt8`: the value is 256.5",
        ),
        ("Int(0.0 / 0.0)", "Int(0.0 / 0.0)", "`Int` cannot hold NaN"),
        // The value of an atomic is a constant too.
        (
            "Atomic(Int.max + 1)",
            "Int.max + 1",
            "constant addition overflows `Int`: `9223372036854775807 + 1` is 9223372036854775808",
        ),
    ] {
        assert_eq!(reason(value), (part.into(), expected.into()), "{value}");
    }
}

#[test]
fn a_skipped_operand_cannot_stop_but_must_be_constant() {
    let accepted = "let zero = 0\n\
        let ratio = zero != 0 && 10 / zero > 1\n\
        let other = zero == 0 || Int8(zero + 300) == 1 || -Int.min > 0\n\
        let small = Int8(exactly: zero) ?? Int8(1 / zero)\n\
        func main() { precondition(!ratio && other && small == 0) }\n";
    let checked = finch_sema::check_source("skipped.finch", accepted);
    assert!(
        !checked.diagnostics.has_errors(),
        "{:?}",
        checked.diagnostics
    );

    for value in [
        "zero != 0 && now() > 1",
        "zero != 0 && 1 / zero > now()",
        "Int8(exactly: zero) ?? Int8(now())",
    ] {
        let (part, text) = reason(value);
        assert_eq!(part, "now()");
        assert!(text.contains("`now` is a function"), "{text}");
    }
    for value in [
        "zero == 0 && 10 / zero > 1",
        "Int(exactly: UInt.max) ?? 10 / zero",
    ] {
        let (part, _) = reason(value);
        assert_eq!(part, "10 / zero");
    }
}

#[test]
fn a_text_that_doubles_reaches_the_limit() {
    let mut source = String::from("let t0 = \"0123456789abcdef\"\n");
    for n in 1..2_000 {
        writeln!(source, "let t{n} = t{0} + t{0}", n - 1).unwrap();
    }
    source = joined(&source);
    let checked = finch_sema::check_source("doubles.finch", &source);
    let errors = checked.diagnostics.diagnostics();
    // 16 bytes doubled 16 times are 1 MiB. The later bindings only depend on it.
    assert_eq!(errors.len(), 1, "{errors:?}");
    let label = &errors[0].labels[0];
    assert_eq!(source.get(label.span.range()), Some("t16 + t16"));
    assert_eq!(
        label.message.as_deref(),
        Some(
            "a constant can join a text of at most 1048576 bytes, and this one has 2097152; join it in a function"
        )
    );
}

#[test]
fn a_value_that_is_never_missing_has_the_error_of_a_function() {
    for source in [
        "let n = 3\nlet value = n ?? 4\n",
        "func value(_ n: Int) -> Int { n ?? 4 }\n",
    ] {
        let checked = finch_sema::check_source("present.finch", source);
        let errors = checked.diagnostics.diagnostics();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(
            errors[0].code.map(|c| c.to_string()).as_deref(),
            Some("E0335")
        );
    }
}

#[test]
fn what_a_constant_does_not_have_says_what_to_write() {
    for (value, advice) in [
        ("[1] + [2]", "write one list with all items"),
        ("f\"{zero}\"", "join constant texts with `+`"),
        (
            "if zero == 0 { 1 } else { 2 }",
            "write the value that it should have",
        ),
        (
            "match zero { case 0 => 1 case _ => 2 }",
            "write the value that it should have",
        ),
        ("0..<5", "keep its limits as two constants"),
        ("(1, 2) < (1, 3)", "compare these values in a function"),
    ] {
        let (part, text) = reason(value);
        assert_eq!(part, value);
        assert!(text.contains(advice), "{value}: {text}");
    }
}
