//! TDD tests for directory-as-module loading, visibility, ordered-label callable
//! identity, prelude resolution, external FFI summaries, and struct synthesis (`init`/`copy`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use finch_sema::{
    ExternalFuncSummary, ExternalModuleSummary, ExternalParamSummary, ExternalUnselectedHint,
    ModuleInput, PackageInput, SemaConfig, Ty, check_directory, check_package, check_source,
};

fn assert_ok(src: &str) {
    let out = check_source("test.finch", src);
    assert!(
        out.is_ok(),
        "expected program to pass sema, got diagnostics:\n{:#?}",
        out.diagnostics.diagnostics()
    );
}

fn assert_reject(src: &str, expected_substr: &str) {
    let out = check_source("test.finch", src);
    assert!(
        !out.is_ok(),
        "expected program to be rejected with `{expected_substr}`, but it passed!"
    );
    let combined: String = out
        .diagnostics
        .diagnostics()
        .iter()
        .map(|d| {
            let mut s = d.message.clone();
            for l in &d.labels {
                if let Some(m) = &l.message {
                    s.push(' ');
                    s.push_str(m);
                }
            }
            for n in &d.notes {
                s.push(' ');
                s.push_str(n);
            }
            for h in &d.suggestions {
                s.push(' ');
                s.push_str(&h.message);
            }
            s
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        combined
            .to_lowercase()
            .contains(&expected_substr.to_lowercase()),
        "expected diagnostic containing `{expected_substr}`, got:\n{combined}"
    );
}

fn check_multi(
    modules: Vec<ModuleInput>,
    externals: Vec<ExternalModuleSummary>,
) -> finch_sema::SemaOutput {
    let root_name = modules.last().unwrap().name.clone();
    let input = PackageInput {
        package_name: "app".to_string(),
        root_module_name: root_name,
        modules,
        external_modules: externals,
        packed_modules: Vec::new(),
    };
    check_package(&input, SemaConfig::default())
}

#[test]
fn milestone1_hello_42_passes() {
    assert_ok(
        r#"
func add(_ a: Int, _ b: Int) -> Int {
    return a + b
}

func main() {
    let answer = add(19, 23)
    print(answer)
}
"#,
    );
}

#[test]
fn reject_milestone1_void_argument_to_add() {
    assert_reject(
        r#"
func add(_ a: Int, _ b: Int) -> Int {
    return a + b
}

func main() {
    let answer = add(19, print(23))
    print(answer)
}
"#,
        "expected `Int`, found `Void`",
    );
}

#[test]
fn ordered_labels_distinct_callables_and_exact_matching() {
    assert_ok(
        r#"
func find(byID id: Int) -> Int? { .some(id) }
func find(byName name: String) -> Int? { .some(name.count) }
func contains(_ items: [Int], value: Int) -> Bool { items.contains(value) }

func main() {
    let a = find(byID: 7)
    let b = find(byName: "Pia")
    let c = contains([19, 23], value: 23)
    assert(c)
}
"#,
    );
}

#[test]
fn reject_wrong_missing_and_unexpected_argument_labels() {
    assert_reject(
        r#"
func doTheThing(withCollection items: [Int]) -> Int { items.count }
func main() {
    let n = doTheThing([1, 2])
}
"#,
        "withCollection:",
    );

    assert_reject(
        r#"
func doTheThing(withCollection items: [Int]) -> Int { items.count }
func main() {
    let n = doTheThing(items: [1, 2])
}
"#,
        "withCollection:",
    );

    assert_reject(
        r#"
func contains(_ items: [Int], value: Int) -> Bool { true }
func main() {
    let ok = contains(items: [1], value: 1)
}
"#,
        "unexpected argument label",
    );
}

#[test]
fn reject_overloading_by_type_or_where_clause() {
    assert_reject(
        r#"
func find(byID id: Int) -> Int { id }
func find(byID id: String) -> String { id }
"#,
        "duplicate declaration of `find(byID:)`",
    );
}

#[test]
fn reject_overlapping_default_argument_label_sequences() {
    assert_reject(
        r#"
func fetch(limit: Int = 10, offset: Int = 0) -> Int { limit + offset }
func fetch(limit: Int) -> Int { limit }
"#,
        "overlaps with",
    );
}

#[test]
fn many_defaulted_labels_still_distinguish_required_suffixes() {
    let defaults = (0..31)
        .map(|i| format!("item{i}: Int = {i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let first = format!("func read({defaults}, from: Int) -> Int {{ from }}");
    assert_ok(&format!(
        "{first}\nfunc read({defaults}, at: Int) -> Int {{ at }}\nfunc main() {{ print(read(item29: 5, at: 3)) }}"
    ));
    assert_reject(
        &format!("{first}\nfunc read(from: Int) -> Int {{ from }}"),
        "on label sequence `read(from:)`",
    );
}

#[test]
fn reject_user_copy_overlapping_synthesized_copy() {
    assert_reject(
        r#"
struct User {
    let id: Int
    let active: Bool
}

impl User {
    func copy(active: Bool) -> User {
        User(id: self.id, active: active)
    }
}
"#,
        "overlaps with",
    );
}

#[test]
fn prelude_coexists_with_different_labels_and_rejects_ambiguous_collision() {
    // Coexistence: `print(report:)` has different label than prelude `print(_:)`
    assert_ok(
        r#"
func print(report: String) {
    print(report)
}

func main() {
    let scoped = true
    assert(scoped)
    print(report: "ok")
    print(42)
}
"#,
    );

    // Ambiguous collision: local `print(_:)` vs prelude `print(_:)`
    assert_reject(
        r#"
func print(_ value: Int) {
    assert(value > 0)
}

func main() {
    print(42)
}
"#,
        "ambiguous call",
    );
}

#[test]
fn unimported_stdlib_and_freestanding_spawn_suggestions() {
    assert_reject(
        r#"
func main() {
    let x = merge(1, 2)
}
"#,
        "import streams",
    );

    assert_reject(
        r#"
func main() {
    spawn { print(1) }
}
"#,
        "freestanding `spawn` is not allowed",
    );
}

#[test]
fn directory_as_module_shares_private_scope_and_enforces_pub_visibility() {
    let scores_mod = ModuleInput {
        name: "scores".to_string(),
        package_name: None,
        files: vec![
            (
                "scores/model.finch".to_string(),
                r#"
pub struct Score {
    pub let points: Int
    let source: String
}
"#
                .to_string(),
            ),
            (
                "scores/read.finch".to_string(),
                r#"
pub func readScore(for id: Int) -> Score? {
    return lookup(id)
}

func lookup(_ id: Int) -> Score? {
    return .some(Score(points: id, source: "cache"))
}
"#
                .to_string(),
            ),
        ],
    };

    // Valid importer uses pub API and reads pub field
    let ok_client = ModuleInput {
        name: "main".to_string(),
        package_name: None,
        files: vec![(
            "main.finch".to_string(),
            r#"
import scores

func main() {
    let s = scores.readScore(for: 7)
    if let score = s {
        print(score.points)
    }
}
"#
            .to_string(),
        )],
    };
    let out = check_multi(vec![scores_mod.clone(), ok_client], vec![]);
    assert!(
        out.is_ok(),
        "unexpected errors: {:#?}",
        out.diagnostics.diagnostics()
    );

    // Reject accessing private `scores.lookup`
    let bad_lookup = ModuleInput {
        name: "main".to_string(),
        package_name: None,
        files: vec![(
            "main.finch".to_string(),
            r#"
import scores
func main() {
    let s = scores.lookup(7)
}
"#
            .to_string(),
        )],
    };
    let out = check_multi(vec![scores_mod.clone(), bad_lookup], vec![]);
    assert!(!out.is_ok());

    // Reject constructing `scores.Score(points: 10)` because private `source` has NO default
    let bad_ctor = ModuleInput {
        name: "main".to_string(),
        package_name: None,
        files: vec![(
            "main.finch".to_string(),
            r#"
import scores
func main() {
    let s = scores.Score(points: 10)
}
"#
            .to_string(),
        )],
    };
    let out = check_multi(vec![scores_mod, bad_ctor], vec![]);
    assert!(!out.is_ok());
}

#[test]
fn directory_loader_treats_subdirectories_as_distinct_modules() {
    let tmp = std::env::temp_dir().join(format!("finch_sema_dir_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("geometry")).unwrap();
    std::fs::write(
        tmp.join("geometry/point.finch"),
        "pub struct Point {\n    pub let x: Int\n    pub let y: Int\n}\n",
    )
    .unwrap();
    std::fs::write(
        tmp.join("main.finch"),
        "import app.geometry\nfunc main() {\n    let p = geometry.Point(x: 3, y: 4)\n    let q = p.copy(y: 8)\n    print(q.y)\n}\n",
    )
    .unwrap();

    let out = check_directory(&tmp, "app", SemaConfig::default()).unwrap();
    let _ = std::fs::remove_dir_all(&tmp);
    assert!(
        out.is_ok(),
        "directory package check failed: {:#?}",
        out.diagnostics.diagnostics()
    );
}

#[test]
fn reject_cyclic_module_imports() {
    let m_a = ModuleInput {
        name: "a".to_string(),
        package_name: None,
        files: vec![(
            "a.finch".to_string(),
            "import b\npub func fa() -> Int { 1 }\n".to_string(),
        )],
    };
    let m_b = ModuleInput {
        name: "b".to_string(),
        package_name: None,
        files: vec![(
            "b.finch".to_string(),
            "import a\npub func fb() -> Int { 2 }\n".to_string(),
        )],
    };
    let out = check_multi(vec![m_a, m_b], vec![]);
    assert!(!out.is_ok());
    assert!(
        out.diagnostics
            .diagnostics()
            .iter()
            .any(|d| d.message.contains("cyclic module import"))
    );
}

#[test]
fn external_rust_summary_accepts_exported_and_rejects_unselected_with_hint() {
    let rust_mod = ExternalModuleSummary {
        package_name: "stats".to_string(),
        module_name: "stats".to_string(),
        is_rust_binding: true,
        rust_abi: None,
        types: vec![],
        traits: vec![],
        functions: vec![ExternalFuncSummary {
            name: "mean".to_string(),
            owner_type: None,
            is_static: false,
            params: vec![ExternalParamSummary {
                external_label: None,
                internal_name: "values".to_string(),
                ty: Ty::array(Ty::int()),
                is_sending: false,
                has_default: false,
            }],
            ret_ty: Ty::int(),
            ret_sending: false,
            c_symbol: Some("__finch_rust_stats_mean".to_string()),
            is_blocking: false,
            is_audited_exit_safe: false,
            callback_summaries: vec![],
            ownership_summary: None,
            exit_summary: None,
        }],
        unselected_hints: vec![ExternalUnselectedHint {
            finch_name: "median".to_string(),
            owner_type: None,
            rust_path: "median".to_string(),
            suggestion: "add 'median' to [rust.stats].exports in finch.toml".to_string(),
        }],
    };

    // Exported function compiles cleanly
    let ok_mod = ModuleInput {
        name: "main".to_string(),
        package_name: None,
        files: vec![(
            "main.finch".to_string(),
            "import stats\nfunc main() { print(stats.mean([1, 2, 3])) }\n".to_string(),
        )],
    };
    let out = check_multi(vec![ok_mod], vec![rust_mod.clone()]);
    assert!(
        out.is_ok(),
        "unexpected errors: {:#?}",
        out.diagnostics.diagnostics()
    );

    // Unselected function fails BEFORE linking with exact finch.toml hint
    let bad_mod = ModuleInput {
        name: "main".to_string(),
        package_name: None,
        files: vec![(
            "main.finch".to_string(),
            "import stats\nfunc main() { print(stats.median([1, 2, 3])) }\n".to_string(),
        )],
    };
    let out = check_multi(vec![bad_mod], vec![rust_mod]);
    assert!(!out.is_ok());
    let has_hint = out.diagnostics.diagnostics().iter().any(|d| {
        d.suggestions.iter().any(|s| {
            s.message
                .contains("add 'median' to [rust.stats].exports in finch.toml")
        })
    });
    assert!(
        has_hint,
        "expected unselected Rust export suggestion, got {:#?}",
        out.diagnostics.diagnostics()
    );
}

#[test]
fn public_struct_ticket_omits_private_defaulted_labels_from_importers() {
    let issues = ModuleInput {
        name: "issues".to_string(),
        package_name: None,
        files: vec![(
            "issues/ticket.finch".to_string(),
            r#"
pub struct Ticket {
    pub let title: String
    let formatVersion: Int = 1
    var revision: Int = 0
}
"#
            .to_string(),
        )],
    };

    // Valid client omits private fields
    let ok_client = ModuleInput {
        name: "main".to_string(),
        package_name: None,
        files: vec![(
            "main.finch".to_string(),
            r#"
import issues

func main() {
    let ticket = issues.Ticket(title: "Fix login")
    let renamed = ticket.copy(title: "Fix sign-in")
    print(renamed.title)
}
"#
            .to_string(),
        )],
    };
    let out = check_multi(vec![issues.clone(), ok_client], vec![]);
    assert!(
        out.is_ok(),
        "unexpected errors: {:#?}",
        out.diagnostics.diagnostics()
    );

    // Reject client passing private `revision:` to init or copy
    let bad_init = ModuleInput {
        name: "main".to_string(),
        package_name: None,
        files: vec![(
            "main.finch".to_string(),
            "import issues\nfunc main() { let t = issues.Ticket(title: \"x\", revision: 5) }\n"
                .to_string(),
        )],
    };
    assert!(!check_multi(vec![issues.clone(), bad_init], vec![]).is_ok());

    let bad_copy = ModuleInput {
        name: "main".to_string(),
        package_name: None,
        files: vec![(
            "main.finch".to_string(),
            "import issues\nfunc main() {\n    let t = issues.Ticket(title: \"x\")\n    let t2 = t.copy(revision: 5)\n}\n".to_string(),
        )],
    };
    assert!(!check_multi(vec![issues, bad_copy], vec![]).is_ok());
}

#[test]
fn explicit_init_suppresses_synthesis_and_forbids_external_inherent_impl() {
    let geometry = ModuleInput {
        name: "geometry".to_string(),
        package_name: None,
        files: vec![(
            "geometry/interval.finch".to_string(),
            r#"
pub enum RangeError {
    case invalidRange
}

pub struct Interval {
    pub let low: Int
    pub let high: Int
}

impl Interval {
    init(low: Int, high: Int) {
        self.low = low
        self.high = high
    }

    pub static func create(low: Int, high: Int) -> Result<Interval, RangeError> {
        if low > high { return .err(.invalidRange) }
        return .ok(Interval(low: low, high: high))
    }
}
"#
            .to_string(),
        )],
    };

    // Reject direct construction in importer
    let bad_ctor = ModuleInput {
        name: "main".to_string(),
        package_name: None,
        files: vec![(
            "main.finch".to_string(),
            "import geometry\nfunc main() { let x = geometry.Interval(low: 9, high: 2) }\n"
                .to_string(),
        )],
    };
    assert!(!check_multi(vec![geometry.clone(), bad_ctor], vec![]).is_ok());

    // Reject `interval.copy(low: 9)` because explicit `init` suppresses `copy`
    let bad_copy = ModuleInput {
        name: "main".to_string(),
        package_name: None,
        files: vec![(
            "main.finch".to_string(),
            r#"
import geometry
func f(_ iv: geometry.Interval) -> geometry.Interval {
    iv.copy(low: 9)
}
"#
            .to_string(),
        )],
    };
    assert!(!check_multi(vec![geometry.clone(), bad_copy], vec![]).is_ok());

    // Reject sibling module inherent `impl geometry.Interval` (and through `typealias`)!
    let bad_impl = ModuleInput {
        name: "main".to_string(),
        package_name: None,
        files: vec![(
            "main.finch".to_string(),
            r#"
import geometry
typealias Span = geometry.Interval
impl Span {
    func width() -> Int { self.high - self.low }
}
"#
            .to_string(),
        )],
    };
    let out = check_multi(vec![geometry, bad_impl], vec![]);
    assert!(!out.is_ok());
    assert!(out.diagnostics.diagnostics().iter().any(|d| {
        d.message
            .contains("inherent `impl Interval` is only allowed in its defining module")
    }));
}

#[test]
fn copy_order_validation_and_class_no_copy() {
    assert_ok(
        r#"
struct Rectangle {
    let width: Int
    let height: Int
    var area: Int { self.width * self.height }
}

func main() {
    let r = Rectangle(width: 3, height: 4)
    let r2 = r.copy(width: 5)
    print(r2.area)
}
"#,
    );

    // Reject reversed label order in `copy`
    assert_reject(
        r#"
struct User {
    let id: Int
    let name: String
    let active: Bool
}
func main() {
    let u = User(id: 1, name: "A", active: false)
    let u2 = u.copy(active: true, name: "B")
}
"#,
        "out of declaration order",
    );

    // Reject unlabeled arg to `copy`
    assert_reject(
        r#"
struct User {
    let active: Bool
}
func main() {
    let u = User(active: false)
    let u2 = u.copy(true)
}
"#,
        "labeled field arguments",
    );

    // Reject `copy` on a `class`
    assert_reject(
        r#"
class Counter {
    var count: Int
}
func main() {
    let c = Counter(count: 0)
    let c2 = c.copy(count: 1)
}
"#,
        "does not have a synthesized `copy`",
    );
}

#[test]
fn reject_public_signature_leaking_private_type() {
    assert_reject(
        r#"
struct Secret {
    let code: Int
}

pub func expose() -> Secret {
    Secret(code: 1)
}
"#,
        "exposes private type `Secret`",
    );
}
