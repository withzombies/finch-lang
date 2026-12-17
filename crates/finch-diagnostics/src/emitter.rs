//! Deterministic plain-text and ANSI terminal diagnostic renderers.
//!
//! Renders rustc/swiftc-style diagnostics with `--> file.finch:line:col`,
//! source snippets, primary (`^`) and secondary (`-`) underlines, `= note:`,
//! and `= help:` suggestions.

use core::fmt::Write as _;

use crate::diagnostic::{Diagnostic, DiagnosticBag, Label, LabelStyle, Severity};
use crate::source_map::{LineCol, SourceFile, SourceMap};
use crate::span::Span;

/// Output coloring mode for diagnostic rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorMode {
    /// Deterministic plain text with zero ANSI escapes (used for golden **Reject** tests).
    Plain,
    /// Colored ANSI terminal output.
    Ansi,
}

/// Configurable diagnostic emitter backed by a [`SourceMap`].
#[derive(Debug, Clone, Copy)]
pub struct DiagnosticEmitter<'a> {
    source_map: &'a SourceMap,
    color: ColorMode,
}

impl<'a> DiagnosticEmitter<'a> {
    /// Creates an emitter targeting `source_map` with the chosen [`ColorMode`].
    pub const fn new(source_map: &'a SourceMap, color: ColorMode) -> Self {
        Self { source_map, color }
    }

    /// Creates a deterministic plain-text emitter.
    pub const fn plain(source_map: &'a SourceMap) -> Self {
        Self::new(source_map, ColorMode::Plain)
    }

    /// Creates a colorized ANSI emitter.
    pub const fn ansi(source_map: &'a SourceMap) -> Self {
        Self::new(source_map, ColorMode::Ansi)
    }

    /// Renders a single [`Diagnostic`] to a `String`.
    pub fn render(&self, diagnostic: &Diagnostic) -> String {
        let mut out = String::new();
        self.write_diagnostic(&mut out, diagnostic);
        out
    }

