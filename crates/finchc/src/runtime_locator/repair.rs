//! Say how to replace a runtime that this compiler did not expect. The right
//! command depends on where the compiler and the file are.

use super::{
    FINCH_RT_LIB_ENV, RUNTIME_LIB_NAME, RuntimeSearchConfig, cross_triple, expected_sources,
    find_finch_workspace_root, installed_by_cargo, source_checkout,
};
use std::path::{Path, PathBuf};

/// Who chose the file.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Choice {
    Option,
    Environment,
    Search,
}

/// True when the checkout still has the sources that this compiler expects.
pub(super) fn builds_a_match(config: &RuntimeSearchConfig, root: &Path) -> bool {
    finch_stamp::of(root).is_ok_and(|sources| sources == expected_sources(config))
}

/// One sentence that starts with a verb.
pub(super) fn advice(
    config: &RuntimeSearchConfig,
    exe: Option<&Path>,
    path: &Path,
    choice: Choice,
) -> String {
    if let Some(tools) = exe.and_then(build_directory)
        && let Some(root) = find_finch_workspace_root(tools).or_else(|| source_checkout(config))
    {
        let root_name = root.display();
        if !builds_a_match(config, &root) {
            let release = release_flag(tools);
            return format!(
                "The checkout has changed since this compiler was built. Run `cargo build --locked{release} -p finch-pkg -p finchc -p finch-lsp -p finch-rt` in `{root_name}`"
            );
        }
        if let Some(profile) = built_beside(config, tools, path) {
            let release = release_flag(&profile);
            let target = cross_triple(config)
                .map(|triple| format!(" --target {triple}"))
                .unwrap_or_default();
            return format!(
                "Run `cargo build --locked{release}{target} -p finch-rt` in `{root_name}`"
            );
        }
    }
    match choice {
        Choice::Option => {
            return "Leave out `--runtime-lib`, and the compiler looks for a matching runtime"
                .into();
        }
        Choice::Environment => {
            return format!(
                "Run `unset {FINCH_RT_LIB_ENV}`, and the compiler looks for a matching runtime"
            );
        }
        Choice::Search => {}
    }
    if let Some(exe) = exe
        && installed_by_cargo(exe)
        && let Some(root) = source_checkout(config)
        && let Some(prefix) = exe.parent().and_then(Path::parent)
    {
        return format!(
            "Run `{}/scripts/install-finch.sh {}` to install the tools and their runtime together",
            root.display(),
            prefix.display()
        );
    }
    "Unpack the Finch package again and keep its `bin` and `lib` directories together".into()
}

/// Cargo's output directory for a profile, when the compiler is still in it.
/// An installed compiler is in a directory named `bin`.
fn build_directory(exe: &Path) -> Option<&Path> {
    let dir = exe.parent()?;
    if dir.ends_with("bin") {
        None
    } else if dir.ends_with("deps") {
        dir.parent()
    } else {
        Some(dir)
    }
}

/// The profile directory of a runtime in the same Cargo target directory as
/// the compiler. The command above replaces only such a file.
fn built_beside(config: &RuntimeSearchConfig, tools: &Path, path: &Path) -> Option<PathBuf> {
    let mut target = tools.parent()?.canonicalize().ok()?;
    if let Some(triple) = cross_triple(config) {
        target.push(triple);
    }
    let path = path.canonicalize().ok()?;
    ["debug", "release"]
        .map(|profile| target.join(profile))
        .into_iter()
        .find(|profile| path == profile.join(RUNTIME_LIB_NAME))
}

fn release_flag(profile: &Path) -> &'static str {
    if profile.ends_with("release") {
        " --release"
    } else {
        ""
    }
}
