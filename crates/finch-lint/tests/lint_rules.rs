#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;

use finch_lint::{ColorMode, LintCode, LintConfig, LintRule, lint_source, lint_standalone_file};

fn warning_codes(src: &str) -> Vec<String> {
    let report = lint_source("test.finch", src, &LintConfig::new());
    assert!(
        !report.has_errors(),
        "expected clean type-check, got:\n{}",
        report.render(ColorMode::Plain)
    );
    report
        .diagnostics
        .diagnostics()
        .iter()
        .filter_map(|d| d.code.map(|c| c.as_str().to_string()))
        .collect()
}

#[test]
fn catalog_has_one_entry_per_registered_rule() {
    let all = LintRule::all();
    assert_eq!(all.map(|rule| rule.code), LintCode::ALL);
    for (idx, rule) in all.iter().enumerate() {
        assert_eq!(LintCode::parse(rule.code.code()), Some(rule.code));
        assert_eq!(LintCode::parse(rule.name), Some(rule.code));
        for other in &all[idx + 1..] {
            assert_ne!(rule.code, other.code);
            assert_ne!(rule.name, other.name);
        }
    }
}

#[test]
fn l0013_test_imports_are_redundant_only_in_the_same_module() {
    use finch_sema::{ModuleInput, PackageInput};
    let mut input = PackageInput::single_file(
        "imports.finch",
        "@Test import json\n@Test func testQuote() { let _ = json.quote(\"x\") }",
    );
    let ordinary = "import json\nfunc useJson() { let _ = json.quote(\"x\") }";
    input.modules.push(ModuleInput {
        name: "other".to_owned(),
        package_name: None,
        files: vec![("other.finch".to_owned(), ordinary.to_owned())],
    });
    let report = finch_lint::lint_package(&input, &LintConfig::new());
    assert!(
        report.diagnostics.is_empty(),
        "{}",
        report.render(ColorMode::Plain)
    );
    input.modules[0]
        .files
        .push(("lib.finch".to_owned(), ordinary.to_owned()));
    let report = finch_lint::lint_package(&input, &LintConfig::new());
    assert_eq!(report.diagnostics.warning_count(), 1);
    let rendered = report.render(ColorMode::Plain);
    for needle in [
        "L0013",
        "imports.finch",
        "lib.finch",
        "remove `@Test import json`",
    ] {
        assert!(rendered.contains(needle), "{rendered}");
    }
    assert_eq!(
        warning_codes(&format!("{ordinary}\n@Test import json")),
        ["L0013"]
    );
    assert!(
        warning_codes(&format!(
            "{ordinary}\n@Test import json // finch-lint: allow(redundant-test-import)"
        ))
        .is_empty()
    );
}

#[test]
fn imports_of_a_test_file_need_no_attribute() {
    use finch_sema::PackageInput;
    let test =
        |import: &str| format!("{import}\n@Test func quotes() {{ let _ = json.quote(\"x\") }}");
    let lint = |ordinary: &str, tests: String| {
        let mut input = PackageInput::single_file("lib.finch", ordinary);
        input.modules[0]
            .files
            .push(("lib_tests.finch".into(), tests));
        let report = finch_lint::lint_package(&input, &LintConfig::new());
        (
            report.diagnostics.warning_count(),
            report.render(ColorMode::Plain),
        )
    };
    let uses = "import json\nfunc useJson() { let _ = json.quote(\"x\") }";
    for ordinary in ["", uses] {
        let (count, text) = lint(ordinary, test("import json"));
        assert_eq!(count, 0, "{text}");
        let (count, text) = lint(ordinary, test("@Test import json"));
        assert_eq!(count, 1, "{text}");
        assert!(
            text.contains("L0013") && text.contains("write `import json`"),
            "{text}"
        );
    }
    // The ordinary file does not need an import that only the tests use.
    let (count, text) = lint("import json", test("import json"));
    assert_eq!(count, 1, "{text}");
    assert!(text.contains("remove `import json` here"), "{text}");
}

#[test]
fn hard_compile_error_short_circuits_linting() {
    let src = "func main() {\n    var x = 1\n    let bad: Int = \"nope\"\n}\n";
    let report = lint_source("bad.finch", src, &LintConfig::new());
    assert!(report.has_errors());
    assert_eq!(report.warning_count, 0);
    assert_eq!(report.exit_code(false), 1);
}

#[test]
fn l0001_counts_a_write_through_a_forced_optional() {
    // `box!.value = 2` counts for `box` as `plain.value = 2` does for
    // `plain`: the rule looks through `!` as the compiler's own checks do.
    let through_unwrap = r#"
class Counter {
    var value: Int
}

func demo() -> Int {
    var plain = Counter(value: 1)
    plain.value = 2
    var box: Counter? = .some(Counter(value: 1))
    box!.value = 2
    return box!.value + plain.value
}
"#;
    assert_eq!(warning_codes(through_unwrap), Vec::<String>::new());
}

