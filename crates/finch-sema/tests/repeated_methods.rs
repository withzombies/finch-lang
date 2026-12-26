//! A trait does not repeat a method of its supertraits.

use finch_diagnostics::render_plain;
use finch_sema::{ModuleInput, PackageInput, SemaConfig, check_package, check_source};

fn errors(source: &str) -> Vec<String> {
    let checked = check_source("traits.finch", source);
    let found = checked.diagnostics.diagnostics().iter();
    found
        .map(|error| render_plain(&checked.source_map, error))
        .collect()
}

fn accepted(source: &str) {
    assert_eq!(errors(source), [] as [&str; 0], "{source}");
}

/// One error with all of these parts.
fn refused(source: &str, parts: &[&str]) {
    let found = errors(source);
    assert_eq!(found.len(), 1, "{source}\n{found:#?}");
    for part in parts.iter().chain(&["E0281"]) {
        assert!(
            found[0].contains(part),
            "`{part}` is missing:\n{}",
            found[0]
        );
    }
}

#[test]
fn a_repeated_method_shows_both_places() {
    refused(
        "trait Upper { func who() -> String }
trait Lower: Upper {
    func other()
    func who() -> String
}",
        &[
            "`who()` of `Lower` is already a method of its supertrait `Upper`",
            "traits.finch:4:5",
            "1 | trait Upper { func who() -> String }",
            "`Upper` declares it here",
            "A default body belongs in `Upper`",
        ],
    );
}

#[test]
fn a_default_and_another_result_are_repeated_too() {
    for lower in [
        "func who() -> String { \"low\" }",
        "func who() -> Int",
        "static func who() -> String",
        "func who<T>() -> T",
    ] {
        refused(
            &format!(
                "trait Upper {{ func who() -> String }}\ntrait Lower: Upper {{ {lower} }}\nfunc main() {{}}"
            ),
            &["traits.finch:2:"],
        );
    }
}

#[test]
fn a_supertrait_several_steps_up_counts() {
    refused(
        "trait Top { func who(of name: String) -> String }
trait Middle: Top { func middle() }
trait Upper: Middle {}
trait Lower: Upper { func who(of text: String) -> String }",
        &["traits.finch:4:", "`who(of:)`", "supertrait `Top`"],
    );
}

#[test]
fn both_supertraits_are_shown() {
    refused(
        "trait One { func who() }
trait Two { func who() }
trait Lower: One & Two { func who() }",
        &[
            "traits.finch:3:",
            "`One` declares it here",
            "`Two` declares it here",
        ],
    );
    // The way to one supertrait can lead through two others.
    refused(
        "trait Top { func who() }
trait Left: Top {}
trait Right: Top {}
trait Lower: Left & Right { func who() }",
        &["traits.finch:4:", "supertrait `Top`"],
    );
}

#[test]
fn a_property_is_repeated_by_a_property() {
    refused(
        "trait Upper { var size: Int }\ntrait Lower: Upper { var size: Int { 1 } }",
        &["already a property of its supertrait `Upper`"],
    );
}

#[test]
fn a_supertrait_of_the_library_or_of_another_module_counts() {
    refused(
        "trait Ranked: Comparable { func compare(to other: Self) -> Ordering }",
        &["`compare(to:)`", "supertrait `Comparable`"],
    );
    let mut input = PackageInput::single_file(
        "src/app.finch",
        "import base\ntrait Lower: base.Upper { func who() }",
    );
    input.modules.push(ModuleInput {
        name: "base".into(),
        package_name: None,
        files: vec![(
            "src/base.finch".into(),
            "pub trait Upper { func who() }".into(),
        )],
    });
    let out = check_package(&input, SemaConfig::default());
    let found = out.diagnostics.diagnostics();
    assert_eq!(found.len(), 1, "{found:#?}");
    let text = render_plain(&out.source_map, &found[0]);
    assert!(
        text.contains("src/app.finch:2:") && text.contains("src/base.finch:1:"),
        "{text}"
    );
}

/// Labels are a part of a name, and a trait beside another one is not above it.
#[test]
fn other_labels_and_other_traits_are_no_repetition() {
    accepted(
        "trait Upper { func who() -> String\n func size() -> Int }
trait Lower: Upper { func who(loudly: Bool) -> String { self.who() } }
trait Beside { func who() -> String }
struct Bird {}
impl Lower for Bird { func who() -> String { \"wren\" }\n func size() -> Int { 1 } }
func main() { print(Bird().who(loudly: true)) }",
    );
}

/// Neither of the two repeats the other. A block for each says which one it means, and a
/// bound with one of them chooses for a call.
#[test]
fn two_unrelated_supertraits_may_share_a_name() {
    let both = "trait One { func who() -> String }
trait Two { func who() -> String }
trait Both: One & Two {}
struct Bird {}
impl One for Bird { func who() -> String { \"one\" } }
impl Two for Bird { func who() -> String { \"two\" } }
impl Both for Bird {}
func first<T: One>(_ t: T) -> String { t.who() }
func pass<T: Both>(_ t: T) -> String { first(t) }
";
    accepted(both);
    let found = errors(&format!(
        "{both}func call<T: Both>(_ t: T) -> String {{ t.who() }}"
    ));
    assert!(found.len() == 1 && found[0].contains("E0278"), "{found:#?}");
}
