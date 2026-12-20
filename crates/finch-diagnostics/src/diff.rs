//! Shared unified diff generator for formatting and lint previews.

use std::fmt::Write as _;

const CONTEXT_LINES: usize = 3;
const MAX_DP_CELLS: usize = 4_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffOp<'a> {
    Equal(&'a str),
    Delete(&'a str),
    Insert(&'a str),
}

/// Computes a standard unified diff between `original` and `formatted` for `file_name`.
///
/// Returns `None` when `original == formatted`.
pub fn unified_diff(file_name: &str, original: &str, formatted: &str) -> Option<String> {
    if original == formatted {
        return None;
    }

    let old_lines = split_lines(original);
    let new_lines = split_lines(formatted);
    let old_has_trailing_nl = original.is_empty() || original.ends_with('\n');
    let new_has_trailing_nl = formatted.is_empty() || formatted.ends_with('\n');

    let mut ops = compute_diff_ops(&old_lines, &new_lines);

    // If the final line's trailing newline status differs and it was matched as Equal,
    // split it into Delete + Insert so the diff accurately shows the EOF newline change.
    if old_has_trailing_nl != new_has_trailing_nl
        && matches!(ops.last(), Some(DiffOp::Equal(_)))
        && let Some(last_old) = old_lines.last().copied()
        && let Some(last_new) = new_lines.last().copied()
    {
        let _ = ops.pop();
        ops.push(DiffOp::Delete(last_old));
        ops.push(DiffOp::Insert(last_new));
    }

    let mut out = String::new();
    let _ = writeln!(out, "--- a/{file_name}");
    let _ = writeln!(out, "+++ b/{file_name}");

    let hunks = build_hunks(&ops);
    let total_old = old_lines.len();
    let total_new = new_lines.len();

    for (hunk_start, hunk_end) in hunks {
        let mut old_line_no: usize = 1;
        let mut new_line_no: usize = 1;
        for op in ops.iter().take(hunk_start) {
            match op {
                DiffOp::Equal(_) => {
                    old_line_no = old_line_no.saturating_add(1);
                    new_line_no = new_line_no.saturating_add(1);
                }
                DiffOp::Delete(_) => {
                    old_line_no = old_line_no.saturating_add(1);
                }
                DiffOp::Insert(_) => {
                    new_line_no = new_line_no.saturating_add(1);
                }
            }
        }

        let Some(slice) = ops.get(hunk_start..hunk_end) else {
            continue;
        };

        let mut old_count: usize = 0;
        let mut new_count: usize = 0;
        for op in slice {
            match op {
                DiffOp::Equal(_) => {
                    old_count = old_count.saturating_add(1);
                    new_count = new_count.saturating_add(1);
                }
                DiffOp::Delete(_) => {
                    old_count = old_count.saturating_add(1);
                }
                DiffOp::Insert(_) => {
                    new_count = new_count.saturating_add(1);
                }
            }
        }

        let hdr_old_start = if old_count == 0 {
            old_line_no.saturating_sub(1)
        } else {
            old_line_no
        };
        let hdr_new_start = if new_count == 0 {
            new_line_no.saturating_sub(1)
        } else {
            new_line_no
        };

        let _ = writeln!(
            out,
            "@@ -{hdr_old_start},{old_count} +{hdr_new_start},{new_count} @@"
        );

        let mut cur_old = old_line_no;
        let mut cur_new = new_line_no;
        for op in slice {
            match op {
                DiffOp::Equal(line) => {
                    let _ = writeln!(out, " {line}");
                    cur_old = cur_old.saturating_add(1);
                    cur_new = cur_new.saturating_add(1);
                }
                DiffOp::Delete(line) => {
                    let _ = writeln!(out, "-{line}");
                    if cur_old == total_old && !old_has_trailing_nl {
                        let _ = writeln!(out, "\\ No newline at end of file");
                    }
                    cur_old = cur_old.saturating_add(1);
                }
                DiffOp::Insert(line) => {
                    let _ = writeln!(out, "+{line}");
                    if cur_new == total_new && !new_has_trailing_nl {
                        let _ = writeln!(out, "\\ No newline at end of file");
                    }
                    cur_new = cur_new.saturating_add(1);
                }
            }
        }
    }

    Some(out)
}

fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    trimmed
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect()
}

fn compute_diff_ops<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<DiffOp<'a>> {
    let mut prefix = 0;
    while prefix < old.len() && prefix < new.len() && old.get(prefix) == new.get(prefix) {
        prefix = prefix.saturating_add(1);
    }

    let mut suffix = 0;
    while prefix.saturating_add(suffix) < old.len()
        && prefix.saturating_add(suffix) < new.len()
        && old.get(old.len().saturating_sub(1).saturating_sub(suffix))
            == new.get(new.len().saturating_sub(1).saturating_sub(suffix))
    {
        suffix = suffix.saturating_add(1);
    }

    let old_mid = old
        .get(prefix..old.len().saturating_sub(suffix))
        .unwrap_or(&[]);
    let new_mid = new
        .get(prefix..new.len().saturating_sub(suffix))
        .unwrap_or(&[]);

    let mut ops = Vec::with_capacity(old.len().saturating_add(new.len()));
    for &line in old.iter().take(prefix) {
        ops.push(DiffOp::Equal(line));
    }

    let m = old_mid.len();
    let n = new_mid.len();

    if m == 0 {
        for &line in new_mid {
            ops.push(DiffOp::Insert(line));
        }
    } else if n == 0 {
        for &line in old_mid {
            ops.push(DiffOp::Delete(line));
        }
    } else if m.saturating_mul(n) <= MAX_DP_CELLS {
        let cols = n.saturating_add(1);
        let mut dp = vec![0u32; m.saturating_add(1).saturating_mul(cols)];

        for i in (0..m).rev() {
            for j in (0..n).rev() {
                let val = if old_mid.get(i) == new_mid.get(j) {
                    dp.get(
                        i.saturating_add(1)
                            .saturating_mul(cols)
                            .saturating_add(j.saturating_add(1)),
                    )
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(1)
                } else {
                    let down = dp
                        .get(i.saturating_add(1).saturating_mul(cols).saturating_add(j))
                        .copied()
                        .unwrap_or(0);
                    let right = dp
                        .get(i.saturating_mul(cols).saturating_add(j.saturating_add(1)))
                        .copied()
                        .unwrap_or(0);
                    down.max(right)
                };
                if let Some(slot) = dp.get_mut(i.saturating_mul(cols).saturating_add(j)) {
                    *slot = val;
                }
            }
        }

        let mut i = 0;
        let mut j = 0;
        while i < m && j < n {
            if let (Some(&o), Some(&nw)) = (old_mid.get(i), new_mid.get(j))
                && o == nw
            {
                ops.push(DiffOp::Equal(o));
                i = i.saturating_add(1);
                j = j.saturating_add(1);
            } else {
                let down = dp
                    .get(i.saturating_add(1).saturating_mul(cols).saturating_add(j))
                    .copied()
                    .unwrap_or(0);
                let right = dp
                    .get(i.saturating_mul(cols).saturating_add(j.saturating_add(1)))
                    .copied()
                    .unwrap_or(0);
                if down >= right {
                    if let Some(&o) = old_mid.get(i) {
                        ops.push(DiffOp::Delete(o));
                    }
                    i = i.saturating_add(1);
                } else {
                    if let Some(&nw) = new_mid.get(j) {
                        ops.push(DiffOp::Insert(nw));
                    }
                    j = j.saturating_add(1);
                }
            }
        }
        for &o in old_mid.iter().skip(i) {
            ops.push(DiffOp::Delete(o));
        }
        for &nw in new_mid.iter().skip(j) {
            ops.push(DiffOp::Insert(nw));
        }
    } else {
        for &o in old_mid {
            ops.push(DiffOp::Delete(o));
        }
        for &nw in new_mid {
            ops.push(DiffOp::Insert(nw));
        }
    }

    for &line in old.iter().skip(old.len().saturating_sub(suffix)) {
        ops.push(DiffOp::Equal(line));
    }

    ops
}