#[test]
fn l0001_never_mutated_var_positive_clean_and_suppressed() {
    let bad = r#"
func demo() -> Int {
    var x = 10
    return x + 1
}
"#;
    assert_eq!(warning_codes(bad), vec!["L0001"]);

    let clean = r#"
struct Counter {
    var value: Int
}

func demo() -> Int {
    let immutable = 10
    var reassigned = 1
    reassigned = 2
    var added = 0
    added += immutable
    var arr = [1, 2, 3]
    arr[0] = 9
    var counter = Counter(value: 0)
    counter.value = 5
    return reassigned + added + arr[0] + counter.value
}
"#;
    assert_eq!(warning_codes(clean), Vec::<String>::new());

    let suppressed_line = r#"
func demo() -> Int {
    // finch-lint: allow(L0001)
    var x = 10
    return x
}
"#;
    assert_eq!(warning_codes(suppressed_line), Vec::<String>::new());

    let suppressed_trailing = r#"
func demo() -> Int {
    var x = 10 // finch-lint: allow(never-mutated-var)
    return x
}
"#;
    assert_eq!(warning_codes(suppressed_trailing), Vec::<String>::new());

    let suppressed_file_header = r#"
// finch-lint: allow(L0001)

func a() -> Int {
    var x = 1
    return x
}

func b() -> Int {
    var y = 2
    return y
}
"#;
    assert_eq!(warning_codes(suppressed_file_header), Vec::<String>::new());

    // Without blank line, applies only to the immediately following function.
    let suppressed_only_first = r#"// finch-lint: allow(L0001)
func a() -> Int {
    var x = 1
    return x
}
func b() -> Int {
    var y = 2
    return y
}
"#;
    assert_eq!(warning_codes(suppressed_only_first), vec!["L0001"]);
}

#[test]
fn l0002_c_style_index_loop_positive_clean_and_suppressed() {
    let bad_zero = r#"
func sum(_ xs: [Int]) -> Int {
    var total = 0
    var i = 0
    while i < xs.count {
        total += xs[i]
        i += 1
    }
    return total
}
"#;
    assert_eq!(warning_codes(bad_zero), vec!["L0002"]);

    let bad_one_add = r#"
func sumTail(_ xs: [Int]) -> Int {
    var total = 0
    var i = 1
    while i < xs.count {
        total += xs[i]
        i = i + 1
    }
    return total
}
"#;
    assert_eq!(warning_codes(bad_one_add), vec!["L0002"]);
    let wrapping = bad_one_add.replace("i = i + 1", "i &+= 1");
    assert_eq!(warning_codes(&wrapping), vec!["L0002"]);

    let clean_for = r#"
func sum(_ xs: [Int]) -> Int {
    var total = 0
    for x in xs {
        total += x
    }
    return total
}
"#;
    assert_eq!(warning_codes(clean_for), Vec::<String>::new());

    // Variable step (e.g. parser / CLI scanning) must not trigger L0002.
    let clean_variable_step = r#"
func countPairs(_ xs: [Int]) -> Int {
    var pairs = 0
    var i = 0
    while i < xs.count {
        if xs[i] == 0 {
            i += 2
        } else {
            pairs += 1
            i += 1
        }
    }
    return pairs
}
"#;
    assert_eq!(warning_codes(clean_variable_step), Vec::<String>::new());

    // Starting at 2 is not 0 or 1.
    let clean_start_two = r#"
func skipTwo(_ xs: [Int]) -> Int {
    var total = 0
    var i = 2
    while i < xs.count {
        total += xs[i]
        i += 1
    }
    return total
}
"#;
    assert_eq!(warning_codes(clean_start_two), Vec::<String>::new());

    let suppressed_above_var = r#"
func sum(_ xs: [Int]) -> Int {
    var total = 0
    // finch-lint: allow(c-style-index-loop)
    var i = 0
    while i < xs.count {
        total += xs[i]
        i += 1
    }
    return total
}
"#;
    assert_eq!(warning_codes(suppressed_above_var), Vec::<String>::new());

    let suppressed_above_while = r#"
func sum(_ xs: [Int]) -> Int {
    var total = 0
    var i = 0
    // finch-lint: allow(L0002)
    while i < xs.count {
        total += xs[i]
        i += 1
    }
    return total
}
"#;
    assert_eq!(warning_codes(suppressed_above_while), Vec::<String>::new());

    // Nested while loops with shadowing and inner mutation run in O(N).
    let mut nested = String::from(
        "// finch-lint: allow(L0010)\nfunc deep(_ xs: [Int]) -> Int {\n    var acc = 0\n",
    );
    for d in 0..6 {
        nested.push_str(&format!("    var i{d} = 0\n    while i{d} < xs.count {{\n"));
        if d % 2 == 1 {
            // Odd depths mutate `i{d}` inside an `if`, disqualifying L0002 for `i{d}` only.
            nested.push_str(&format!("        if acc < 0 {{ i{d} += 2 }}\n"));
        } else {
            // Even depths shadow `i{d}` inside a closure parameter, keeping outer `i{d}` eligible!
            nested.push_str(&format!(
                "        let f = {{ (i{d}: Int) -> Int in var x = i{d}; x += 1; return x }}\n        acc += f(0)\n"
            ));
        }
    }
    for d in (0..6).rev() {
        nested.push_str(&format!("        i{d} += 1\n    }}\n"));
    }
    nested.push_str("    return acc\n}\n");
    assert_eq!(warning_codes(&nested), vec!["L0002"; 3]);
}

