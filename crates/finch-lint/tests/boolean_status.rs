use finch_lint::{ColorMode, LintConfig, lint_source};

fn check(src: &str, config: &LintConfig, count: usize) {
    let report = lint_source("status.finch", src, config);
    let output = report.render(ColorMode::Plain);
    assert!(!report.has_errors(), "{output}");
    assert_eq!(output.matches("warning[L0027]").count(), count, "{output}");
    if count > 0 {
        assert!(
            output.contains("one enum") && output.contains("Result<T, E>"),
            "{output}"
        );
    }
}

#[test]
fn success_flags_are_advisory_even_when_the_type_is_optional() {
    let src = r#"
struct Thing { let n: Int }
func find(_ n: Int) -> (Thing?, Bool) {
    if n < 0 { return (nil, false) }
    return (.some(Thing(n: n)), true)
}
func first(_ xs: [Int]) -> (Int, Bool) {
    guard !xs.isEmpty else { return (-1, false) }
    return (xs[0], true)
}
func lookup<T>(_ value: T, _ ok: Bool) -> (Bool, T) {
    (ok, value)
}
"#;
    check(src, &LintConfig::new(), 0);
    let mut cfg = LintConfig::new().with_extended(true);
    check(src, &cfg, 3);
    assert!(cfg.allow_by_name("boolean-status-return"));
    check(src, &cfg, 0);
}

#[test]
fn implicit_branches_methods_aliases_and_presence_tests() {
    check(
        r#"
typealias Reply = (Int, Bool)
struct Table { let count: Int }
impl Table {
    func findItem() -> Reply {
        if self.count > 1 { (self.count, true) } else { (1, false) }
    }
}
func code(_ n: Int) -> (Bool, Int) {
    return match n {
        case 2 => (true, 7)
        case 3 => (true, 9)
        case _ => (false, 0)
    }
}
func item(_ value: Int?) -> (Int?, Bool) {
    (value, value.isSome)
}
func get(_ value: Int?) -> (Int?, Bool) {
    (value, value != nil)
}
func reserve(_ item: Table) -> (Table, Bool) {
    if item.count == 0 { return (item, false) }
    return (item, true)
}
// finch-lint: allow(L0027)
func ignored(_ n: Int, _ success: Bool) -> Reply { (n, success) }
"#,
        &LintConfig::new().with_extended(true),
        5,
    );
}

#[test]
fn metadata_and_nested_tuples_are_not_function_status_codes() {
    check(
        r#"
func findCached(_ value: Int?, _ fromCache: Bool) -> (Int?, Bool) {
    (value, fromCache)
}
func price(_ n: Int, _ inStock: Bool) -> (Int, Bool) { (n, inStock) }
func entry(_ n: Int) -> (Int, Bool) {
    if n < 0 { return (3, false) }
    return (n, true)
}
func cached(_ item: Int?, _ other: Int?) -> (Int?, Bool) { (item, other.isSome) }
func flags(_ ok: Bool) -> (Bool, Bool) { (true, ok) }
func use(_ value: (Int, Bool)) -> (Int, Bool) { value }
func sample(_ n: Int, _ active: Bool) -> (Int, Bool) {
    let ok = n == 1
    let ignored = (n, ok)
    let f = { () -> (Int, Bool) in
        if n < 0 { return (0, false) }
        return (n, true)
    }
    return (n, active)
}
func example(_ n: Int) -> Result<Int, String> { .ok(n) }
func plain(_ n: Int) -> Int? { .some(n) }
func payload(_ n: Int, _ ok: Bool) -> (Int, Bool, String) { (n, ok, "") }
"#,
        &LintConfig::new().with_extended(true),
        0,
    );
}
