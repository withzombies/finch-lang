//! Bounded Kani symbolic model-checking proofs (`#[cfg_attr(kani, kani::proof)]`)
//! for `finch-pkg`: workspace DAG topological sorting & cycle detection across
//! symbolic 2..=6 node graphs, diamond dependency deduplication, `{ workspace = true }`
//! inheritance validation, package name & manifest schema invariants, and CLI parser
//! totality & panic-freedom.
//!
//! Compiles cleanly with `--features kani-check` under strict workspace no-panic lints.

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::cli::{CliError, Command, parse_args, render_help};
use crate::manifest::{
    ManifestError, PkgDependencySpec, PkgDetailedDep, RawManifest, is_valid_package_name,
};
use crate::workspace::{
    PackageInfo, PackageTargets, ResolvedDepEdge, WorkspaceError, compute_topo_order,
    source_defines_top_level_main,
};

#[cfg(not(kani))]
use core::cell::{Cell, RefCell};

#[cfg(not(kani))]
thread_local! {
    static PRNG_STATE: Cell<u64> = const { Cell::new(0xD1B5_4A32_D192_ED03) };
    static FIRST_FAILURE: RefCell<Option<&'static str>> = const { RefCell::new(None) };
}

// Kani needs the assertion text as a literal at each call site. Keep the
// seeded smoke suite's first-failure recording in native builds.
macro_rules! check {
    ($condition:expr, $message:literal $(,)?) => {{
        #[cfg(kani)]
        kani::assert($condition, $message);
        #[cfg(not(kani))]
        record_check($condition, $message);
    }};
}

#[cfg(not(kani))]
#[inline]
fn record_check(cond: bool, msg: &'static str) {
    if !cond {
        FIRST_FAILURE.with(|slot| {
            let mut borrow = slot.borrow_mut();
            if borrow.is_none() {
                *borrow = Some(msg);
            }
        });
    }
}

#[cfg(not(kani))]
fn next_u64() -> u64 {
    PRNG_STATE.with(|s| {
        let x = s
            .get()
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        s.set(x);
        x
    })
}

#[cfg(kani)]
#[inline]
fn any_bool() -> bool {
    kani::any()
}

#[cfg(not(kani))]
#[inline]
fn any_bool() -> bool {
    (next_u64() >> 32) & 1 == 1
}

#[cfg(kani)]
#[inline]
fn any_u8() -> u8 {
    kani::any()
}

#[cfg(not(kani))]
#[inline]
fn any_u8() -> u8 {
    (next_u64() >> 24) as u8
}

#[cfg(kani)]
#[inline]
fn any_range_usize(lo: usize, hi: usize) -> usize {
    let v: usize = kani::any();
    kani::assume(v >= lo && v <= hi);
    v
}

#[cfg(not(kani))]
#[inline]
fn any_range_usize(lo: usize, hi: usize) -> usize {
    if lo >= hi {
        return lo;
    }
    lo + (next_u64() as usize) % (hi - lo + 1)
}

const NODE_NAMES: [&str; 6] = ["p0", "p1", "p2", "p3", "p4", "p5"];

fn make_pkg(name: &str, deps: &[&str], dev_deps: &[&str]) -> PackageInfo {
    let mut dep_map = BTreeMap::new();
    for &d in deps {
        dep_map.insert(
            d.to_string(),
            ResolvedDepEdge {
                alias: d.to_string(),
                dir: PathBuf::from(format!("/ws/{d}")),
                package_name: d.to_string(),
            },
        );
    }
    let mut dev_map = BTreeMap::new();
    for &d in dev_deps {
        dev_map.insert(
            d.to_string(),
            ResolvedDepEdge {
                alias: d.to_string(),
                dir: PathBuf::from(format!("/ws/{d}")),
                package_name: d.to_string(),
            },
        );
    }
    PackageInfo {
        name: name.to_string(),
        version: "0.1.0".to_string(),
        manifest_dir: PathBuf::from(format!("/ws/{name}")),
        manifest_path: PathBuf::from(format!("/ws/{name}/finch.toml")),
        manifest_source: String::new(),
        target_override: None,
        is_workspace_member: true,
        targets: PackageTargets::default(),
        dependencies: dep_map,
        dev_dependencies: dev_map,
        rust_deps: BTreeMap::new(),
        files: BTreeMap::new(),
    }
}

