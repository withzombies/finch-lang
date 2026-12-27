//! Which input files are the toolchain's own standard library sources, and
//! the diagnostics for copies of them that this compiler cannot trust.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use finch_diagnostics::{Diagnostic, DiagnosticBag, FileId, SourceMap, codes};

use super::{LoadedModule, LoadedPackage, STDLIB_MODULES, embedded_stdlib_sources};
use crate::ids::ModuleId;

/// The checkout this compiler was built from. The embedded manifest names
/// its files relative to this directory.
fn checkout_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Resolve only canonical files named by the toolchain's embedded manifest.
/// Editors also use this to group files in logical modules that share a
/// directory, for example math and collections under stdlib/core.
pub fn toolchain_manifest_member(path: &Path) -> Option<(ModuleId, &'static str)> {
    let (owner, _, contents) = toolchain_entry(&path.canonicalize().ok()?)?;
    Some((owner, contents))
}

/// Diagnose a directory with a new sibling that this compiler doesn't list.
/// This is deliberately separate from granting access to private declarations.
/// Only registered siblings tell us which modules might have lost their builtins.
pub(crate) fn unlisted_toolchain_source(
    module: &LoadedModule,
    sources: &SourceMap,
) -> Option<(FileId, HashSet<&'static str>)> {
    if !module.trusted_toolchain.is_empty() || module.files.len() < 2 {
        return None;
    }
    let first = sources.get(module.files.first()?.file)?;
    let directory = Path::new(first.name()).parent()?;
    let parent = directory.canonicalize().ok()?;
    if parent.parent()? != checkout_root().join("stdlib").canonicalize().ok()? {
        return None;
    }
    let mut owners = HashSet::new();
    let mut extra = None;
    for file in &module.files {
        let path = Path::new(sources.get(file.file)?.name());
        if path.parent()? != directory {
            return None;
        }
        if let Some((id, _)) = toolchain_manifest_member(path) {
            owners.insert(embedded_stdlib_sources(id)?.0);
        } else {
            extra.get_or_insert(file.file);
        }
    }
    Some((extra?, owners))
}

/// A downloaded compiler can check public clients, but a copy of the
/// implementation lacks its private runtime declarations and native imports.
/// Explain the failed lookup only when the entire input matches the embedded
/// sources. This must never grant trust or mask errors in an edited file.
pub(crate) fn copied_stdlib_diagnostic(
    loaded: &LoadedPackage,
    bag: &DiagnosticBag,
) -> Option<Diagnostic> {
    let module = loaded.modules.get(&loaded.root_module)?;
    if !module.trusted_toolchain.is_empty() {
        return None;
    }
    let cause = bag.diagnostics().iter().find(|error| {
        // A native import resolves to the module itself, or a private
        // function is missing. Other failures keep their own diagnostics.
        error
            .code
            .is_some_and(|code| matches!(code, codes::E0202 | codes::E0233))
    })?;
    let span = cause.primary_span()?;
    let source = loaded.source_map.get(span.file)?;
    let directory = Path::new(source.name()).parent()?;
    let absolute = std::path::absolute(directory).ok()?;
    if absolute.parent()?.file_name()? != "stdlib" || absolute.file_name()?.to_str()? != module.name
    {
        return None;
    }
    // Some directories (notably core) contain several logical modules.
    // Require a complete directory, with no missing or duplicate members.
    let relative = Path::new("stdlib").join(&module.name);
    let mut expected = HashMap::new();
    for &(_, id) in STDLIB_MODULES {
        if let Some((owner, entries)) = embedded_stdlib_sources(id) {
            for &(name, contents) in entries {
                let path = Path::new(name);
                if path.parent() == Some(&relative) {
                    expected.insert(path.file_name()?, (owner, contents));
                }
            }
        }
    }
    if expected.len() != module.files.len() {
        return None;
    }
    let mut members = HashMap::new();
    for file in &module.files {
        let source = loaded.source_map.get(file.file)?;
        let path = Path::new(source.name());
        if path.parent()? != directory {
            return None;
        }
        let (owner, embedded) = expected.remove(path.file_name()?)?;
        if source.source() != embedded {
            return None;
        }
        members.insert(file.file, owner);
    }
    // Preserve diagnostics from an import or from the compiler itself.
    for diagnostic in bag.diagnostics() {
        if diagnostic.code.is_none() || !members.contains_key(&diagnostic.primary_span()?.file) {
            return None;
        }
    }
    let owner = members.get(&span.file)?;
    Some(Diagnostic::error("these standard library sources are outside the compiler's checkout")
        .with_code(codes::E0206)
        .with_primary_label(span, "this module needs private declarations from its own checkout")
        .with_note(format!("Use `import {owner}` to call the installed library from your program."))
        .with_help("To test these sources, run `cargo build --release --locked -p finchc -p finch-rt` in this checkout and retry with `target/release/finchc`."))
}