    /// Renders all diagnostics in a [`DiagnosticBag`], separated by a blank line.
    pub fn render_bag(&self, bag: &DiagnosticBag) -> String {
        let mut out = String::new();
        for (idx, diag) in bag.diagnostics().iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            self.write_diagnostic(&mut out, diag);
        }
        out
    }

    fn write_diagnostic(&self, out: &mut String, diag: &Diagnostic) {
        // 1. Header: `error[E0102]: message`
        self.push_severity(out, diag.severity);
        if let Some(code) = diag.code {
            self.push_severity_code(out, diag.severity, code.as_str());
        }
        self.push_bold(out, ": ");
        self.push_bold(out, &diag.message);
        out.push('\n');

        // Resolve valid labels with their source files and line/col coordinates.
        let mut resolved: Vec<ResolvedLabel<'_>> = diag
            .labels
            .iter()
            .filter_map(|label| self.resolve_label(label))
            .collect();

        // Compute gutter width across all referenced line numbers.
        let max_line = resolved
            .iter()
            .flat_map(|r| [r.start.line, r.end.line])
            .max()
            .unwrap_or(1);
        let gutter = digit_count(max_line);

        // Place the file containing the primary span first so `-->` always
        // points to the primary location; secondary files follow with `:::`.
        let primary_file = diag.primary_span().map(|s| s.file);
        resolved.sort_by_key(|r| {
            (
                Some(r.file.id()) != primary_file,
                r.file.id().raw(),
                r.start.line,
                r.start.col,
                r.end.line,
                r.end.col,
                r.label.style,
            )
        });

        // 2. Render snippet groups per file.
        if !resolved.is_empty() {
            let mut idx = 0;
            while idx < resolved.len() {
                let file_id = resolved[idx].file.id();
                let group_start = idx;
                while idx < resolved.len() && resolved[idx].file.id() == file_id {
                    idx += 1;
                }
                let group = &resolved[group_start..idx];

                // Choose the primary label in this file for the `-->` header,
                // falling back to the first label in the file.
                let Some(anchor) = group
                    .iter()
                    .find(|r| r.label.style == LabelStyle::Primary)
                    .or_else(|| group.first())
                else {
                    continue;
                };

                self.write_location_arrow(
                    out,
                    gutter,
                    anchor.file.name(),
                    anchor.start,
                    group_start > 0,
                );
                self.write_empty_gutter(out, gutter);

                let mut prev_line_rendered: Option<usize> = None;
                for item in group {
                    if let Some(prev) = prev_line_rendered
                        && item.start.line > prev + 1
                    {
                        self.write_ellipsis(out);
                    }
                    self.write_label_snippet(out, gutter, item, diag.severity);
                    prev_line_rendered =
                        Some(prev_line_rendered.map_or(item.end.line, |p| p.max(item.end.line)));
                }
                self.write_empty_gutter(out, gutter);
            }
        }

        // 3. Notes
        for note in &diag.notes {
            self.write_footer_line(out, gutter, Severity::Note, "note", note);
        }

        // 4. Suggestions / Help
        for suggestion in &diag.suggestions {
            self.write_footer_line(out, gutter, Severity::Help, "help", &suggestion.message);
            if let Some(replacement) = &suggestion.replacement {
                let loc_suffix = suggestion
                    .span
                    .and_then(|s| self.source_map.lookup_span_start(s))
                    .map(|(file, lc)| format!(" at {}:{}:{}", file.name(), lc.line, lc.col))
                    .unwrap_or_default();
                let rendered = format!("try `{replacement}`{loc_suffix}");
                self.write_footer_line(out, gutter, Severity::Help, "help", &rendered);
            }
        }
    }

    fn resolve_label<'b>(&self, label: &'b Label) -> Option<ResolvedLabel<'b>>
    where
        'a: 'b,
    {
        if label.span.is_dummy() {
            return None;
        }
        let file = self.source_map.get(label.span.file)?;
        let start = file.line_col(label.span.start);
        let end = if label.span.is_empty() {
            start
        } else {
            // Compute inclusive end position by checking `end`, or if `end` lands
            // at the start of the next line right after `\n`, pull back to end of
            // the previous line.
            let raw_end = file.line_col(label.span.end);
            if raw_end.line > start.line && raw_end.col == 1 {
                let prev_line_idx = raw_end.line.saturating_sub(2);
                let prev_len = file
                    .line_text(prev_line_idx)
                    .map(|t| t.chars().count())
                    .unwrap_or(0);
                LineCol {
                    line: prev_line_idx + 1,
                    col: prev_len + 1,
                }
            } else {
                raw_end
            }
        };
        Some(ResolvedLabel {
            file,
            label,
            start,
            end,
        })
    }

    fn write_label_snippet(
        &self,
        out: &mut String,
        gutter: usize,
        item: &ResolvedLabel<'_>,
        severity: Severity,
    ) {
        let start_line_idx = item.start.line.saturating_sub(1);
        let end_line_idx = item.end.line.saturating_sub(1);
        let underline_ch = match item.label.style {
            LabelStyle::Primary => '^',
            LabelStyle::Secondary => '-',
        };

        if start_line_idx == end_line_idx {
            let line_text = item.file.line_text(start_line_idx).unwrap_or("");
            self.write_source_line(out, gutter, item.start.line, line_text);

            let start_col0 = item.start.col.saturating_sub(1);
            let width = if item.label.span.is_empty() {
                1
            } else {
                item.end.col.saturating_sub(item.start.col).max(1)
            };

            self.write_gutter_prefix(out, gutter);
            out.push(' ');
            write_indent_matching(out, line_text, start_col0);
            self.push_label_run(out, item.label.style, severity, underline_ch, width);
            if let Some(msg) = &item.label.message {
                out.push(' ');
                self.push_label_text(out, item.label.style, severity, msg);
            }
            out.push('\n');
        } else {
            // Multi-line span: render start line, optional ellipsis, and end line.
            let first_text = item.file.line_text(start_line_idx).unwrap_or("");
            self.write_source_line(out, gutter, item.start.line, first_text);
            let first_len = first_text.chars().count();
            let start_col0 = item.start.col.saturating_sub(1);
            let first_width = first_len.saturating_sub(start_col0).max(1);

            self.write_gutter_prefix(out, gutter);
            out.push(' ');
            write_indent_matching(out, first_text, start_col0);
            self.push_label_run(out, item.label.style, severity, underline_ch, first_width);
            out.push('\n');

            if end_line_idx > start_line_idx + 1 {
                self.write_ellipsis(out);
            }

            let last_text = item.file.line_text(end_line_idx).unwrap_or("");
            self.write_source_line(out, gutter, item.end.line, last_text);
            let end_width = item.end.col.saturating_sub(1).max(1);

            self.write_gutter_prefix(out, gutter);
            out.push(' ');
            self.push_label_run(out, item.label.style, severity, underline_ch, end_width);
            if let Some(msg) = &item.label.message {
                out.push(' ');
                self.push_label_text(out, item.label.style, severity, msg);
            }
            out.push('\n');
        }
    }

    fn write_location_arrow(
        &self,
        out: &mut String,
        gutter: usize,
        file_name: &str,
        loc: LineCol,
        is_secondary_file: bool,
    ) {
        let arrow = if is_secondary_file { ":::" } else { "-->" };
        for _ in 0..gutter {
            out.push(' ');
        }
        self.push_gutter(out, arrow);
        let _ = writeln!(out, " {file_name}:{}:{}", loc.line, loc.col);
    }

    fn write_gutter_prefix(&self, out: &mut String, gutter: usize) {
        for _ in 0..gutter {
            out.push(' ');
        }
        out.push(' ');
        self.push_gutter(out, "|");
    }

    fn write_empty_gutter(&self, out: &mut String, gutter: usize) {
        self.write_gutter_prefix(out, gutter);
        out.push('\n');
    }

    fn write_ellipsis(&self, out: &mut String) {
        self.push_gutter(out, "...");
        out.push('\n');
    }

    fn write_source_line(&self, out: &mut String, gutter: usize, line_no: usize, text: &str) {
        let num = format!("{line_no:>gutter$} |");
        self.push_gutter(out, &num);
        if !text.is_empty() {
            out.push(' ');
            out.push_str(text);
        }
        out.push('\n');
    }

    fn write_footer_line(
        &self,
        out: &mut String,
        gutter: usize,
        kind: Severity,
        tag: &str,
        message: &str,
    ) {
        for _ in 0..gutter {
            out.push(' ');
        }
        out.push(' ');
        self.push_gutter(out, "=");
        out.push(' ');
        self.push_severity_raw(out, kind, tag);
        out.push_str(": ");
        out.push_str(message);
        out.push('\n');
    }

    fn push_severity(&self, out: &mut String, severity: Severity) {
        self.push_severity_raw(out, severity, severity.as_str());
    }

    fn push_severity_code(&self, out: &mut String, severity: Severity, code: &str) {
        let formatted = format!("[{code}]");
        self.push_severity_raw(out, severity, &formatted);
    }

    fn push_severity_raw(&self, out: &mut String, severity: Severity, text: &str) {
        match self.color {
            ColorMode::Plain => out.push_str(text),
            ColorMode::Ansi => {
                let code = match severity {
                    Severity::Error => "\x1b[1;31m",
                    Severity::Warning => "\x1b[1;33m",
                    Severity::Note => "\x1b[1;36m",
                    Severity::Help => "\x1b[1;32m",
                };
                out.push_str(code);
                out.push_str(text);
                out.push_str("\x1b[0m");
            }
        }
    }

    fn push_bold(&self, out: &mut String, text: &str) {
        match self.color {
            ColorMode::Plain => out.push_str(text),
            ColorMode::Ansi => {
                out.push_str("\x1b[1m");
                out.push_str(text);
                out.push_str("\x1b[0m");
            }
        }
    }

    fn push_gutter(&self, out: &mut String, text: &str) {
        match self.color {
            ColorMode::Plain => out.push_str(text),
            ColorMode::Ansi => {
                out.push_str("\x1b[1;34m");
                out.push_str(text);
                out.push_str("\x1b[0m");
            }
        }
    }

    fn push_label_run(
        &self,
        out: &mut String,
        style: LabelStyle,
        severity: Severity,
        ch: char,
        count: usize,
    ) {
        let run: String = core::iter::repeat_n(ch, count).collect();
        self.push_label_text(out, style, severity, &run);
    }

    fn push_label_text(&self, out: &mut String, style: LabelStyle, severity: Severity, text: &str) {
        match style {
            LabelStyle::Primary => self.push_severity_raw(out, severity, text),
            LabelStyle::Secondary => self.push_gutter(out, text),
        }
    }
}