/// The message and the suggestion quote the sequence as it is written,
/// parentheses included: `xs + ys.count` would be other code.
#[test]
fn l0002_quotes_a_parenthesized_sequence_as_written() {
    let texts = |src: &str| {
        let report = lint_source("test.finch", src, &LintConfig::new());
        assert!(!report.has_errors(), "{}", report.render(ColorMode::Plain));
        let found: Vec<_> = (report.diagnostics.diagnostics().iter())
            .filter(|d| d.code.is_some_and(|c| c.as_str() == "L0002"))
            .map(|d| (d.message.clone(), d.notes.clone()))
            .collect();
        found
    };
    let joined = r#"
func sumTail(_ xs: [Int], _ ys: [Int]) -> Int {
    var total = 0
    var i = 1
    while i < (xs + ys).count {
        total += (xs + ys)[i]
        i += 1
    }
    return total
}
"#;
    assert_eq!(
        texts(joined),
        vec![(
            "C-style index loop over `(xs + ys)` using mutable index `i` [c-style-index-loop]".to_string(),
            vec![
                "help: replace with `for item in (xs + ys).slice(from: 1, to: (xs + ys).count) { ... }` (or `for item in (xs + ys)`)"
                    .to_string()
            ],
        )]
    );

    let method = r#"
import bytes

func drain(_ first: bytes.ByteQueue?, _ second: bytes.ByteQueue) -> Int {
    var total = 0
    var i = 0
    while i < (first ?? second).count() {
        total += 1
        i += 1
    }
    return total
}
"#;
    assert_eq!(
        texts(method),
        vec![(
            "C-style index loop over `(first ?? second)` using mutable index `i` [c-style-index-loop]".to_string(),
            vec![
                "help: replace with `for item in (first ?? second) { ... }` (or `(first ?? second).slice(...)` for a subrange)"
                    .to_string()
            ],
        )]
    );
}

/// `count` is matched by name whatever declares it: a stored field, a
/// computed property, a method, a requirement of a bound or a stored function.
#[test]
fn l0002_finds_every_declared_form_of_count() {
    let loop_over = |declarations: &str, parameter: &str, count: &str| {
        format!(
            r#"{declarations}
func visit({parameter}) -> Int {{
    var total = 0
    var i = 0
    while i < {count} {{
        total += i
        i += 1
    }}
    return total
}}
"#
        )
    };
    let cases = [
        (
            "import collections",
            "_ items: collections.Deque<Int>",
            "items.count",
        ),
        ("import bytes", "_ items: bytes.ByteQueue", "items.count()"),
        (
            "struct Shelf { let count: Int }",
            "_ items: Shelf",
            "items.count",
        ),
        (
            "struct Shelf {\n    let size: Int\n    var count: Int { self.size }\n}",
            "_ items: Shelf",
            "items.count",
        ),
        (
            "trait Counted { func count() -> Int }",
            "_ items: any Counted",
            "items.count()",
        ),
        (
            "struct Shelf { let count: () -> Int }",
            "_ items: Shelf",
            "items.count()",
        ),
    ];
    for (declarations, parameter, count) in cases {
        let src = loop_over(declarations, parameter, count);
        assert_eq!(warning_codes(&src), vec!["L0002"], "{src}");
    }

    let generic = r#"
trait Counted { func count() -> Int }
func visit<T: Counted>(_ items: T) -> Int {
    var total = 0
    var i = 0
    while i < items.count() {
        total += i
        i += 1
    }
    return total
}
"#;
    assert_eq!(warning_codes(generic), vec!["L0002"]);

    // A labelled tuple element is no sequence to iterate.
    let element = loop_over("", "_ items: (count: Int, step: Int)", "items.count");
    assert_eq!(warning_codes(&element), Vec::<String>::new());
}

