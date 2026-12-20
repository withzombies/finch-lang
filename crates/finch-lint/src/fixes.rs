//! Concrete changes refer to the original source in the checked package.
//! Keep line numbers, Unicode conversions and file writes out of individual rules.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

use finch_diagnostics::{ColorMode, DiagnosticBag, DiagnosticEmitter, SourceMap, Span};
use finch_sema::{
    PackageInput, SemaConfig, SemaOutput, analyze_loaded_package, check_package, module_loader,
    target_env_for,
};
use tempfile::NamedTempFile;

use crate::{LintCode, LintConfig, analyze_checked_package};

/// A single non-empty range. Multi-statement rewrites are indivisible.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LintFix {
    pub code: LintCode,
    pub primary: Span,
    pub span: Span,
    pub replacement: String,
}

impl LintFix {
    pub(crate) fn new(
        map: &SourceMap,
        code: LintCode,
        primary: Span,
        span: Span,
        replacement: String,
    ) -> Option<Self> {
        let original = map.snippet(span)?;
        if primary.file != span.file
            || original.is_empty()
            || original == replacement
            || !code.fixable()
        {
            return None;
        }
        // Source trivia is not represented in HIR. Leave a suggestion when
        // an edit would have to decide where a comment or directive belongs.
        if (original.contains("//") || original.contains("/*")) && has_comment(span, original) {
            return None;
        }
        Some(Self {
            code,
            primary,
            span,
            replacement,
        })
    }
}

// Comments live in the gaps between tokens. Slashes inside a URL or a
// format string are part of a token and do not prevent a rewrite.
fn has_comment(span: Span, text: &str) -> bool {
    let mut bag = DiagnosticBag::new();
    let mut end = 0;
    for token in finch_syntax::lex(span.file, text, &mut bag) {
        let range = token.span.range();
        if text
            .get(end..range.start)
            .is_none_or(|gap| !gap.trim().is_empty())
        {
            return true;
        }
        end = range.end;
    }
    bag.has_errors()
}

/// A source snapshot can be shared by a library and several binaries. Only
/// files selected by the driver are eligible, never generated dependencies.
#[derive(Default)]
pub struct FixPlan {
    files: BTreeMap<String, Change>,
    count: usize,
    preview: String,
}

struct Change {
    original: String,
    edited: String,
}

