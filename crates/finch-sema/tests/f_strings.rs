//! F-strings use the same traits and evaluation rules as ordinary Finch.
use finch_sema::check_source;

#[test]
fn formatted_fields_accept_generic_bounds_and_preserve_nested_calls() {
    let out = check_source(
        "positive.finch",
        r#"
struct Point: Debug { let x: Int }
impl Display for Point {
    func description() -> String { f"({self.x})" }
}
func inspect<T: Debug>(_ x: T) -> String { f"{x!r}" }
func show<T: Display>(_ x: T, width: Int) -> String { f"{x:>{width}.3s}" }
func main() {
    let p = Point(x: 3)
    print(f"{p=} {p=!s} {p!r:^20} {show(p, width: 7)} {inspect(p)}")
    print(f"{-42:#08x} {12345:_d} {3.4:,.2f} {0.125:{10}.{2}%} {42!s:0>6}")
}
"#,
    );
    assert!(out.is_ok(), "{:?}", out.diagnostics);
}

/// Prelude errors print without an import. A plain prelude enum has only its
/// debug form, and no program can replace the wording of an error.
#[test]
fn io_errors_are_printable_and_keep_their_text() {
    let out = check_source(
        "io_error.finch",
        r#"
struct Job: Debug { let error: IOError }
func show<T: Display>(_ value: T) -> String { value.description() }
func demo(error: IOError) {
    print(error)
    print(f"{error} {error!r} {show(error)} {Job(error: error)!r}")
    let never: TimeoutError<Never> = .expired
    print(f"{never} {never!r} {Ordering.less!r}")
}
"#,
    );
    assert!(out.is_ok(), "{:?}", out.diagnostics);

    for (source, code, at) in [
        (
            // Its argument has no text form, so neither does the error.
            r#"func demo(error: TimeoutError<Ordering>) { print(f"{error}") }"#,
            "E0398",
            "error",
        ),
        (
            r#"func demo(order: Ordering) { print(f"{order}") }"#,
            "E0398",
            "order",
        ),
        (
            r#"impl Display for IOError { func description() -> String { "mine" } }"#,
            "E0264",
            r#"impl Display for IOError { func description() -> String { "mine" } }"#,
        ),
    ] {
        let out = check_source("rejected.finch", source);
        let found = out.diagnostics.diagnostics().iter().any(|d| {
            d.code.is_some_and(|c| c.as_str() == code)
                && d.primary_span().and_then(|s| source.get(s.range())) == Some(at)
        });
        assert!(found, "{source}: {:?}", out.diagnostics);
    }
}

#[test]
fn invalid_format_flags_point_within_the_field() {
    for (field, needle, message) in [
        ("{name:04d}", "d", "presentation"),
        ("{n:.2f}", "f", "presentation"),
        ("{n:.2d}", ".", "precision"),
        ("{n!r:04x}", "x", "presentation"),
        ("{cost:{name}.2f}", "name", "width"),
        ("{cost:.{name}g}", "name", "precision"),
        ("{n!s:04}", "0", "numeric flag"),
        ("{n:08q}", "q", "presentation"),
        ("{n:#d}", "#", "prefix"),
        ("{cost:.4}", ".", "presentation"),
        ("{n:,X}", ",", "commas"),
        ("{name:=8}", "=", "numeric flag"),
        ("{n:{-1}}", "-1", "nonnegative"),
        ("{cost:.{1 - 2}f}", "1 - 2", "nonnegative"),
        ("{flag:5}", ":", "Bool"),
    ] {
        let src = format!(
            "func demo(name: String, n: Int, cost: Float64, flag: Bool) {{ print(f\"{field}\") }}"
        );
        let out = check_source("bad.finch", src);
        assert!(
            out.diagnostics
                .diagnostics()
                .iter()
                .any(|d| d.code.map(|c| c.as_str()) == Some("E0398")
                    && d.message.contains(message)
                    && d.labels
                        .iter()
                        .any(|l| out.source_map.snippet(l.span) == Some(needle))),
            "{field}: {:?}",
            out.diagnostics
        );
    }
}

/// A width or precision is a constant by the rules of every other constant:
/// a module `let` and a wrapping operator have their values here too.
#[test]
fn a_constant_width_follows_the_rules_of_constants() {
    let check = |field: &str| {
        let src = format!(
            "let indent = 2 - 5\nlet wide = 4 &* 2\nfunc demo(n: Int, cost: Float64) {{ print(f\"{field}\") }}"
        );
        check_source("width.finch", src)
    };
    for field in ["{n:{wide}}", "{n:{2 &* 3}}", "{cost:.{wide - 6}f}"] {
        let out = check(field);
        assert!(out.is_ok(), "{field}: {:?}", out.diagnostics);
    }
    for (field, needle) in [
        ("{n:{indent}}", "indent"),
        ("{n:{0 &- 1}}", "0 &- 1"),
        ("{cost:.{indent + 1}f}", "indent + 1"),
    ] {
        let out = check(field);
        let errors = out.diagnostics.diagnostics();
        assert_eq!(errors.len(), 1, "{field}: {errors:?}");
        assert_eq!(errors[0].code.map(|c| c.as_str()), Some("E0398"), "{field}");
        assert!(errors[0].message.contains("nonnegative"), "{field}");
        let at = errors[0].primary_span();
        assert_eq!(
            at.and_then(|span| out.source_map.snippet(span)),
            Some(needle),
            "{field}"
        );
    }
}

#[test]
fn display_and_debug_are_distinct_requirements() {
    for (source, required) in [
        (
            r#"struct Item: Debug { let n: Int }
func demo(x: Item) { print(f"{x}") }"#,
            "Display",
        ),
        (
            r#"struct Item { let n: Int }
func demo(x: Item) { print(f"{x!r}") }"#,
            "Debug",
        ),
        (r#"func demo<T: Debug>(x: T) { print(f"{x}") }"#, "Display"),
        (
            r#"func demo<T: Display>(x: T) { print(f"{x!r}") }"#,
            "Debug",
        ),
        (
            r#"func demo<T: Display>(x: T) { print(f"{x:x}") }"#,
            "presentation",
        ),
    ] {
        let out = check_source("trait.finch", source);
        assert!(
            out.diagnostics
                .diagnostics()
                .iter()
                .any(|d| d.message.contains(required)),
            "{source}: {:?}",
            out.diagnostics
        );
    }
}