/// A name bound again inside the loop is another variable. Only writes to the
/// index itself count.
#[test]
fn l0002_tells_the_index_from_a_variable_that_shadows_it() {
    let primary = |src: &str| {
        let report = lint_source("test.finch", src, &LintConfig::new());
        assert!(!report.has_errors(), "{}", report.render(ColorMode::Plain));
        let found: Vec<_> = report
            .diagnostics
            .diagnostics()
            .iter()
            .filter(|d| d.code.is_some_and(|c| c.as_str() == "L0002"))
            .map(|d| {
                let span = d.primary_span().expect("L0002 has a primary label");
                let (_, start) = report.source_map.lookup_span_start(span).expect("a file");
                start.line
            })
            .collect();
        found
    };

    // The loop is reported at `while`, on line 5 of each program.
    let closure_parameter = r#"
func sum(_ xs: [Int]) -> Int {
    var total = 0
    var i = 0
    while i < xs.count {
        let bump = { (i: Int) -> Int in
            var next = i
            next += 1
            return next
        }
        total += bump(xs[i])
        i += 1
    }
    return total
}
"#;
    assert_eq!(primary(closure_parameter), [5]);

    let if_let = r#"
func sum(_ xs: [Int], _ extra: Int?) -> Int {
    var total = 0
    var i = 0
    while i < xs.count {
        if let i = extra {
            total += i
        }
        total += xs[i]
        i += 1
    }
    return total
}
"#;
    assert_eq!(primary(if_let), [5]);

    let match_arm = r#"
func sum(_ xs: [Int], _ extra: Int?) -> Int {
    var total = 0
    var i = 0
    while i < xs.count {
        match extra {
            case let .some(i) => { total += i }
            case nil => {}
        }
        total += xs[i]
        i += 1
    }
    return total
}
"#;
    assert_eq!(primary(match_arm), [5]);

    // A second variable of the same name takes the writes after it.
    let inner_var = r#"
func sum(_ xs: [Int]) -> Int {
    var total = 0
    var i = 0
    while i < xs.count {
        if xs[i] > 0 {
            var i = 5
            i += 2
            total += i
        }
        total += xs[i]
        i += 1
    }
    return total
}
"#;
    assert_eq!(primary(inner_var), [5]);

    // A closure that writes the index itself is a second write.
    let captured = r#"
func sum(_ xs: [Int]) -> Int {
    var total = 0
    var i = 0
    while i < xs.count {
        let skip = { i += 1 }
        skip()
        total += xs[i]
        i += 1
    }
    return total
}
"#;
    assert_eq!(primary(captured), Vec::<usize>::new());

    // So is one in the initializer of a binding between the index and the loop.
    let between = r#"
func sum(_ xs: [Int]) -> Int {
    var total = 0
    var i = 0
    let first = { i += 1 }
    while i < xs.count {
        total += xs[i]
        i += 1
    }
    first()
    return total
}
"#;
    assert_eq!(primary(between), Vec::<usize>::new());

    // A binding that leaves the index alone does not hide the loop.
    let unrelated_between = between.replace("{ i += 1 }", "{ total += 1 }");
    assert_eq!(primary(&unrelated_between), [6]);
}

#[test]
fn l0003_collapsible_match_positive_clean_and_suppressed() {
    let bad = r#"
func a(_ r: Result<Int, String>) -> Int {
    return match r {
        case let .ok(v) => v
        case .err(_) => 0
    }
}

func b(_ opt: Int?) -> Int {
    return match opt {
        case let .some(v) => v
        case nil => 42
    }
}

func c(_ r: Result<Int, String>) -> Result<Void, String> {
    match r {
        case .ok(_) => {}
        case .err(_) => { return .err("mapped") }
    }
    return .ok(())
}

func d(_ r: Result<Int, String>) -> Bool {
    return match r {
        case .ok(_) => true
        case .err(_) => false
    }
}

func e(_ opt: Int?) -> Bool {
    return match opt {
        case .some(_) => false
        case nil => true
    }
}
"#;
    assert_eq!(
        warning_codes(bad),
        vec!["L0003", "L0003", "L0003", "L0003", "L0003"]
    );

    let clean = r#"
func transform(_ r: Result<Int, String>) -> Int {
    return match r {
        case let .ok(v) => v + 1
        case let .err(msg) => msg.count
    }
}

func idiomatic(_ r: Result<Int, String>, _ opt: Int?) -> Int {
    return r.unwrapOr(0) + (opt ?? 1)
}
"#;
    assert_eq!(warning_codes(clean), Vec::<String>::new());

    let suppressed = r#"
// finch-lint: allow(collapsible-match)
func a(_ r: Result<Int, String>) -> Int {
    return match r {
        case let .ok(v) => v
        case .err(_) => 0
    }
}
"#;
    assert_eq!(warning_codes(suppressed), Vec::<String>::new());
}

/// `??` and `unwrapOr` evaluate the fallback in place, so a fallback that can
/// leave the function is no fallback value, wherever the `return` is written.
#[test]
fn l0003_sees_a_return_inside_an_assignment_target() {
    let leaves = r#"
func pick(_ r: Result<Int, String>, _ xs: [Int]) -> Int {
    var slots = [0, 0]
    let n = match r {
        case let .ok(v) => v
        case .err(_) => if xs.count > 1 {
            slots[if xs.isEmpty { return 7 } else { 0 }] = 1
            2
        } else {
            3
        }
    }
    return n + slots[0]
}
"#;
    assert!(!warning_codes(leaves).contains(&"L0003".to_owned()));
    let stays = leaves.replace("return 7", "1");
    assert!(warning_codes(&stays).contains(&"L0003".to_owned()));
}

#[test]
fn conditional_move_must_not_become_an_eager_fallback() {
    let src = r#"
actor Queue { var count: Int = 0 }
impl Queue {
    func next() -> Int {
        self.count += 1
        return self.count
    }
}
func read(_ queue: Queue) -> Int { queue.next() }
func fallback(_ result: Result<Int, String>) -> Int {
    let queue = Queue()
    return match result {
        case let .ok(value) => value
        case .err(_) => read(move queue)
    }
}
"#;
    assert!(warning_codes(src).is_empty());
}