impl FixPlan {
    /// Plan edits in memory first. Recheck *every* selected target together
    /// before writing anything. An outer edit waits until the inner edit
    /// has been applied and we have fresh spans.
    pub fn prepare<'a>(
        targets: impl IntoIterator<Item = (&'a PackageInput, &'a BTreeSet<String>)>,
        config: &LintConfig,
    ) -> Result<Self, String> {
        let targets: Vec<_> = targets.into_iter().collect();
        let mut plan = Self::default();
        // Bound the cost even for generated input with deep nested simplifications.
        const MAX_PASSES: usize = 12;
        for pass in 0..=MAX_PASSES {
            let mut pending = BTreeMap::<String, (String, Vec<LintFix>)>::new();
            for &(original, selected) in &targets {
                let mut input = original.clone();
                plan.overlay(&mut input);
                let sema = if pass == 0 {
                    check_package(
                        &input,
                        SemaConfig {
                            target: config.target,
                        },
                    )
                } else {
                    check_overlay(&input, config)
                };
                if !sema.is_ok() {
                    let details = DiagnosticEmitter::new(&sema.source_map, ColorMode::Plain)
                        .render_bag(&sema.diagnostics);
                    return Err(format!(
                        "{details}No fixes written. The {} failed to type-check.",
                        if pass == 0 { "input" } else { "proposed edit" }
                    ));
                }
                if pass == MAX_PASSES {
                    continue;
                }
                let analysis = analyze_checked_package(
                    &sema.package,
                    &sema.source_map,
                    config,
                    Some(selected),
                );
                for fix in analysis.fixes {
                    let Some(file) = sema.source_map.get(fix.span.file) else {
                        continue;
                    };
                    if fix.code == LintCode::L0015 && !checked_siblings(file.name(), &input) {
                        // A standalone file might supply the only import used by
                        // a sibling. Only a module-wide check can prove it unused.
                        continue;
                    }
                    if selected.contains(file.name()) && file.name().ends_with(".finch") {
                        let (source, edits) = pending
                            .entry(file.name().to_owned())
                            .or_insert_with(|| (file.source().to_owned(), Vec::new()));
                        if source != file.source() {
                            return Err(format!(
                                "Conflicting snapshots of {}. No fixes written.",
                                file.name()
                            ));
                        }
                        edits.push(fix);
                    }
                }
            }
            let before = plan.count;
            for (name, (source, edits)) in pending {
                plan.rewrite(name, source, edits)?;
            }
            if plan.count == before {
                break;
            }
        }
        Ok(plan)
    }

    fn rewrite(
        &mut self,
        name: String,
        source: String,
        mut edits: Vec<LintFix>,
    ) -> Result<(), String> {
        edits.sort_by_key(|fix| (fix.span.end, std::cmp::Reverse(fix.span.start), fix.code));
        let mut end = 0;
        let mut text = String::with_capacity(source.len());
        for edit in edits {
            let range = edit.span.range();
            if range.start < end {
                continue;
            }
            let Some(previous) = source.get(range.clone()) else {
                return Err(format!("Invalid lint span in {name}. No fixes written."));
            };
            let prefix = &source[end..range.start];
            text.push_str(prefix);
            text.push_str(&edit.replacement);
            end = range.end;
            self.count += 1;
            let line = source[..range.start]
                .bytes()
                .filter(|&c| c == b'\n')
                .count()
                + 1;
            let _ = writeln!(
                self.preview,
                "{name}:{line}  {} ({})",
                edit.code,
                edit.code.name()
            );
            let before = source[..range.start]
                .rsplit_once('\n')
                .map_or(&source[..range.start], |(_, s)| s);
            let after = if previous.ends_with('\n') {
                ""
            } else {
                source[range.end..].split('\n').next().unwrap_or("")
            };
            let old = format!("{before}{previous}{after}");
            let new = format!("{before}{}{after}", edit.replacement);
            for line in old.lines() {
                let _ = writeln!(self.preview, "- {line}");
            }
            for line in new.lines() {
                let _ = writeln!(self.preview, "+ {line}");
            }
        }
        text.push_str(&source[end..]);
        self.files
            .entry(name)
            .or_insert_with(|| Change {
                original: source,
                edited: String::new(),
            })
            .edited = text;
        Ok(())
    }

    pub fn overlay(&self, input: &mut PackageInput) {
        for module in &mut input.modules {
            for (name, source) in &mut module.files {
                if let Some(change) = self.files.get(name) {
                    source.clone_from(&change.edited);
                }
            }
        }
    }

    pub fn count(&self) -> usize {
        self.count
    }

    fn summary(&self) -> String {
        let count = self.count;
        let files = self.files.len();
        let edits = if count == 1 { "fix" } else { "fixes" };
        let paths = if files == 1 { "file" } else { "files" };
        format!("{count} {edits} across {files} {paths}")
    }

    pub fn preview(&self) -> String {
        format!(
            "{}Would apply {}. No files written.\n",
            self.preview,
            self.summary()
        )
    }

    /// Stage the full batch in the source directories, preserving file modes.
    /// Detect stale snapshots and refuse to replace symlinks or special files.
    pub fn write(&self) -> Result<String, String> {
        let mut staged = Vec::new();
        for (file, change) in &self.files {
            let path = Path::new(file);
            let temp = stage(path, change)
                .map_err(|e| format!("Could not stage {file}: {e}. No fixes written."))?;
            staged.push((path, change, temp));
        }
        let mut written: Vec<(&Path, &Change)> = Vec::new();
        for (path, change, temp) in staged {
            if let Err(e) = verify_source(path, change)
                .and_then(|_| temp.persist(path).map_err(|err| err.error))
            {
                let mut note = format!("Could not apply fixes to {}: {e}", path.display());
                for (saved, original) in written {
                    if fs::read_to_string(saved).is_ok_and(|s| s == original.edited) {
                        if let Err(err) = fs::write(saved, &original.original) {
                            let _ = write!(note, "\nCould not restore {}: {err}", saved.display());
                        }
                    } else {
                        let _ = write!(
                            note,
                            "\n{} changed again. Check this file.",
                            saved.display()
                        );
                    }
                }
                return Err(note);
            }
            written.push((path, change));
        }
        Ok(format!("Applied {}.\n", self.summary()))
    }
}

fn checked_siblings(name: &str, input: &PackageInput) -> bool {
    let path = Path::new(name);
    if !path.is_file() {
        return true;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    let dir = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let Ok(mut files) = fs::read_dir(dir) else {
        return false;
    };
    files.all(|entry| {
        let Ok(entry) = entry else { return false };
        let sibling = entry.path();
        sibling.extension().is_none_or(|ext| ext != "finch")
            || input.modules.iter().flat_map(|m| &m.files).any(|(n, _)| {
                Path::new(n) == sibling || Path::new(n) == parent.join(entry.file_name())
            })
    })
}

fn verify_source(path: &Path, change: &Change) -> io::Result<fs::Permissions> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.permissions().readonly() {
        return Err(io::Error::other("expected a writable regular file"));
    }
    if fs::read_to_string(path)? != change.original {
        return Err(io::Error::other("file changed since linting"));
    }
    Ok(meta.permissions())
}

fn stage(path: &Path, change: &Change) -> io::Result<NamedTempFile> {
    let permissions = verify_source(path, change)?;
    let mut file = NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
    file.write_all(change.edited.as_bytes())?;
    file.as_file().set_permissions(permissions)?;
    file.as_file().sync_all()?;
    Ok(file)
}

// A proposed edit to a standard library module is an unsaved buffer. Use
// the same manifest-aware resolution as the editor for the recheck. Never
// write the file just to make its on-disk bytes agree with the candidate.
fn check_overlay(input: &PackageInput, config: &LintConfig) -> SemaOutput {
    let mut diagnostics = DiagnosticBag::new();
    let loaded =
        module_loader::load_editor_package(input, target_env_for(config.target), &mut diagnostics);
    let package = analyze_loaded_package(&loaded, &mut diagnostics).into_typed_package();
    SemaOutput {
        package,
        source_map: loaded.source_map,
        diagnostics,
    }
}
