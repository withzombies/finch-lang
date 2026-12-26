//! The two sides of a comparison that did not hold, for the output of a test.

use core::fmt::Write as _;

use crate::debug_string;

/// The most bytes that one value, or one line of it, takes up.
const LIMIT: usize = 256;
/// Text before the first difference that stays readable.
const LEAD: usize = 80;
/// The most lines shown from each side.
const LINES: usize = 12;

/// The lines after `#expect(...)`, each after a line break. An empty
/// `relation` means that both sides should be equal. `are_texts` tells that
/// the sides are texts and not the `Debug` output of other values.
pub fn comparison(
    label: &str,
    relation: &str,
    actual: &str,
    expected: &str,
    are_texts: bool,
) -> String {
    if relation.is_empty() && actual != expected {
        if are_texts && actual.contains('\n') && expected.contains('\n') {
            return by_lines(label, actual, expected);
        }
        if actual.len().max(expected.len()) > LIMIT {
            let start = actual
                .bytes()
                .zip(expected.bytes())
                .take_while(|(a, b)| a == b)
                .count();
            let actual = excerpt(actual, start.saturating_sub(LEAD), are_texts);
            let expected = excerpt(expected, start.saturating_sub(LEAD), are_texts);
            return format!("\n  {label} was {actual}\n  expected {expected}");
        }
    }
    let actual = excerpt(actual, 0, are_texts);
    let expected = excerpt(expected, 0, are_texts);
    format!("\n  {label} was {actual}\n  expected {relation}{expected}")
}

/// At most [`LIMIT`] bytes of `text`, from about `start` on.
fn excerpt(text: &str, start: usize, quoted: bool) -> String {
    let mut start = if text.len() <= LIMIT {
        0
    } else {
        start.min(text.len())
    };
    while !text.is_char_boundary(start) {
        start = start.saturating_sub(1);
    }
    let mut end = start.saturating_add(LIMIT).min(text.len());
    while !text.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    let part = text.get(start..end).unwrap_or_default();
    let part = if quoted {
        debug_string(part, usize::MAX).unwrap_or_default()
    } else {
        part.to_owned()
    };
    let before = if start > 0 { "…" } else { "" };
    let after = if end < text.len() { "…" } else { "" };
    format!("{before}{part}{after}")
}

/// What stands between the lines that both texts begin and end with.
fn by_lines(label: &str, actual: &str, expected: &str) -> String {
    let actual: Vec<&str> = actual.split('\n').collect();
    let expected: Vec<&str> = expected.split('\n').collect();
    let same = |(a, b): &(&&str, &&str)| a == b;
    let before = actual.iter().zip(&expected).take_while(same).count();
    let rest = actual.len().min(expected.len()) - before;
    let after = actual
        .iter()
        .rev()
        .zip(expected.iter().rev())
        .take(rest)
        .take_while(same)
        .count();
    let line = before + 1;
    let mut out = format!("\n  {label} differs from line {line} on, - expected, + found");
    if let Some(shared) = before.checked_sub(1).and_then(|last| actual.get(last)) {
        push_line(&mut out, ' ', shared);
    }
    for (sign, lines) in [('-', &expected), ('+', &actual)] {
        let changed = lines.get(before..lines.len() - after).unwrap_or_default();
        for line in changed.iter().take(LINES) {
            push_line(&mut out, sign, line);
        }
        if let Some(more) = changed.len().checked_sub(LINES).filter(|more| *more > 0) {
            let _ = write!(out, "\n  {sign} … and {more} more lines");
        }
    }
    if let Some(shared) = actual.get(actual.len() - after) {
        push_line(&mut out, ' ', shared);
    }
    out
}

/// A line keeps its spelling, apart from characters that nobody can see.
fn push_line(out: &mut String, sign: char, line: &str) {
    out.push_str("\n  ");
    out.push(sign);
    out.push(' ');
    for ch in excerpt(line, 0, false).chars() {
        if ch.is_control() {
            out.extend(ch.escape_default());
        } else {
            out.push(ch);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_values_stand_below_each_other() {
        assert_eq!(
            comparison("n", "< ", "14", "12", false),
            "\n  n was 14\n  expected < 12"
        );
        assert_eq!(
            comparison("a", "", "a\tb", "c", true),
            "\n  a was \"a\\tb\"\n  expected \"c\""
        );
        // Only one of them has lines.
        assert_eq!(
            comparison("a", "", "a\nb", "c", true),
            "\n  a was \"a\\nb\"\n  expected \"c\""
        );
    }

    #[test]
    fn long_values_are_cut_around_their_first_difference() {
        let start = "🐦".repeat(1000);
        let end = "z".repeat(1000);
        let shown = comparison(
            "page",
            "",
            &format!("{start}Robin{end}"),
            &format!("{start}Wren{end}"),
            true,
        );
        let lines: Vec<&str> = shown.lines().collect();
        assert_eq!(lines.len(), 3, "{shown}");
        assert!(lines[1].starts_with("  page was …\"🐦"), "{shown}");
        assert!(lines[1].contains("🐦Robinz") && lines[1].ends_with("z\"…"));
        assert!(lines[2].starts_with("  expected …\"🐦") && lines[2].contains("🐦Wrenz"));
        assert!(lines.iter().all(|line| line.len() <= LIMIT + 32));

        // One is the start of the other.
        let shown = comparison("page", "", &start, &format!("{start}!"), true);
        assert!(
            shown
                .lines()
                .all(|line| line.contains('🐦') || line.is_empty())
        );
        assert!(shown.ends_with("🐦!\""), "{shown}");

        // The start tells the most if the sides should differ.
        let shown = comparison("page", "!= ", &start, &start, false);
        assert!(shown.contains("page was 🐦") && shown.contains("expected != 🐦"));
        assert!(shown.ends_with('…'));
    }

    #[test]
    fn texts_of_several_lines_show_the_lines_that_differ() {
        let shown = comparison(
            "page",
            "",
            "<ul>\nRobin\tA\n</ul>\n",
            "<ul>\nWren\nOwl\n</ul>\n",
            true,
        );
        assert_eq!(
            shown,
            "\n  page differs from line 2 on, - expected, + found\n    <ul>\n  - Wren\n  - Owl\n  + Robin\\tA\n    </ul>"
        );
        // Repeated lines at the seam belong to only one of the ends.
        assert_eq!(
            comparison("t", "", "a\na\nb", "a\nb", true),
            "\n  t differs from line 2 on, - expected, + found\n    a\n  + a\n    b"
        );
        // A final line break counts.
        assert_eq!(
            comparison("t", "", "a\nb\n", "a\nb", true),
            "\n  t differs from line 3 on, - expected, + found\n    b\n  + "
        );
        let many = |ch: char| format!("start\n{}", format!("{ch}\n").repeat(100));
        let shown = comparison("t", "", &many('x'), &many('y'), true);
        assert!(shown.contains("  - … and 88 more lines"), "{shown}");
        assert_eq!(shown.lines().count(), 30, "{shown}");
    }
}