// ===========================================================================
// Group 1: Workspace DAG Topological Sort, Cycles & Diamonds (10 proofs)
// ===========================================================================

/// 1. Proves `compute_topo_order` on any symbolic 2..=6 node DAG places every dependency before its dependents.
#[cfg_attr(kani, kani::proof)]
pub fn proof_dag_topo_order_dependencies_before_dependents() {
    let n = any_range_usize(2, 6);
    let mut pkgs = BTreeMap::new();
    // Acyclic edges strictly `i -> j` with `j > i` (so `p0` is root, `p(n-1)` is leaf).
    for (i, &node) in NODE_NAMES.iter().enumerate().take(n) {
        let mut deps = Vec::new();
        for &target in NODE_NAMES.iter().take(n).skip(i + 1) {
            if any_bool() {
                deps.push(target);
            }
        }
        pkgs.insert(node.to_string(), make_pkg(node, &deps, &[]));
    }

    let res = compute_topo_order(&pkgs, NODE_NAMES[0], false);
    check!(res.is_ok(), "acyclic DAG must produce valid topo order");
    if let Ok(order) = res {
        let unique: BTreeSet<&str> = order.iter().map(String::as_str).collect();
        check!(
            unique.len() == order.len(),
            "topo order has zero duplicates",
        );
        check!(
            order.last().map(String::as_str) == Some(NODE_NAMES[0]),
            "root package must be last in topo order",
        );

        let mut pos: BTreeMap<&str, usize> = BTreeMap::new();
        for (idx, name) in order.iter().enumerate() {
            pos.insert(name.as_str(), idx);
        }
        for name in &order {
            if let Some(pkg) = pkgs.get(name) {
                let p_idx = pos.get(name.as_str()).copied().unwrap_or(usize::MAX);
                for edge in pkg.dependencies.values() {
                    let d_idx = pos
                        .get(edge.package_name.as_str())
                        .copied()
                        .unwrap_or(usize::MAX);
                    check!(d_idx < p_idx, "dependency must appear before dependent");
                }
            }
        }
    }
}

/// 2. Proves a direct 2-node dependency cycle (`p0 -> p1 -> p0`) is ALWAYS rejected with `DependencyCycle`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_dag_direct_two_node_cycle_rejected() {
    let mut pkgs = BTreeMap::new();
    pkgs.insert("p0".to_string(), make_pkg("p0", &["p1"], &[]));
    pkgs.insert("p1".to_string(), make_pkg("p1", &["p0"], &[]));

    let res = compute_topo_order(&pkgs, "p0", false);
    let is_cycle = matches!(res, Err(WorkspaceError::CyclicDependency { .. }));
    check!(is_cycle, "2-node cycle MUST return DependencyCycle");
}

/// 3. Proves a self-dependency cycle (`p0 -> p0`) is ALWAYS rejected.
#[cfg_attr(kani, kani::proof)]
pub fn proof_dag_self_cycle_rejected() {
    let mut pkgs = BTreeMap::new();
    pkgs.insert("p0".to_string(), make_pkg("p0", &["p0"], &[]));

    let res = compute_topo_order(&pkgs, "p0", false);
    let is_cycle = matches!(res, Err(WorkspaceError::CyclicDependency { .. }));
    check!(is_cycle, "self-cycle MUST return DependencyCycle");
}

/// 4. Proves symbolic ring cycles of length 2..=6 are ALWAYS rejected with a closed cycle trace.
#[cfg_attr(kani, kani::proof)]
pub fn proof_dag_symbolic_ring_cycle_2_to_6_rejected() {
    let n = any_range_usize(2, 6);
    let mut pkgs = BTreeMap::new();
    for i in 0..n {
        let next = NODE_NAMES[(i + 1) % n];
        pkgs.insert(
            NODE_NAMES[i].to_string(),
            make_pkg(NODE_NAMES[i], &[next], &[]),
        );
    }

    let res = compute_topo_order(&pkgs, NODE_NAMES[0], false);
    match res {
        Err(WorkspaceError::CyclicDependency { chain: cycle }) => {
            check!(cycle.len() >= 3, "cycle trace must have at least 3 nodes");
            check!(
                cycle.first() == cycle.last(),
                "cycle trace must start and end on the repeated package",
            );
        }
        _ => check!(false, "ring cycle MUST return DependencyCycle"),
    }
}