#[test]
fn l0004_anonymous_wide_tuple_positive_clean_and_suppressed() {
    let bad = r#"
func triple() -> (String, String, String)? {
    return nil
}

func quad() -> Result<(Int, Int, Int, Int), String> {
    return .err("nope")
}
"#;
    assert_eq!(warning_codes(bad), vec!["L0004", "L0004"]);

    // The search covers every type written in the result. No test puts a
    // tuple in the arguments of a bound (`any Shape<(Int, Int, Int)>`): no
    // trait takes type arguments, so no valid program writes one.
    let in_function_type = r#"
func make() -> ((Int, Int, Int)) -> [Int: (Int, Int)] {
    return { triple in [:] }
}
"#;
    assert_eq!(warning_codes(in_function_type), vec!["L0004"]);

    let clean = r#"
struct Triple {
    let a: String
    let b: String
    let c: String
}

func pair() -> (Int, String) {
    return (1, "ok")
}

func named() -> Triple? {
    return nil
}
"#;
    assert_eq!(warning_codes(clean), Vec::<String>::new());

    let suppressed = r#"
// finch-lint: allow(anonymous-wide-tuple)
func triple() -> (Int, Int, Int) {
    return (1, 2, 3)
}
"#;
    assert_eq!(warning_codes(suppressed), Vec::<String>::new());
}

#[test]
fn l0005_too_many_parameters_positive_clean_and_suppressed() {
    let bad = r#"
func seven(a: Int, b: Int, c: Int, d: Int, e: Int, f: Int, g: Int) -> Int {
    return a + b + c + d + e + f + g
}
"#;
    assert_eq!(warning_codes(bad), vec!["L0005"]);

    let clean = r#"
func six(a: Int, b: Int, c: Int, d: Int, e: Int, f: Int) -> Int {
    return a + b + c + d + e + f
}
"#;
    assert_eq!(warning_codes(clean), Vec::<String>::new());

    let suppressed = r#"
// finch-lint: allow(L0005)
func seven(a: Int, b: Int, c: Int, d: Int, e: Int, f: Int, g: Int) -> Int {
    return a + b + c + d + e + f + g
}
"#;
    assert_eq!(warning_codes(suppressed), Vec::<String>::new());
}

#[test]
fn l0006_redundant_bool_expr_positive_clean_and_suppressed() {
    let bad = r#"
func check(_ flag: Bool) -> Bool {
    if flag == true {
        print("yes")
    }
    if flag == false {
        print("no")
    }
    if flag {
        return true
    } else {
        return false
    }
}

func invert(_ flag: Bool) -> Bool {
    return if flag { false } else { true }
}

func invertRet(_ flag: Bool) -> Bool {
    let _ = flag
    if flag {
        return false
    } else {
        return true
    }
}
"#;
    assert_eq!(
        warning_codes(bad),
        vec!["L0006", "L0006", "L0006", "L0006", "L0006"]
    );

    let clean = r#"
func check(_ flag: Bool, _ x: Int) -> Bool {
    return if flag { x > 0 } else { false }
}

func direct(_ flag: Bool) -> Bool {
    return !flag
}
"#;
    assert_eq!(warning_codes(clean), Vec::<String>::new());

    let suppressed = r#"
func check(_ flag: Bool) -> Bool {
    // finch-lint: allow(redundant-bool-expr)
    return if flag { true } else { false }
}
"#;
    assert_eq!(warning_codes(suppressed), Vec::<String>::new());
}

#[test]
fn l0007_repeated_compile_in_loop_positive_clean_and_suppressed() {
    let variants = r#"
import regex
struct Regex {}
impl Regex {
    static func build() -> Int { 1 }
}
func scan(_ lines: [String]) {
    let options = regex.RegexOptions.defaults()
    for line in lines {
        let _ = regex.Regex.build([.oneOf(["a", "b"])])
        let _ = regex.Regex.compileWith("[ab]", options: options)
        for word in lines {
            let _ = regex.Regex.buildWith([.anyOf("ab")], options: options)
            let _ = Regex.build()
        }
    }
}
"#;
    assert_eq!(warning_codes(variants), vec!["L0007"; 3]);
    let bad = r#"
import regex

func scan(_ lines: [String]) -> Int {
    var hits = 0
    for line in lines {
        let _ = regex.Regex.compile("[0-9]+")
        hits += line.count
    }
    return hits
}
"#;
    assert_eq!(warning_codes(bad), vec!["L0007"]);

    let clean = r#"
import regex

func scan(_ lines: [String]) -> Int {
    let _ = regex.Regex.compile("[0-9]+")
    var hits = 0
    for line in lines {
        hits += line.count
    }
    return hits
}
"#;
    assert_eq!(warning_codes(clean), Vec::<String>::new());

    let suppressed = r#"
import regex

func scan(_ lines: [String]) -> Int {
    var hits = 0
    for line in lines {
        // finch-lint: allow(repeated-compile-in-loop)
        let _ = regex.Regex.compile("[0-9]+")
        hits += line.count
    }
    return hits
}
"#;
    assert_eq!(warning_codes(suppressed), Vec::<String>::new());
}