struct ResolvedLabel<'a> {
    file: &'a SourceFile,
    label: &'a Label,
    start: LineCol,
    end: LineCol,
}

/// Preserves tabs from the source prefix so underlines align accurately even when
/// lines contain `\t`, emitting spaces for all other characters.
fn write_indent_matching(out: &mut String, line_text: &str, char_count: usize) {
    let mut emitted = 0usize;
    for ch in line_text.chars().take(char_count) {
        if ch == '\t' {
            out.push('\t');
        } else {
            out.push(' ');
        }
        emitted += 1;
    }
    while emitted < char_count {
        out.push(' ');
        emitted += 1;
    }
}

fn digit_count(mut n: usize) -> usize {
    let mut digits = 1;
    while n >= 10 {
        n /= 10;
        digits += 1;
    }
    digits
}

/// Convenience helper: renders one diagnostic as deterministic plain text.
pub fn render_plain(source_map: &SourceMap, diagnostic: &Diagnostic) -> String {
    DiagnosticEmitter::plain(source_map).render(diagnostic)
}

/// Convenience helper: renders one diagnostic with ANSI colors.
pub fn render_ansi(source_map: &SourceMap, diagnostic: &Diagnostic) -> String {
    DiagnosticEmitter::ansi(source_map).render(diagnostic)
}