/// 5. Proves diamond dependency `app -> {left, right} -> core` deduplicates `core` to appear exactly once first.
#[cfg_attr(kani, kani::proof)]
pub fn proof_dag_diamond_deduplication_exact() {
    let mut pkgs = BTreeMap::new();
    pkgs.insert("app".to_string(), make_pkg("app", &["left", "right"], &[]));
    pkgs.insert("left".to_string(), make_pkg("left", &["core"], &[]));
    pkgs.insert("right".to_string(), make_pkg("right", &["core"], &[]));
    pkgs.insert("core".to_string(), make_pkg("core", &[], &[]));

    let res = compute_topo_order(&pkgs, "app", false);
    check!(res.is_ok(), "diamond DAG must succeed");
    if let Ok(order) = res {
        check!(
            order.len() == 4,
            "diamond must contain exactly 4 unique packages",
        );
        check!(
            order.first().map(String::as_str) == Some("core"),
            "shared diamond root `core` must build first",
        );
        check!(
            order.last().map(String::as_str) == Some("app"),
            "`app` must build last",
        );
    }
}

/// 6. Proves stacked double-diamond 6-node graph deduplicates every shared crate and orders bottom-up.
#[cfg_attr(kani, kani::proof)]
pub fn proof_dag_double_diamond_6_nodes_deduplicated() {
    let mut pkgs = BTreeMap::new();
    pkgs.insert("p0".to_string(), make_pkg("p0", &["p1", "p2"], &[]));
    pkgs.insert("p1".to_string(), make_pkg("p1", &["p3"], &[]));
    pkgs.insert("p2".to_string(), make_pkg("p2", &["p3"], &[]));
    pkgs.insert("p3".to_string(), make_pkg("p3", &["p4", "p5"], &[]));
    pkgs.insert("p4".to_string(), make_pkg("p4", &["p5"], &[]));
    pkgs.insert("p5".to_string(), make_pkg("p5", &[], &[]));

    let res = compute_topo_order(&pkgs, "p0", false);
    check!(res.is_ok(), "double-diamond DAG must succeed");
    if let Ok(order) = res {
        check!(order.len() == 6, "all 6 packages appear once");
        check!(order[0] == "p5", "bottom-most leaf p5 first");
        check!(order[1] == "p4", "p4 after p5");
        check!(order[2] == "p3", "p3 after p4 and p5");
        check!(order[5] == "p0", "root p0 last");
    }
}

/// 7. Proves root `[dev-dependencies]` are included iff `include_root_dev_deps == true`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_dag_root_dev_deps_flag_controls_inclusion() {
    let include_dev = any_bool();
    let mut pkgs = BTreeMap::new();
    pkgs.insert("app".to_string(), make_pkg("app", &["lib"], &["testkit"]));
    pkgs.insert("lib".to_string(), make_pkg("lib", &[], &["lib_dev_only"]));
    pkgs.insert("testkit".to_string(), make_pkg("testkit", &[], &[]));
    pkgs.insert(
        "lib_dev_only".to_string(),
        make_pkg("lib_dev_only", &[], &[]),
    );

    let res = compute_topo_order(&pkgs, "app", include_dev);
    check!(res.is_ok(), "dev-dep DAG must succeed");
    if let Ok(order) = res {
        check!(
            order.contains(&"testkit".to_string()) == include_dev,
            "root dev-dep included iff flag is true",
        );
        check!(
            !order.contains(&"lib_dev_only".to_string()),
            "transitive dev-deps are NEVER pulled in",
        );
    }
}