#[test]
fn l0008_sequential_work_in_loop_positive_clean_and_suppressed() {
    let bad = r#"
import compress

func zipAll(_ chunks: [[UInt8]]) {
    for chunk in chunks {
        let _ = compress.gzip(chunk)
    }
}
"#;
    assert_eq!(warning_codes(bad), vec!["L0008"]);

    let bad_index = r#"
import compress

func countSizes(_ chunks: [[UInt8]]) -> [Int: Int] {
    var sizes: [Int: Int] = [:]
    for chunk in chunks {
        sizes[compress.gzip(chunk).unwrapOr([]).count] = 1
    }
    return sizes
}
"#;
    assert_eq!(warning_codes(bad_index), vec!["L0008"]);

    let clean_concurrent = r#"
import compress

func zipAll(_ chunks: [[UInt8]]) {
    withScope { scope in
        for chunk in chunks {
            scope.spawn {
                let _ = compress.gzip(chunk)
            }
        }
    }
}
"#;
    assert_eq!(warning_codes(clean_concurrent), Vec::<String>::new());

    let clean_outside_loop = r#"
import compress

func zipOne(_ chunk: [UInt8]) {
    let _ = compress.gzip(chunk)
}
"#;
    assert_eq!(warning_codes(clean_outside_loop), Vec::<String>::new());

    let suppressed = r#"
import compress

func zipAll(_ chunks: [[UInt8]]) {
    // finch-lint: allow(L0008)
    for chunk in chunks {
        let _ = compress.gzip(chunk)
    }
}
"#;
    assert_eq!(warning_codes(suppressed), Vec::<String>::new());

    let user_client_no_false_positive = r#"
struct LocalCache {
    let entries: [String: Int]
}

impl LocalCache {
    func get(_ key: String) -> Int? {
        return self.entries[key]
    }
}

func sumKeys(_ keys: [String]) -> Int {
    let client = LocalCache(entries: ["a": 1, "b": 2])
    var total = 0
    for key in keys {
        total += client.get(key).unwrapOr(0)
    }
    return total
}
"#;
    assert_eq!(
        warning_codes(user_client_no_false_positive),
        Vec::<String>::new()
    );

    let typed_http_client_renamed = r#"
import http

func fetchAll(_ api: http.Client<http.NativeHttpTransport>, _ urls: [String]) {
    for url in urls {
        let _ = api.get(url)
    }
}
"#;
    assert_eq!(warning_codes(typed_http_client_renamed), vec!["L0008"]);
}

#[test]
fn l0009_manual_middleware_stack_positive_clean_and_suppressed() {
    let bad = r#"
import http

func makeTransport() -> http.RetryingTransport<http.DefaultHeadersTransport<http.NativeHttpTransport>> {
    return http.RetryingTransport(
        inner: http.DefaultHeadersTransport(
            inner: http.NativeHttpTransport(),
            defaults: http.Headers.empty()
        )
    )
}
"#;
    assert_eq!(warning_codes(bad), vec!["L0009"]);

    let clean_generic = r#"
import http

func wrap<T: http.HttpTransport>(_ inner: T) -> http.RetryingTransport<http.DefaultHeadersTransport<T>> {
    return http.RetryingTransport(
        inner: http.DefaultHeadersTransport(
            inner: inner,
            defaults: http.Headers.empty()
        )
    )
}
"#;
    assert_eq!(warning_codes(clean_generic), Vec::<String>::new());

    let clean_user_structs = r#"
struct NativeHttpTransport {}
struct DefaultHeadersTransport<T> {
    let inner: T
}
struct RetryingTransport<T> {
    let inner: T
}

func makeUserTransport() -> RetryingTransport<DefaultHeadersTransport<NativeHttpTransport>> {
    return RetryingTransport(inner: DefaultHeadersTransport(inner: NativeHttpTransport()))
}
"#;
    assert_eq!(warning_codes(clean_user_structs), Vec::<String>::new());

    let suppressed = r#"
import http

// finch-lint: allow(manual-middleware-stack)
func makeTransport() -> http.RetryingTransport<http.DefaultHeadersTransport<http.NativeHttpTransport>> {
    return http.RetryingTransport(
        inner: http.DefaultHeadersTransport(
            inner: http.NativeHttpTransport(),
            defaults: http.Headers.empty()
        )
    )
}
"#;
    assert_eq!(warning_codes(suppressed), Vec::<String>::new());
}

#[test]
fn l0010_deep_nesting_positive_clean_else_if_and_suppressed() {
    let bad = r#"
func deep(_ a: Bool, _ xs: [Int], _ opt: Int?) -> Int {
    if a {
        for x in xs {
            while x > 0 {
                match opt {
                    case let .some(v) => {
                        if v > 1 {
                            return v
                        }
                    }
                    case nil => {}
                }
            }
        }
    }
    return 0
}
"#;
    let bad_report = lint_source("test.finch", bad, &LintConfig::new());
    assert_eq!(
        warning_codes(bad),
        vec!["L0010"],
        "{}",
        bad_report.render(ColorMode::Plain)
    );

    let bad_with_closure_and_scoped = r#"
func deepScoped(_ a: Bool) {
    if a {
        if a {
            if a {
                withScope { _ in
                    scoped {
                        print("too deep")
                    } onExit: {}
                }
            }
        }
    }
}
"#;
    assert_eq!(warning_codes(bad_with_closure_and_scoped), vec!["L0010"]);

    let clean_depth_four = r#"
func ok(_ a: Bool, _ xs: [Int], _ opt: Int?) -> Int {
    guard let v = opt else {
        return 0
    }
    if a {
        for x in xs {
            while x > 0 {
                if v > 1 {
                    return v
                }
            }
        }
    }
    return 0
}
"#;
    assert_eq!(warning_codes(clean_depth_four), Vec::<String>::new());

    let clean_else_if_chain = r#"
func classify(_ n: Int) -> Int {
    return if n == 0 {
        0
    } else if n == 1 {
        1
    } else if n == 2 {
        2
    } else if n == 3 {
        3
    } else if n == 4 {
        4
    } else if n == 5 {
        5
    } else if n == 6 {
        6
    } else {
        -1
    }
}
"#;
    assert_eq!(warning_codes(clean_else_if_chain), Vec::<String>::new());

    let suppressed_by_name = r#"
// finch-lint: allow(deep-nesting)
func deep(_ a: Bool) {
    if a {
        if a {
            if a {
                if a {
                    if a {
                        print("allowed")
                    }
                }
            }
        }
    }
}
"#;
    assert_eq!(warning_codes(suppressed_by_name), Vec::<String>::new());

    let suppressed_by_code = r#"
func deep(_ a: Bool) {
    if a {
        if a {
            if a {
                if a {
                    // finch-lint: allow(L0010)
                    if a {
                        print("allowed")
                    }
                }
            }
        }
    }
}
"#;
    assert_eq!(warning_codes(suppressed_by_code), Vec::<String>::new());
}