/// Convenience helper: renders all diagnostics in a bag as plain text.
pub fn render_bag_plain(source_map: &SourceMap, bag: &DiagnosticBag) -> String {
    DiagnosticEmitter::plain(source_map).render_bag(bag)
}

/// Convenience helper: renders all diagnostics in a bag with ANSI colors.
pub fn render_bag_ansi(source_map: &SourceMap, bag: &DiagnosticBag) -> String {
    DiagnosticEmitter::ansi(source_map).render_bag(bag)
}

/// Convenience helper: builds a single-span error diagnostic directly.
pub fn simple_error(
    span: Span,
    message: impl Into<String>,
    label_message: impl Into<String>,
) -> Diagnostic {
    Diagnostic::error(message).with_primary_label(span, label_message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostic::Suggestion;
    use crate::span::{BytePos, FileId};

    #[test]
    fn golden_plain_text_reject_rendering() {
        let src = "\
func add(_ a: Int, _ b: Int) -> Int {
    return a + b
}

func main() {
    let answer = add(19, print(23))
}
";
        let mut sm = SourceMap::new();
        let file = sm.add_file("answer.finch", src);

        let call_start = src.find("print(23)").unwrap() as u32;
        let call_end = call_start + "print(23)".len() as u32;
        let span = Span::from_offsets(file, call_start, call_end);

        let diag = Diagnostic::error("argument two needs `Int`, found `Void`")
            .with_code("E0102")
            .with_primary_label(span, "expected `Int`, found `Void`")
            .with_note("`print(_:)` returns `Void`")
            .with_help("print the value in a separate statement before calling `add`");

        let rendered = render_plain(&sm, &diag);
        let expected = "\
error[E0102]: argument two needs `Int`, found `Void`
 --> answer.finch:6:26
  |
6 |     let answer = add(19, print(23))
  |                          ^^^^^^^^^ expected `Int`, found `Void`
  |
  = note: `print(_:)` returns `Void`
  = help: print the value in a separate statement before calling `add`
";
        assert_eq!(rendered, expected);
        assert!(!rendered.contains('\x1b'));
    }

    #[test]
    fn secondary_label_and_suggestion_replacement() {
        let src = "let x = makeBuf()\nsend(x)\nuse(x)\n";
        let mut sm = SourceMap::new();
        let file = sm.add_file("transfer.finch", src);

        let send_x = src.find("send(x)").unwrap() as u32 + 5;
        let use_x = src.find("use(x)").unwrap() as u32 + 4;

        let diag = Diagnostic::error("use of moved value `x` after `sending` transfer")
            .with_code("E0401")
            .with_secondary_label(
                Span::from_offsets(file, send_x, send_x + 1),
                "value transferred here",
            )
            .with_primary_label(
                Span::from_offsets(file, use_x, use_x + 1),
                "used here after transfer",
            )
            .with_suggestion(Suggestion::replace(
                Span::from_offsets(file, use_x, use_x + 1),
                "x.copy()",
                "copy before transfer if both sides need a value",
            ));

        let rendered = render_plain(&sm, &diag);
        assert!(rendered.contains("--> transfer.finch:3:5"));
        assert!(rendered.contains("2 | send(x)"));
        assert!(rendered.contains("- value transferred here"));
        assert!(rendered.contains("3 | use(x)"));
        assert!(rendered.contains("^ used here after transfer"));
        assert!(rendered.contains("= help: copy before transfer if both sides need a value"));
        assert!(rendered.contains("= help: try `x.copy()` at transfer.finch:3:5"));
    }

    #[test]
    fn ansi_renderer_emits_escapes_and_preserves_text() {
        let mut sm = SourceMap::new();
        let file = sm.add_file("a.finch", "let x = 1\n");
        let diag = simple_error(Span::from_offsets(file, 4, 5), "bad name", "here");

        let ansi = render_ansi(&sm, &diag);
        assert!(ansi.contains("\x1b[1;31merror\x1b[0m"));
        assert!(ansi.contains("a.finch:1:5"));
        assert!(ansi.contains("here"));
    }

    #[test]
    fn multiline_and_point_and_fileless_diagnostics() {
        let src = "func f() {\n    let a = 1\n    let b = 2\n    let c = 3\n}\n";
        let mut sm = SourceMap::new();
        let file = sm.add_file("multi.finch", src);

        let start = src.find("let a").unwrap() as u32;
        let end = (src.find("let c = 3").unwrap() + "let c = 3".len()) as u32;
        let multi = Diagnostic::warning("unused block").with_primary_label(
            Span::from_offsets(file, start, end),
            "block spans lines 2..4",
        );
        let rendered_multi = render_plain(&sm, &multi);
        assert!(rendered_multi.contains("..."));
        assert!(rendered_multi.contains("2 |     let a = 1"));
        assert!(rendered_multi.contains("4 |     let c = 3"));

        // Point span renders a single caret.
        let point = Diagnostic::error("expected `}`").with_primary_label(
            Span::point(file, BytePos(src.len() as u32)),
            "unexpected EOF",
        );
        let rendered_point = render_plain(&sm, &point);
        assert!(rendered_point.contains("^ unexpected EOF"));

        // Fileless diagnostic renders cleanly without `-->`.
        let fileless = Diagnostic::error("linker failed: missing `libfinch_rt.a`")
            .with_help("build `finch-rt` before linking");
        let rendered_fileless = render_plain(&sm, &fileless);
        assert_eq!(
            rendered_fileless,
            "error: linker failed: missing `libfinch_rt.a`\n  = help: build `finch-rt` before linking\n"
        );
    }

    #[test]
    fn utf8_underline_alignment_and_bag_rendering() {
        let src = "let café = true\n";
        let mut sm = SourceMap::new();
        let file = sm.add_file("u.finch", src);
        let true_start = src.find("true").unwrap() as u32;
        let true_end = true_start + 4;

        let mut bag = DiagnosticBag::new();
        bag.emit(simple_error(
            Span::from_offsets(file, true_start, true_end),
            "expected `Int`",
            "found `Bool`",
        ));
        bag.emit(Diagnostic::warning("second diagnostic"));

        let rendered = render_bag_plain(&sm, &bag);
        // "let café = " is 11 Unicode chars, so "^^^^" starts after 11 spaces.
        assert!(rendered.contains("  |            ^^^^ found `Bool`"));
        assert!(rendered.contains("\nwarning: second diagnostic\n"));
    }

    #[test]
    fn multi_file_diagnostic_and_two_digit_gutter() {
        let mut sm = SourceMap::new();
        let def_src = "\n\n\n\n\n\n\n\n\n\n\nfunc foo(x: Int) -> Int { return x }\n";
        let use_src = "let v = foo(y: 1)\n";
        let f_def = sm.add_file("defs.finch", def_src);
        let f_use = sm.add_file("main.finch", use_src);

        let def_pos = def_src.find("foo").unwrap() as u32;
        let use_pos = use_src.find("y: 1").unwrap() as u32;

        let diag = Diagnostic::error("unknown argument label `y:` in call to `foo(x:)`")
            .with_code("E0201")
            .with_primary_label(
                Span::from_offsets(f_use, use_pos, use_pos + 4),
                "expected label `x:`",
            )
            .with_secondary_label(
                Span::from_offsets(f_def, def_pos, def_pos + 3),
                "function declared here",
            );

        let rendered = render_plain(&sm, &diag);
        assert!(rendered.contains("  --> main.finch:1:13"));
        assert!(rendered.contains(" 1 | let v = foo(y: 1)"));
        assert!(rendered.contains("  ::: defs.finch:12:6"));
        assert!(rendered.contains("12 | func foo(x: Int) -> Int { return x }"));
    }

    #[test]
    fn three_digit_gutter_ellipsis_has_no_trailing_spaces_and_nested_label_preserves_high_water() {
        let mut src = String::new();
        for i in 1..=105 {
            let _ = writeln!(src, "let v{i} = {i}");
        }
        let mut sm = SourceMap::new();
        let file = sm.add_file("big.finch", &src);

        let l100 = src.find("let v100 = 100").unwrap() as u32;
        let l102 = src.find("let v102 = 102").unwrap() as u32;
        let l104 = src.find("let v104 = 104").unwrap() as u32;
        let l105 = src.find("let v105 = 105").unwrap() as u32;

        // Multiline primary label spans lines 100..104, nested secondary label on line 102,
        // and another label on line 105 (adjacent to 104, so no extra ellipsis between 102 and 105).
        let diag = Diagnostic::warning("nested multiline spans")
            .with_primary_label(
                Span::from_offsets(file, l100, l104 + "let v104 = 104".len() as u32),
                "outer span",
            )
            .with_secondary_label(
                Span::from_offsets(file, l102, l102 + "let v102 = 102".len() as u32),
                "inner span",
            )
            .with_secondary_label(
                Span::from_offsets(file, l105, l105 + "let v105 = 105".len() as u32),
                "adjacent line 105",
            );

        let rendered = render_plain(&sm, &diag);
        // No trailing whitespace on any line (especially `...`).
        for line in rendered.lines() {
            assert!(
                !line.ends_with(' '),
                "line must not have trailing spaces: `{line}`"
            );
        }
        // Only one ellipsis (inside the 100..104 multiline label), not between 102 and 105.
        assert_eq!(rendered.matches("\n...\n").count(), 1);
    }

    #[test]
    fn emitter_handles_out_of_bounds_inverted_mid_utf8_and_unknown_file_spans() {
        let mut sm = SourceMap::new();
        let f = sm.add_file("edge.finch", "let 🦀 = 1\n");
        let empty = sm.add_file("empty.finch", "");
        let unknown = FileId::new(42);

        let crab_offset = "let ".len() as u32;
        let inverted = Span {
            file: f,
            start: BytePos(10),
            end: BytePos(2),
        };

        let mut bag = DiagnosticBag::new();
        bag.emit_error("out of bounds span")
            .labels
            .push(Label::primary(
                Span::from_offsets(f, 500, u32::MAX),
                "past EOF",
            ));
        bag.emit_warning("mid-utf8 and inverted spans")
            .labels
            .extend([
                Label::primary(
                    Span::from_offsets(f, crab_offset + 1, crab_offset + 3),
                    "mid-char",
                ),
                Label::secondary(inverted, "inverted"),
                Label::secondary(Span::from_offsets(empty, 0, 999), "empty file oob"),
                Label::secondary(Span::from_offsets(unknown, 0, 10), "missing file"),
                Label::secondary(Span::DUMMY, "dummy span"),
            ]);

        let plain = render_bag_plain(&sm, &bag);
        assert!(plain.contains("error: out of bounds span"));
        assert!(plain.contains("warning: mid-utf8 and inverted spans"));
        assert!(plain.contains("past EOF"));
        assert!(plain.contains("mid-char"));

        let ansi = render_bag_ansi(&sm, &bag);
        assert!(ansi.contains("out of bounds span"));
    }
}