fn build_hunks(ops: &[DiffOp<'_>]) -> Vec<(usize, usize)> {
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    let len = ops.len();
    let mut i = 0;

    while i < len {
        let is_change = ops.get(i).is_some_and(|op| !matches!(op, DiffOp::Equal(_)));
        if !is_change {
            i = i.saturating_add(1);
            continue;
        }

        let start = i.saturating_sub(CONTEXT_LINES);
        let mut end = i.saturating_add(1);
        while end < len {
            if ops
                .get(end)
                .is_some_and(|op| !matches!(op, DiffOp::Equal(_)))
            {
                end = end.saturating_add(1);
            } else {
                // Look ahead up to 2 * CONTEXT_LINES for another change to merge hunks.
                let lookahead_limit = end.saturating_add(CONTEXT_LINES.saturating_mul(2)).min(len);
                let next_change = (end..lookahead_limit)
                    .find(|&k| ops.get(k).is_some_and(|op| !matches!(op, DiffOp::Equal(_))));
                if let Some(nc) = next_change {
                    end = nc.saturating_add(1);
                } else {
                    break;
                }
            }
        }
        let hunk_end = end.saturating_add(CONTEXT_LINES).min(len);

        if let Some(last) = hunks.last_mut()
            && start <= last.1
        {
            last.1 = hunk_end;
        } else {
            hunks.push((start, hunk_end));
        }
        i = hunk_end;
    }

    hunks
}

#[cfg(test)]
mod tests {
    use super::unified_diff;

    #[test]
    fn unchanged_returns_none() {
        assert_eq!(unified_diff("a.finch", "let x = 1\n", "let x = 1\n"), None);
    }

    #[test]
    fn single_line_change_formats_standard_hunk() {
        let diff = unified_diff("a.finch", "a\nb\nc\n", "a\nB\nc\n");
        let expected =
            Some("--- a/a.finch\n+++ b/a.finch\n@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n".to_string());
        assert_eq!(diff, expected);
    }
}