#[test]
fn standalone_file_and_multi_rule_allow_work() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("combo.finch");
    fs::write(
        &file,
        r#"// finch-lint: allow(L0001, c-style-index-loop)
func demo(_ xs: [Int]) -> Int {
    var unused = 1
    var i = 0
    while i < xs.count {
        print(xs[i])
        i += 1
    }
    return unused
}
"#,
    )
    .unwrap();

    let report = lint_standalone_file(&file, &LintConfig::new()).unwrap();
    assert!(report.is_clean(), "{}", report.render(ColorMode::Plain));
    assert_eq!(report.files_linted, 1);
    assert_eq!(report.exit_code(true), 0);
}

#[test]
fn l0011_prefer_guard_early_return_positive_clean_and_suppressed() {
    let bad_loop_many_stmts = r#"
func process(_ xs: [Int]) -> Int {
    var total = 0
    for x in xs {
        if x > 0 {
            let doubled = x * 2
            let bumped = doubled + 1
            total += bumped
        }
    }
    return total
}
"#;
    assert_eq!(warning_codes(bad_loop_many_stmts), vec!["L0011"]);

    let bad_while_nested_cf = r#"
func scan(_ xs: [Int]) -> Int {
    var total = 0
    for x in xs {
        if x > 0 {
            if x > 10 {
                total += x
            }
        }
    }
    return total
}
"#;
    assert_eq!(warning_codes(bad_while_nested_cf), vec!["L0011"]);

    let bad_double_if_let = r#"
func unwrapBoth(_ a: Int?, _ b: Int?) -> Int {
    if let x = a {
        if let y = b {
            return x + y
        }
    }
    return 0
}
"#;
    assert_eq!(warning_codes(bad_double_if_let), vec!["L0011"]);

    // Double `if let` at end of loop should emit a single L0011, not two.
    let bad_double_if_let_in_loop = r#"
func sumBoth(_ xs: [Int?], _ fallback: Int?) -> Int {
    var total = 0
    for item in xs {
        if let x = item {
            if let y = fallback {
                total += x + y
            }
        }
    }
    return total
}
"#;
    assert_eq!(warning_codes(bad_double_if_let_in_loop), vec!["L0011"]);

    let clean = r#"
func ok(_ xs: [Int], _ a: Int?, _ b: Int?) -> Int {
    guard let x = a else {
        return 0
    }
    guard let y = b else {
        return 0
    }
    var total = x + y
    for item in xs {
        if item > 0 {
            let next = item + 1
            total += next
        }
    }
    for item in xs {
        if item > 0 {
            let p = item + 1
            let q = p + 1
            total += q
        } else {
            total -= 1
        }
    }
    for item in xs {
        if item > 0 {
            let p = item + 1
            let q = p + 1
            total += q
        }
        print(item)
    }
    if let u = a {
        print(u)
        if let v = b {
            total += v
        }
    }
    return total
}
"#;
    assert_eq!(warning_codes(clean), Vec::<String>::new());

    let suppressed_name = r#"
func process(_ xs: [Int]) -> Int {
    var total = 0
    for x in xs {
        // finch-lint: allow(prefer-guard-early-return)
        if x > 0 {
            let a = x + 1
            let b = a + 1
            total += b
        }
    }
    return total
}
"#;
    assert_eq!(warning_codes(suppressed_name), Vec::<String>::new());

    let suppressed_code = r#"
func unwrapBoth(_ a: Int?, _ b: Int?) -> Int {
    // finch-lint: allow(L0011)
    if let x = a {
        if let y = b {
            return x + y
        }
    }
    return 0
}
"#;
    assert_eq!(warning_codes(suppressed_code), Vec::<String>::new());
}