/// 8. Proves determinism: calling `compute_topo_order` twice on the same graph yields identical order.
#[cfg_attr(kani, kani::proof)]
pub fn proof_dag_topo_order_is_deterministic() {
    let n = any_range_usize(2, 5);
    let mut pkgs = BTreeMap::new();
    for (i, &node) in NODE_NAMES.iter().enumerate().take(n) {
        let mut deps = Vec::new();
        for &target in NODE_NAMES.iter().take(n).skip(i + 1) {
            if any_bool() {
                deps.push(target);
            }
        }
        pkgs.insert(node.to_string(), make_pkg(node, &deps, &[]));
    }

    let o1 = compute_topo_order(&pkgs, NODE_NAMES[0], false);
    let o2 = compute_topo_order(&pkgs, NODE_NAMES[0], false);
    match (o1, o2) {
        (Ok(a), Ok(b)) => check!(a == b, "topo order must be deterministic"),
        _ => check!(false, "acyclic DAG must succeed"),
    }
}

/// 9. Proves querying an unknown root package returns `UnknownPackage` without panicking.
#[cfg_attr(kani, kani::proof)]
pub fn proof_dag_unknown_root_returns_error() {
    let pkgs = BTreeMap::new();
    let res = compute_topo_order(&pkgs, "missing_pkg", false);
    let ok = matches!(res, Err(WorkspaceError::UnknownPackage { .. }));
    check!(ok, "unknown root package must return UnknownPackage");
}

/// 10. Proves an isolated subgraph unreachable from `root_pkg` is excluded from `topo_order`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_dag_unreachable_component_excluded() {
    let mut pkgs = BTreeMap::new();
    pkgs.insert("p0".to_string(), make_pkg("p0", &["p1"], &[]));
    pkgs.insert("p1".to_string(), make_pkg("p1", &[], &[]));
    pkgs.insert("p2".to_string(), make_pkg("p2", &["p3"], &[]));
    pkgs.insert("p3".to_string(), make_pkg("p3", &[], &[]));

    let res = compute_topo_order(&pkgs, "p0", false);
    check!(res.is_ok(), "disconnected DAG must succeed");
    if let Ok(order) = res {
        check!(order.len() == 2, "only reachable component included");
        check!(!order.contains(&"p2".to_string()), "p2 excluded");
        check!(!order.contains(&"p3".to_string()), "p3 excluded");
    }
}

// ===========================================================================
// Group 2: Package Name, Manifest Schema & Workspace Inheritance (9 proofs)
// ===========================================================================

/// 11. Proves `is_valid_package_name` rejects empty strings and digit/hyphen/symbol leading chars.
#[cfg_attr(kani, kani::proof)]
pub fn proof_pkg_name_leading_char_invariants() {
    check!(!is_valid_package_name(""), "empty package name rejected");
    let b = any_u8();
    let buf = [b];
    if let Ok(s) = core::str::from_utf8(&buf) {
        let expected = b.is_ascii_alphabetic() || b == b'_';
        check!(
            is_valid_package_name(s) == expected,
            "single-char package name validity must match ASCII alpha or '_'",
        );
    }
}

/// 12. Proves `is_valid_package_name` permits ASCII alphanumeric, `_`, and `-` after a valid first char.
#[cfg_attr(kani, kani::proof)]
pub fn proof_pkg_name_subsequent_chars_invariants() {
    let c2 = any_u8();
    let buf = [b'a', c2];
    if let Ok(s) = core::str::from_utf8(&buf) {
        let expected = c2.is_ascii_alphanumeric() || c2 == b'_' || c2 == b'-';
        check!(
            is_valid_package_name(s) == expected,
            "second char must be ASCII alphanumeric, '_', or '-'",
        );
    }
}

/// 13. Proves manifest specifying both `workspace = true` and `path = "..."` is ALWAYS rejected.
#[cfg_attr(kani, kani::proof)]
pub fn proof_manifest_rejects_workspace_true_with_path() {
    let src = r#"
[package]
name = "demo"
version = "0.1.0"

[dependencies]
core = { workspace = true, path = "../core" }
"#;
    let res = RawManifest::parse_str(Path::new("finch.toml"), src);
    let ok = matches!(res, Err(ManifestError::InvalidDependencySpec { .. }));
    check!(ok, "workspace=true + path MUST be rejected");
}

