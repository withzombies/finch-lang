//! Markdown fenced ` ```finch ` block info-string parser and nested-fence-aware
//! block extraction.

use std::path::Path;

use finch_abi::SupportedTarget;

use super::fence::{is_closing_fence, parse_opening_fence};
use super::{DoctestBlock, DoctestLocation, DoctestMode};
use crate::driver::DriverError;
use crate::stdlib_docs::{Origins, Reference};

/// Parses a Markdown code fence info string (the text after ```` ``` ```` or `~~~`).
///
/// Returns `Some(DoctestMode)` when the first comma- or whitespace-delimited token is
/// `"finch"`, and `None` for any other language (such as `"rust"`, `"swift"`, `"sh"`,
/// or `"finchx"`).
pub fn parse_fence_info(info: &str) -> Option<DoctestMode> {
    let trimmed = info.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut tokens = trimmed
        .split(|c: char| c == ',' || c.is_ascii_whitespace())
        .filter(|tok| !tok.is_empty());

    let lang = tokens.next()?;
    if lang != "finch" {
        return None;
    }

    let mut mode = DoctestMode::Check;
    for modifier in tokens {
        match modifier {
            "ignore" => return Some(DoctestMode::Ignore),
            "compile_fail" => mode = DoctestMode::CompileFail,
            "no_run" if mode != DoctestMode::CompileFail => {
                mode = DoctestMode::NoRun;
            }
            _ => {}
        }
    }

    Some(mode)
}

/// Extracts all Finch fenced code blocks from a Markdown document in source order.
///
/// Properly tracks outer fence character (`` ` `` or `~`) and length so nested fences
/// inside outer non-Finch blocks (e.g. ```` ````markdown ```` showing ```` ```finch ````)
/// are not misclassified.
pub fn extract_markdown_doctests(path: &Path, markdown: &str) -> Vec<DoctestBlock> {
    extract_fences(path, markdown, &Origins::new())
}

/// Expand once for both the CLI and mdBook. Parse the final chapter, so an
/// enclosing Markdown fence, hidden line or repeated snippet keeps its meaning.
pub(super) fn chapter_doctests(
    reference: &mut Reference,
    path: &Path,
    markdown: &mut String,
    target: SupportedTarget,
) -> Result<Vec<DoctestBlock>, DriverError> {
    let origins = reference.expand(path, markdown, target)?;
    Ok(extract_fences(path, markdown, &origins))
}

pub(crate) fn extract_fences(path: &Path, markdown: &str, origins: &Origins) -> Vec<DoctestBlock> {
    struct ActiveFence {
        fence_char: char,
        fence_len: usize,
        finch_mode: Option<DoctestMode>,
        start_line: usize,
        start_byte: usize,
        body: String,
    }

    let mut blocks = Vec::new();
    let mut active: Option<ActiveFence> = None;
    let mut finch_index: usize = 0;
    let mut offset = 0;

    for (zero_idx, raw_line) in markdown.split('\n').enumerate() {
        let line_no = zero_idx + 1;
        let start_byte = offset;
        offset += raw_line.len() + 1;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);

        if let Some(mut fence) = active.take() {
            if is_closing_fence(line, fence.fence_char, fence.fence_len) {
                if let Some(mode) = fence.finch_mode {
                    finch_index += 1;
                    let (file, start_line) = origins
                        .get(&fence.start_byte)
                        .cloned()
                        .unwrap_or_else(|| (path.to_owned(), fence.start_line));
                    blocks.push(DoctestBlock {
                        location: DoctestLocation {
                            file,
                            start_line,
                            index: finch_index,
                            mode,
                        },
                        raw_source: fence.body,
                    });
                }
            } else {
                if line_no > fence.start_line + 1 {
                    fence.body.push('\n');
                }
                fence.body.push_str(line);
                active = Some(fence);
            }
            continue;
        }

        if let Some((fence_char, fence_len, info)) = parse_opening_fence(line) {
            let finch_mode = parse_fence_info(info);
            active = Some(ActiveFence {
                fence_char,
                fence_len,
                finch_mode,
                start_line: line_no,
                start_byte,
                body: String::new(),
            });
        }
    }

    blocks
}
