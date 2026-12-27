//! Concrete changes refer to the original source in the checked package.
//! Keep line numbers, Unicode conversions and file writes out of individual rules.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

use finch_diagnostics::{ColorMode, DiagnosticBag, DiagnosticEmitter, FileId, SourceMap, Span};
use finch_sema::{PackageInput, SemaOutput, analyze_loaded_package, module_loader, target_env_for};
use finch_syntax::{ast, parse_with_target};
use tempfile::NamedTempFile;

use crate::{LintCode, LintConfig, analyze_modules};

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

    /// An edit of `span` that keeps the source of `kept`, with its comments.
    pub(crate) fn around(
        map: &SourceMap,
        code: LintCode,
        span: Span,
        kept: Span,
        replacement: String,
    ) -> Option<Self> {
        for edge in [
            Span::new(span.file, span.start, kept.start),
            Span::new(span.file, kept.end, span.end),
        ] {
            if has_comment(edge, map.snippet(edge)?) {
                return None;
            }
        }
        code.fixable().then_some(Self {
            code,
            primary: span,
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

#[cfg(any(kani, test))]
mod contracts;
mod repairs;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EditAction {
    SkipOverlap,
    Invalid,
    Apply,
}

// Only an accepted edit advances the cursor. Its end is the start of the
// untouched prefix for the next edit. Equal endpoints are adjacent.
#[cfg_attr(kani, kani::ensures(|result: &EditAction| contracts::valid_decision(text, cursor, start, end, *result)))]
fn classify_edit(text: &str, cursor: usize, start: usize, end: usize) -> EditAction {
    if start < cursor {
        EditAction::SkipOverlap
    } else if text.is_char_boundary(cursor) && text.get(start..end).is_some() {
        EditAction::Apply
    } else {
        EditAction::Invalid
    }
}

/// A source snapshot can be shared by a library and several binaries. Only
/// files selected by the driver are eligible, never generated dependencies.
#[derive(Clone, Default)]
pub struct FixPlan {
    files: BTreeMap<String, Change>,
    count: usize,
    /// The input has errors, and safe edits remove at least one.
    repaired: bool,
    /// Errors that remain after every safe repair.
    unresolved: Option<String>,
}

#[derive(Clone)]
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
        let target_env = target_env_for(config.target);
        // Reuse parsed ASTs for unchanged files across fix iterations; only
        // re-parse files whose text or `FileId` changed.
        let mut ast_cache = HashMap::<(usize, String), (FileId, String, ast::SourceFile)>::new();
        let mut plan = Self::default();
        // Bound the cost even for generated input with deep nested simplifications.
        const MAX_PASSES: usize = 12;
        plan.unresolved = plan.repair(&targets, config, MAX_PASSES)?;
        plan.repaired = plan.count != 0;
        if plan.unresolved.is_some() {
            return Ok(plan);
        }
        for pass in 0..=MAX_PASSES {
            let mut pending = BTreeMap::<String, (String, Vec<LintFix>)>::new();
            for (target_idx, &(original, selected)) in targets.iter().enumerate() {
                let mut input = original.clone();
                plan.overlay(&mut input);
                let sema = plan.check(&input, config);
                if !sema.is_ok() {
                    let details = render(&sema);
                    return Err(format!(
                        "{details}No fixes written. The proposed edit failed to type-check."
                    ));
                }
                if pass == MAX_PASSES {
                    continue;
                }
                let mut parse_bag = DiagnosticBag::new();
                let mut selected_keys = Vec::new();
                for sf in sema
                    .source_map
                    .files()
                    .iter()
                    .filter(|sf| selected.contains(sf.name()))
                {
                    let key = (target_idx, sf.name().to_owned());
                    let needs_parse = ast_cache
                        .get(&key)
                        .is_none_or(|(id, src, _)| *id != sf.id() || src != sf.source());
                    if needs_parse {
                        let parsed =
                            parse_with_target(sf.id(), sf.source(), target_env, &mut parse_bag);
                        ast_cache.insert(key.clone(), (sf.id(), sf.source().to_owned(), parsed));
                    }
                    selected_keys.push(key);
                }
                let ast_refs: Vec<&ast::SourceFile> = selected_keys
                    .iter()
                    .filter_map(|key| ast_cache.get(key).map(|(_, _, file)| file))
                    .collect();
                let analysis = analyze_modules(
                    &sema.package.modules,
                    &sema.package.conformances,
                    &sema.package.exit_summaries,
                    &sema.package.callback_summaries,
                    &sema.source_map,
                    config,
                    ast_refs,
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
            for (name, (source, mut edits)) in pending {
                edits.sort_by_key(|fix| fix.code);
                let edits = edits.into_iter().map(|fix| (fix.span, fix.replacement));
                plan.rewrite(name, source, edits.collect())?;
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
        mut edits: Vec<(Span, String)>,
    ) -> Result<(), String> {
        edits.sort_by_key(|(span, _)| (span.end, std::cmp::Reverse(span.start)));
        let mut end = 0;
        let mut text = String::with_capacity(source.len());
        for (span, replacement) in edits {
            let range = span.range();
            match classify_edit(&source, end, range.start, range.end) {
                EditAction::SkipOverlap => continue,
                EditAction::Invalid => {
                    return Err(format!("Invalid lint span in {name}. No fixes written."));
                }
                EditAction::Apply => {}
            }
            let prefix = &source[end..range.start];
            text.push_str(prefix);
            text.push_str(&replacement);
            end = range.end;
            self.count += 1;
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

    /// Check the edited text for the warnings that remain. A preview shows
    /// those of the text on disk, unless that text has errors.
    pub fn checks_edited_text(&self, dry_run: bool) -> bool {
        !dry_run || self.repaired
    }

    /// Write or preview the plan and return the text for the user. If some
    /// errors have no safe repair, the rules did not run, and that is an error.
    pub fn finish(&self, dry_run: bool) -> Result<String, String> {
        let report = if dry_run {
            self.preview()
        } else {
            self.write()?
        };
        match &self.unresolved {
            Some(errors) => Err(format!(
                "these errors remain after the fixes:\n{errors}{report}"
            )),
            None => Ok(report),
        }
    }

    fn summary(&self) -> String {
        let count = self.count;
        let files = self.files.len();
        let edits = if count == 1 { "fix" } else { "fixes" };
        let paths = if files == 1 { "file" } else { "files" };
        format!("{count} {edits} across {files} {paths}")
    }

    /// Diff the final rechecked text once per file. Several fixes may affect
    /// a single line or become possible only after an earlier pass.
    pub fn preview(&self) -> String {
        let mut text = String::new();
        for (path, change) in &self.files {
            if let Some(diff) =
                finch_diagnostics::diff::unified_diff(path, &change.original, &change.edited)
            {
                text.push_str(&diff);
            }
        }
        let _ = writeln!(text, "Would apply {}. No files written.", self.summary());
        text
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

fn render(sema: &SemaOutput) -> String {
    DiagnosticEmitter::new(&sema.source_map, ColorMode::Plain).render_bag(&sema.diagnostics)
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
