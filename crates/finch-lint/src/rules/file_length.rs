//! L0014 measures what a reader sees, including documentation and tests.

use crate::rules::LintContext;
use crate::{FileId, LintCode, Span};

pub const MAX_LINES: usize = 500;

pub fn check_file(id: FileId, ctx: &mut LintContext<'_>) {
    let Some(file) = ctx.source_map.get(id) else {
        return;
    };
    // The source map includes a cursor position after the last newline.
    // Counting it as a line would make adding a final newline trigger a warning.
    let lines = file.line_count() - usize::from(file.is_empty() || file.source().ends_with('\n'));
    if lines <= MAX_LINES {
        return;
    }
    let Some(range) = file.line_range(MAX_LINES) else {
        return;
    };
    // Anchor the warning at the first excess line, but check suppressions on
    // the file. A local allow in the function crossing line 501 is unrelated.
    let start = range.start as u32;
    ctx.emit_warning_with_candidates(
        LintCode::L0014,
        Span::from_offsets(id, start, start),
        &[file.full_span()],
        format!("file has {lines} lines, above the recommended {MAX_LINES}"),
        format!("line {} starts here", MAX_LINES + 1),
        "group related declarations or tests in a sibling .finch file in the same module",
        None,
    );
}
