//! The former interpolation, `\(expr)` and `\#(expr)`. A string that uses it
//! gets one error, which labels each use and shows the f-string to write.

use finch_diagnostics::{Diagnostic, DiagnosticBag, codes};

use super::cursor::Cursor;
use super::fields::FieldTokens;
use super::{Mode, lex_loop};

/// The longest corrected string to print in a help message.
const MAX_SUGGESTION: usize = 100;

/// Each `\(` found so far in one string literal.
pub(super) struct OldFields {
    start: usize,
    open_end: usize,
    hashes: usize,
    formatted: bool,
    /// Byte ranges from the backslash to the closing parenthesis.
    uses: Vec<(usize, usize)>,
    /// A use has no closing parenthesis or contains another old string.
    irregular: bool,
}

impl OldFields {
    pub(super) fn new(start: usize, open_end: usize, hashes: usize, formatted: bool) -> Self {
        Self {
            start,
            open_end,
            hashes,
            formatted,
            uses: Vec::new(),
            irregular: false,
        }
    }

    /// Read to the matching parenthesis. The opening one is consumed. The
    /// tokens become a field, so an editor still sees the expression. `None`
    /// means that nothing closes it and the rest is ordinary text.
    pub(super) fn read(
        &mut self,
        cursor: &mut Cursor<'_>,
        escape: usize,
        bag: &mut DiagnosticBag,
    ) -> Option<FieldTokens> {
        let end = cursor.pos();
        let open = cursor.span(escape, end);
        // Only the outermost use goes back to its parenthesis. If each level
        // did, the time to read nested uses would double with every level.
        let outermost = !std::mem::replace(&mut cursor.in_old_field, true);
        let mut inner = DiagnosticBag::new();
        let mut tokens = Vec::new();
        // The faults of this field alone, as `inner` holds its errors alone.
        let before = std::mem::take(&mut cursor.faults);
        let close = lex_loop(cursor, &mut tokens, &mut inner, Mode::OldField);
        let faults = std::mem::replace(&mut cursor.faults, before);
        // Input that is nested too deeply has been skipped to its end.
        let unclosed = faults.unterminated && !faults.too_deep;
        self.irregular |= unclosed || faults.field;
        if outermost {
            cursor.in_old_field = false;
            if unclosed {
                cursor.go_back(end);
                self.uses.push((escape, end));
                return None;
            }
        }
        cursor.faults.add(faults);
        bag.extend(inner);
        self.uses.push((escape, cursor.pos()));
        Some(FieldTokens {
            open,
            tokens,
            close,
        })
    }

    /// Emit the error once the string ends. `text_end` is the offset of the
    /// closing quote.
    pub(super) fn report(&self, cursor: &mut Cursor<'_>, text_end: usize, bag: &mut DiagnosticBag) {
        let Some(&(first, first_end)) = self.uses.first() else {
            return;
        };
        cursor.faults.field = true;
        let backslash = format!("\\{}(", "#".repeat(self.hashes));
        let label = if self.formatted {
            "write the value in braces"
        } else {
            "use an f-string"
        };
        let mut error = Diagnostic::error(format!("`{backslash}` does not insert a value"))
            .with_code(codes::E0014)
            .with_primary_label(cursor.span(first, first_end), label);
        for &(from, to) in self.uses.iter().skip(1) {
            error = error.with_secondary_label(cursor.span(from, to), "and here");
        }
        let help = match self.corrected(cursor.source(), text_end) {
            Some(text) => format!("write `{text}`"),
            None if self.hashes > 0 => "there is no raw f-string. Write an ordinary f-string \
                such as `f\"Hello, {name}\"` and escape its quotes and backslashes"
                .to_owned(),
            None => "put `f` before the opening quote and write each value in braces, \
                as in `f\"Hello, {name}\"`"
                .to_owned(),
        };
        bag.emit(error.with_help(help));
    }

    /// The whole literal as an f-string, if it is short and has one line.
    fn corrected(&self, source: &str, text_end: usize) -> Option<String> {
        if self.irregular || self.hashes > 0 {
            return None;
        }
        let mut out = String::new();
        if !self.formatted {
            out.push('f');
        }
        out.push_str(source.get(self.start..self.open_end)?);
        let mut at = self.open_end;
        for &(from, to) in &self.uses {
            self.push_text(source.get(at..from)?, &mut out);
            let value = source.get(from + 2..to.checked_sub(1)?)?;
            out.push('{');
            // A second brace here would mean a literal one.
            if value.starts_with('{') {
                out.push(' ');
            }
            out.push_str(value);
            out.push('}');
            at = to;
        }
        self.push_text(source.get(at..text_end)?, &mut out);
        // An unterminated string has no quote to copy.
        out.push('"');
        (out.len() <= MAX_SUGGESTION && !out.contains(['\n', '\r'])).then_some(out)
    }

    /// Double the braces in literal text, except in `\u{...}`.
    fn push_text(&self, text: &str, out: &mut String) {
        if self.formatted {
            out.push_str(text);
            return;
        }
        let mut rest = text;
        while let Some(at) = rest.find(['\\', '{', '}']) {
            let (before, from) = rest.split_at(at);
            out.push_str(before);
            let length = if from.starts_with("\\u{") {
                from.find('}').map_or(from.len(), |end| end + 1)
            } else if from.starts_with('\\') {
                1 + from.chars().nth(1).map_or(0, char::len_utf8)
            } else {
                out.push_str(from.get(..1).unwrap_or_default());
                1
            };
            let (piece, after) = from.split_at(length);
            out.push_str(piece);
            rest = after;
        }
        out.push_str(rest);
    }
}