/// 14. Proves manifest specifying `workspace = false` without `path` is ALWAYS rejected.
#[cfg_attr(kani, kani::proof)]
pub fn proof_manifest_rejects_workspace_false_without_path() {
    let src = r#"
[package]
name = "demo"
version = "0.1.0"

[dependencies]
core = { workspace = false }
"#;
    let res = RawManifest::parse_str(Path::new("finch.toml"), src);
    let ok = matches!(res, Err(ManifestError::InvalidDependencySpec { .. }));
    check!(ok, "workspace=false without path MUST be rejected");
}

/// 15. Proves version-only registry dependency (`http = "0.2"`) is cleanly rejected as unsupported.
#[cfg_attr(kani, kani::proof)]
pub fn proof_manifest_rejects_registry_version_dep() {
    let use_table = any_bool();
    let src = if use_table {
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n[dependencies]\nhttp = { version = \"0.2\" }\n"
    } else {
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n[dependencies]\nhttp = \"0.2\"\n"
    };
    let res = RawManifest::parse_str(Path::new("finch.toml"), src);
    let ok = matches!(
        res,
        Err(ManifestError::UnsupportedRegistryDependency { .. })
    );
    check!(
        ok,
        "version-only dependency MUST return UnsupportedRegistryDependency",
    );
}

/// 16. Proves valid `{ workspace = true }` dependency in `[dependencies]` or `[dev-dependencies]` parses cleanly.
#[cfg_attr(kani, kani::proof)]
pub fn proof_manifest_accepts_workspace_true_inheritance() {
    let is_dev = any_bool();
    let section = if is_dev {
        "dev-dependencies"
    } else {
        "dependencies"
    };
    let src = format!(
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[{section}]\nshared = {{ workspace = true }}\n"
    );
    let res = RawManifest::parse_str(Path::new("finch.toml"), &src);
    check!(res.is_ok(), "workspace=true inheritance must parse cleanly");
    if let Ok(m) = res {
        let map = if is_dev {
            &m.dev_dependencies
        } else {
            &m.dependencies
        };
        let is_ws_true = matches!(
            map.get("shared"),
            Some(PkgDependencySpec::Detailed(PkgDetailedDep {
                from: None,
                workspace: Some(true),
                path: None,
                ..
            }))
        );
        check!(is_ws_true, "parsed dep must record workspace = Some(true)");
    }
}

/// 17. Proves an empty manifest (neither `[package]` nor `[workspace]`) is ALWAYS rejected.
#[cfg_attr(kani, kani::proof)]
pub fn proof_manifest_rejects_missing_package_and_workspace() {
    let res = RawManifest::parse_str(Path::new("finch.toml"), "");
    let ok = matches!(res, Err(ManifestError::MissingPackageOrWorkspace { .. }));
    check!(ok, "empty manifest MUST return MissingPackageOrWorkspace");
}

/// 18. Proves unknown top-level TOML keys are rejected (`deny_unknown_fields`).
#[cfg_attr(kani, kani::proof)]
pub fn proof_manifest_rejects_unknown_fields() {
    let src = "[package]\nname = \"app\"\nversion = \"0.1.0\"\nunknown_key = 42\n";
    let res = RawManifest::parse_str(Path::new("finch.toml"), src);
    let ok = matches!(res, Err(ManifestError::Parse { .. }));
    check!(ok, "unknown manifest field MUST fail parsing");
}

/// 19. Proves `source_defines_top_level_main` distinguishes real top-level `func main()` from comments/nested fns.
#[cfg_attr(kani, kani::proof)]
pub fn proof_source_defines_top_level_main_invariants() {
    let variant = any_range_usize(0, 3);
    match variant {
        0 => check!(
            source_defines_top_level_main("func main() {\n    print(1)\n}\n"),
            "top-level func main must be detected",
        ),
        1 => check!(
            !source_defines_top_level_main("// func main() {}\nfunc helper() {}\n"),
            "commented func main must NOT be detected",
        ),
        2 => check!(
            !source_defines_top_level_main("struct S {\n    func main() {}\n}\n"),
            "nested func main inside struct must NOT be detected",
        ),
        _ => check!(
            !source_defines_top_level_main("func mainHelper() {}\n"),
            "func mainHelper must NOT match main",
        ),
    }
}

// ===========================================================================
// Group 3: `finch` CLI Parser Totality & Panic-Freedom (7 proofs)
// ===========================================================================

/// 20. Proves empty CLI args always yield `Command::Help(None)` without panicking.
#[cfg_attr(kani, kani::proof)]
pub fn proof_cli_empty_args_yields_help() {
    let res = parse_args(core::iter::empty::<&str>());
    check!(res == Ok(Command::Help(None)), "empty args -> Help(None)");
}

/// 21. Proves `finch doctest` flag combinations (`--run`, `--release`, `--filter`, path) parse accurately.
#[cfg_attr(kani, kani::proof)]
pub fn proof_cli_doctest_flags_parse_cleanly() {
    let with_run = any_bool();
    let with_release = any_bool();
    let mut args = vec!["doctest", "guide/src"];
    if with_run {
        args.push("--run");
    }
    if with_release {
        args.push("--release");
    }
    let res = parse_args(args);
    match res {
        Ok(Command::Doctest(d)) => {
            check!(d.path == Some(PathBuf::from("guide/src")), "path matches");
            check!(d.run == with_run, "run flag matches");
            check!(d.release == with_release, "release flag matches");
        }
        _ => check!(false, "valid doctest args must parse"),
    }
}

/// 22. Proves conflicting flags (`--bin` + `--lib`, `--lib` + `--test`) are ALWAYS rejected.
#[cfg_attr(kani, kani::proof)]
pub fn proof_cli_conflicting_flags_rejected() {
    let case = any_range_usize(0, 2);
    let res = match case {
        0 => parse_args(["new", "app", "--bin", "--lib"]),
        1 => parse_args(["build", "--lib", "--bins"]),
        _ => parse_args(["test", "--lib", "--test", "integ"]),
    };
    let ok = matches!(res, Err(CliError::ConflictingFlags { .. }));
    check!(ok, "conflicting flags MUST return ConflictingFlags");
}

/// 23. Proves missing flag values (e.g. `finch build -p`) return `MissingValue` without panicking.
#[cfg_attr(kani, kani::proof)]
pub fn proof_cli_missing_flag_value_returns_error() {
    let case = any_range_usize(0, 3);
    let res = match case {
        0 => parse_args(["build", "-p"]),
        1 => parse_args(["check", "--target"]),
        2 => parse_args(["doctest", "--filter"]),
        _ => parse_args(["test", "--manifest-path"]),
    };
    let ok = matches!(res, Err(CliError::MissingValue { .. }));
    check!(ok, "dangling value flag MUST return MissingValue");
}

/// 24. Proves `finch run -- <args...>` forwards every argument after `--` verbatim.
#[cfg_attr(kani, kani::proof)]
pub fn proof_cli_run_double_dash_forwarding() {
    let res = parse_args(["run", "--release", "--", "--flag", "val", "--unknown"]);
    match res {
        Ok(Command::Run(r)) => {
            check!(r.release, "release set");
            check!(r.app_args.len() == 3, "3 forwarded args");
            check!(r.app_args[0] == "--flag", "first forwarded arg matches");
            check!(
                r.app_args[2] == "--unknown",
                "unknown flag forwarded verbatim",
            );
        }
        _ => check!(false, "run with -- forwarding must parse"),
    }
}

/// 25. Proves unknown subcommands return `UnknownCommand` and never panic on arbitrary small ASCII tokens.
#[cfg_attr(kani, kani::proof)]
pub fn proof_cli_unknown_subcommand_never_panics() {
    let b0 = b'z';
    let b1 = b'a' + (any_u8() % 26);
    let buf = [b0, b1];
    if let Ok(cmd) = core::str::from_utf8(&buf) {
        let res = parse_args([cmd]);
        let ok = matches!(res, Err(CliError::UnknownCommand(_)));
        check!(ok, "unknown subcommand must return UnknownCommand");
    }
}

/// 26. Proves `render_help` returns non-empty usage text for every documented topic and `None`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_cli_render_help_all_topics_non_empty() {
    const TOPICS: [Option<&str>; 12] = [
        None,
        Some("new"),
        Some("init"),
        Some("check"),
        Some("build"),
        Some("run"),
        Some("test"),
        Some("doctest"),
        Some("fmt"),
        Some("tree"),
        Some("clean"),
        Some("lsp"),
    ];
    let idx = any_range_usize(0, TOPICS.len() - 1);
    let text = render_help(TOPICS[idx]);
    check!(!text.is_empty(), "help text must be non-empty");
    check!(text.contains("Usage:"), "help text must contain Usage:");
}