#[test]
fn l0012_single_line_if_else_statement_positive_clean_and_suppressed() {
    let bad = r#"
func count(_ isHtml: Bool, _ n: Int) -> Int {
    var pages = 0
    var assets = 0
    if isHtml { pages += 1 } else { assets += 1 }
    if n == 0 { pages += 1 } else if n < 0 { assets += 1 } else { pages += 2 }
    return pages + assets
}

func singleVoidStmt(_ flag: Bool) {
    if flag { print("yes") } else { print("no") }
}
"#;
    assert_eq!(warning_codes(bad), vec!["L0012", "L0012", "L0012"]);

    let clean = r#"
func exprPositions(_ ok: Bool, _ a: Int, _ b: Int) -> Int {
    let tag = if ok { "OK " } else { "ERR" }
    print(tag)
    var chosen = 0
    chosen = if ok { a } else { b }
    if ok {
        chosen += 1
    } else {
        chosen -= 1
    }
    return if chosen > 0 { chosen } else { 0 }
}

func tailExpr(_ ok: Bool) -> Int {
    if ok { 1 } else { 2 }
}

func matchArmTail(_ n: Int, _ ok: Bool) -> Int {
    return match n {
        case 0 => { if ok { 1 } else { 2 } }
        case _ => 0
    }
}

func noElse(_ ok: Bool) {
    if ok { print("only then") }
}
"#;
    assert_eq!(warning_codes(clean), Vec::<String>::new());

    let suppressed_name = r#"
func f(_ ok: Bool) {
    // finch-lint: allow(single-line-if-else-statement)
    if ok { print("a") } else { print("b") }
}
"#;
    assert_eq!(warning_codes(suppressed_name), Vec::<String>::new());

    let suppressed_code = r#"
func f(_ ok: Bool) {
    if ok { print("a") } else { print("b") } // finch-lint: allow(L0012)
}
"#;
    assert_eq!(warning_codes(suppressed_code), Vec::<String>::new());
}

#[test]
fn unused_imports_are_resolved_instead_of_matched_as_text() {
    for source in [
        "import json",
        "@Test import json",
        "import json\n// json.quote\nfunc f() { print(\"json.decode\") }",
        "import json\nfunc f(_ json: Int) { print(json) }",
        "import math\nfunc gcd(_ a: Int, _ b: Int) -> Int { a }\nfunc f() { print(gcd(2, 4)) }",
    ] {
        assert_eq!(warning_codes(source), ["L0015"], "{source}");
    }
    for source in [
        "import json // finch-lint: allow(unused-import)",
        "import json\nfunc f() { print(json.quote(\"x\")) }",
        "@Test import json\n@Test func f() { #expect(json.decodeInt(\"9\").isOk) }",
        "import strings\nfunc f() { print(Int.parse(\"0\").isOk) }",
        "import strings\nfunc f() { print(words(\"0\").count) }",
        "import strings\nfunc f(_ e: ParseIntError) { let _ = e }",
        "import strings\ntypealias E = strings.ParseIntError",
        "import strings\nfunc f() { let _ = strings.chr }",
        "import math\nfunc f() { let _ = gcd }",
        "import sync\nfunc f() { let op = Atomic(0)\n print(op.withIncrement { n in n }) }",
        "import io\nfunc f(_ client: Socket) { client.use { s in let _ = s.writeAll(\"ok\") } }",
        "@Test import sync\n@Test func f() { let op = Atomic(0)\n #expect(op.withIncrement { n in n } == 1) }",
        "import time\nfunc f() { let _ = Duration.milliseconds(10) }",
        "import ranges\nfunc f() { let _ = [1, 2].view() }",
        "import ranges\nfunc f(_ items: Stream<Int?>) { let _ = items.compactMap { x in x } }",
    ] {
        assert!(warning_codes(source).is_empty(), "{source}");
    }
}

#[test]
fn sibling_import_points_to_the_file_that_needs_it() {
    use finch_sema::PackageInput;
    for prefix in ["", "@Test "] {
        let declaration = format!("{prefix}import json");
        let mut input = PackageInput::single_file("bignum.finch", declaration.clone());
        let body = "@Test func decimal() { #expect(json.decodeInt(\"42\").isOk) }";
        input.modules[0]
            .files
            .push(("decimal_tests.finch".into(), body.into()));
        let report = finch_lint::lint_package(&input, &LintConfig::new());
        let rendered = report.render(ColorMode::Plain);
        assert!(!report.has_errors(), "{rendered}");
        assert_eq!(report.warning_count, 1, "{rendered}");
        assert!(rendered.contains("L0015"), "{rendered}");
        assert!(
            rendered.contains("move `import json` to `decimal_tests.finch`"),
            "{rendered}"
        );
        assert!(!rendered.contains("remove"), "{rendered}");

        input.modules[0].files[1].1 = format!("import json\n{body}");
        let duplicate = finch_lint::lint_package(&input, &LintConfig::new());
        let rendered = duplicate.render(ColorMode::Plain);
        assert_eq!(duplicate.warning_count, 1, "{rendered}");
        assert!(rendered.contains("remove"), "{rendered}");
        assert!(!rendered.contains("help: move"), "{rendered}");

        input.modules[0].files[0].1.clear();
        let fixed = finch_lint::lint_package(&input, &LintConfig::new());
        assert!(
            fixed.diagnostics.is_empty(),
            "{}",
            fixed.render(ColorMode::Plain)
        );
    }
}