fn toolchain_entry(file: &Path) -> Option<(ModuleId, &'static str, &'static str)> {
    let root = checkout_root().canonicalize().ok()?;
    let relative = file.strip_prefix(&root).ok()?;
    STDLIB_MODULES.iter().find_map(|&(_, id)| {
        let (_, entries) = embedded_stdlib_sources(id)?;
        entries.iter().find_map(|&(source, contents)| {
            (Path::new(source) == relative).then_some((id, source, contents))
        })
    })
}

#[derive(Default)]
pub(super) struct ToolchainSources {
    pub(super) owners: Vec<ModuleId>,
    pub(super) paths: HashSet<&'static str>,
}

/// A directory check may combine several genuine manifest entries in
/// stdlib/core. Reject the whole group on the first unrecognized file,
/// mismatched contents or directory change. Only editors can supply
/// unsaved text. Register each owner once, in manifest order.
pub(super) fn trusted_toolchain_source(
    files: &[(String, String)],
    editor: bool,
) -> Option<ToolchainSources> {
    let mut owners = HashSet::new();
    let mut paths = HashSet::new();
    let mut directory = None;
    for (name, text) in files {
        let file = Path::new(name).canonicalize().ok()?;
        let (member, source, embedded) = toolchain_entry(&file)?;
        if !editor && embedded != text && fs::read_to_string(&file).as_ref().ok() != Some(text) {
            return None;
        }
        let parent = file.parent()?;
        if directory.as_deref().is_some_and(|dir| dir != parent) {
            return None;
        }
        directory = Some(parent.to_path_buf());
        owners.insert(member);
        paths.insert(source);
    }
    let owners = STDLIB_MODULES
        .iter()
        .filter_map(|&(_, id)| owners.remove(&id).then_some(id))
        .collect();
    Some(ToolchainSources { owners, paths })
}

/// A direct `finchc test stdlib/http/http.finch` still checks the complete
/// HTTP module. Use the selected file's manifest owner, not every source in
/// its directory (several modules live in `core`). The editor has already
/// supplied any open buffers, which take precedence over files on disk.
pub(super) fn toolchain_siblings(
    selected: &mut ToolchainSources,
    bag: &mut DiagnosticBag,
) -> Vec<(String, String)> {
    let mut siblings = Vec::new();
    for &owner in &selected.owners {
        let Some((_, files)) = embedded_stdlib_sources(owner) else {
            continue;
        };
        for &(name, _) in files {
            if !selected.paths.insert(name) {
                continue;
            }
            let path = checkout_root().join(name);
            let canonical = path.canonicalize().ok().filter(|p| {
                toolchain_entry(p).is_some_and(|(id, source, _)| id == owner && source == name)
            });
            if let Some(path) = canonical
                && let Ok(text) = fs::read_to_string(&path)
            {
                siblings.push((path.display().to_string(), text));
            } else {
                bag.emit(Diagnostic::error(format!(
                    "could not load standard library source `{name}`"
                )));
            }
        }
    }
    siblings
}