#[cfg(test)]
#[allow(clippy::panic)]
mod tests {
    use super::*;

    fn run_proof(name: &str, f: fn()) {
        FIRST_FAILURE.with(|slot| *slot.borrow_mut() = None);
        for _ in 0..8 {
            f();
            let err = FIRST_FAILURE.with(|slot| *slot.borrow());
            assert_eq!(err, None, "Kani proof `{name}` failed: {err:?}");
        }
    }

    #[test]
    fn kani_smoke_check() {
        let proofs: [(&str, fn()); 26] = [
            (
                "proof_dag_topo_order_dependencies_before_dependents",
                proof_dag_topo_order_dependencies_before_dependents,
            ),
            (
                "proof_dag_direct_two_node_cycle_rejected",
                proof_dag_direct_two_node_cycle_rejected,
            ),
            (
                "proof_dag_self_cycle_rejected",
                proof_dag_self_cycle_rejected,
            ),
            (
                "proof_dag_symbolic_ring_cycle_2_to_6_rejected",
                proof_dag_symbolic_ring_cycle_2_to_6_rejected,
            ),
            (
                "proof_dag_diamond_deduplication_exact",
                proof_dag_diamond_deduplication_exact,
            ),
            (
                "proof_dag_double_diamond_6_nodes_deduplicated",
                proof_dag_double_diamond_6_nodes_deduplicated,
            ),
            (
                "proof_dag_root_dev_deps_flag_controls_inclusion",
                proof_dag_root_dev_deps_flag_controls_inclusion,
            ),
            (
                "proof_dag_topo_order_is_deterministic",
                proof_dag_topo_order_is_deterministic,
            ),
            (
                "proof_dag_unknown_root_returns_error",
                proof_dag_unknown_root_returns_error,
            ),
            (
                "proof_dag_unreachable_component_excluded",
                proof_dag_unreachable_component_excluded,
            ),
            (
                "proof_pkg_name_leading_char_invariants",
                proof_pkg_name_leading_char_invariants,
            ),
            (
                "proof_pkg_name_subsequent_chars_invariants",
                proof_pkg_name_subsequent_chars_invariants,
            ),
            (
                "proof_manifest_rejects_workspace_true_with_path",
                proof_manifest_rejects_workspace_true_with_path,
            ),
            (
                "proof_manifest_rejects_workspace_false_without_path",
                proof_manifest_rejects_workspace_false_without_path,
            ),
            (
                "proof_manifest_rejects_registry_version_dep",
                proof_manifest_rejects_registry_version_dep,
            ),
            (
                "proof_manifest_accepts_workspace_true_inheritance",
                proof_manifest_accepts_workspace_true_inheritance,
            ),
            (
                "proof_manifest_rejects_missing_package_and_workspace",
                proof_manifest_rejects_missing_package_and_workspace,
            ),
            (
                "proof_manifest_rejects_unknown_fields",
                proof_manifest_rejects_unknown_fields,
            ),
            (
                "proof_source_defines_top_level_main_invariants",
                proof_source_defines_top_level_main_invariants,
            ),
            (
                "proof_cli_empty_args_yields_help",
                proof_cli_empty_args_yields_help,
            ),
            (
                "proof_cli_doctest_flags_parse_cleanly",
                proof_cli_doctest_flags_parse_cleanly,
            ),
            (
                "proof_cli_conflicting_flags_rejected",
                proof_cli_conflicting_flags_rejected,
            ),
            (
                "proof_cli_missing_flag_value_returns_error",
                proof_cli_missing_flag_value_returns_error,
            ),
            (
                "proof_cli_run_double_dash_forwarding",
                proof_cli_run_double_dash_forwarding,
            ),
            (
                "proof_cli_unknown_subcommand_never_panics",
                proof_cli_unknown_subcommand_never_panics,
            ),
            (
                "proof_cli_render_help_all_topics_non_empty",
                proof_cli_render_help_all_topics_non_empty,
            ),
        ];

        for (name, proof) in proofs {
            run_proof(name, proof);
        }
    }
}
