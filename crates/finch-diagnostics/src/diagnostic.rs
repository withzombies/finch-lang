//! Structured compiler diagnostics (`Severity`, `DiagnosticCode`, `Label`,
//! `Suggestion`, `Diagnostic`, `DiagnosticBag`).

use core::fmt;

use crate::span::Span;

/// Severity level of a compiler diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    /// Fatal compilation error preventing code generation / linking.
    Error,
    /// Non-fatal diagnostic warning.
    Warning,
    /// Informational note.
    Note,
    /// Actionable help message.
    Help,
}

impl Severity {
    /// Lowercase prefix rendered in diagnostic headers.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Note => "note",
            Self::Help => "help",
        }
    }
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Stable short diagnostic code (e.g. `E0102`, `W0001`). The compiler's
/// codes are listed once, each with a summary, in [`crate::codes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DiagnosticCode(pub &'static str);

impl DiagnosticCode {
    /// Constructs a `DiagnosticCode`.
    pub const fn new(code: &'static str) -> Self {
        Self(code)
    }

    /// Returns the raw code string.
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

impl From<&'static str> for DiagnosticCode {
    fn from(value: &'static str) -> Self {
        Self(value)
    }
}

impl fmt::Display for DiagnosticCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

/// Visual emphasis of a source label attached to a [`Diagnostic`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LabelStyle {
    /// Primary offending source range (rendered with `^`).
    Primary,
    /// Secondary contextual source range (rendered with `-`).
    Secondary,
}

/// A highlighted source span with an optional inline explanation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    /// Primary or secondary styling.
    pub style: LabelStyle,
    /// Highlighted source span.
    pub span: Span,
    /// Optional message rendered alongside the underline.
    pub message: Option<String>,
}

impl Label {
    /// Creates a primary label with an explanation message.
    pub fn primary(span: Span, message: impl Into<String>) -> Self {
        Self {
            style: LabelStyle::Primary,
            span,
            message: Some(message.into()),
        }
    }

    /// Creates a secondary label with an explanation message.
    pub fn secondary(span: Span, message: impl Into<String>) -> Self {
        Self {
            style: LabelStyle::Secondary,
            span,
            message: Some(message.into()),
        }
    }
}

/// Replace the text at `span`, or insert before it when the span is empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEdit {
    pub span: Span,
    pub text: String,
}

/// Actionable fix-it or help suggestion attached to a [`Diagnostic`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    /// Human-readable guidance rendered under `= help:`.
    pub message: String,
    /// The suggested changes in source order. Plain help has none.
    pub edits: Vec<TextEdit>,
    /// A tool may make the changes without asking. Only
    /// [`Suggestion::safe_fix`] sets this, for an error that has exactly one
    /// repair with exactly one meaning. Other edits are just advice.
    pub safe: bool,
}

impl Suggestion {
    /// Creates a plain textual help suggestion.
    pub fn help(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            edits: Vec::new(),
            safe: false,
        }
    }

    /// Creates a suggestion that `finch lint --fix` and the editor may apply.
    pub fn safe_fix(message: impl Into<String>, edits: Vec<TextEdit>) -> Self {
        Self {
            message: message.into(),
            edits,
            safe: true,
        }
    }

    /// Creates a code-replacement suggestion for `span`.
    pub fn replace(span: Span, replacement: impl Into<String>, message: impl Into<String>) -> Self {
        let text = replacement.into();
        Self {
            message: message.into(),
            edits: vec![TextEdit { span, text }],
            safe: false,
        }
    }
}

/// A single structured compiler diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// Diagnostic severity.
    pub severity: Severity,
    /// Optional stable diagnostic code.
    pub code: Option<DiagnosticCode>,
    /// Top-level diagnostic summary message.
    pub message: String,
    /// Source spans highlighted for this diagnostic.
    pub labels: Vec<Label>,
    /// Additional context notes rendered after source snippets.
    pub notes: Vec<String>,
    /// Actionable help or replacement suggestions.
    pub suggestions: Vec<Suggestion>,
}

impl Diagnostic {
    /// Creates a new diagnostic with the given severity and message.
    pub fn new(severity: Severity, message: impl Into<String>) -> Self {
        Self {
            severity,
            code: None,
            message: message.into(),
            labels: Vec::new(),
            notes: Vec::new(),
            suggestions: Vec::new(),
        }
    }

    /// Creates a new [`Severity::Error`] diagnostic.
    pub fn error(message: impl Into<String>) -> Self {
        Self::new(Severity::Error, message)
    }

    /// Creates a new [`Severity::Warning`] diagnostic.
    pub fn warning(message: impl Into<String>) -> Self {
        Self::new(Severity::Warning, message)
    }

    /// Attaches a diagnostic code.
    pub fn with_code(mut self, code: impl Into<DiagnosticCode>) -> Self {
        self.code = Some(code.into());
        self
    }

    /// Attaches a source label. A dummy span names no source, so its label
    /// is left out.
    pub fn with_label(mut self, label: Label) -> Self {
        if !label.span.is_dummy() {
            self.labels.push(label);
        }
        self
    }

    /// Attaches a primary source label with message, unless `span` is dummy.
    pub fn with_primary_label(self, span: Span, message: impl Into<String>) -> Self {
        self.with_label(Label::primary(span, message))
    }

    /// Attaches a secondary source label with message, unless `span` is dummy.
    pub fn with_secondary_label(self, span: Span, message: impl Into<String>) -> Self {
        self.with_label(Label::secondary(span, message))
    }

    /// Attaches an explanatory note.
    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }

    /// Attaches a structured suggestion.
    pub fn with_suggestion(mut self, suggestion: Suggestion) -> Self {
        self.suggestions.push(suggestion);
        self
    }

    /// Attaches a plain `help:` suggestion.
    pub fn with_help(mut self, message: impl Into<String>) -> Self {
        self.suggestions.push(Suggestion::help(message));
        self
    }

    /// The repair that a tool may make without asking, if there is one.
    pub fn safe_edits(&self) -> Option<&[TextEdit]> {
        self.suggestions
            .iter()
            .filter(|s| s.safe)
            .map(|s| s.edits.as_slice())
            .find(|edits| !edits.is_empty())
    }

    /// Returns the first primary span, or falls back to the first label span.
    pub fn primary_span(&self) -> Option<Span> {
        self.labels
            .iter()
            .find(|l| l.style == LabelStyle::Primary && !l.span.is_dummy())
            .or_else(|| self.labels.iter().find(|l| !l.span.is_dummy()))
            .map(|l| l.span)
    }

    /// Returns `true` if this diagnostic has [`Severity::Error`].
    pub const fn is_error(&self) -> bool {
        matches!(self.severity, Severity::Error)
    }
}

/// Mutable accumulator collecting diagnostics across compiler passes.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DiagnosticBag {
    diagnostics: Vec<Diagnostic>,
}

impl DiagnosticBag {
    /// Creates an empty diagnostic bag.
    pub fn new() -> Self {
        Self {
            diagnostics: Vec::new(),
        }
    }

    /// Roll back diagnostics produced after a saved checkpoint.
    pub fn truncate(&mut self, len: usize) {
        self.diagnostics.truncate(len);
    }

    /// Take the diagnostics recorded after a saved checkpoint.
    pub fn split_off(&mut self, len: usize) -> Vec<Diagnostic> {
        self.diagnostics.split_off(len.min(self.diagnostics.len()))
    }

    /// Whether an entry after the first `len` has this code.
    pub fn has_code_since(&self, len: usize, code: &'static str) -> bool {
        let mut new = self.diagnostics.iter().skip(len);
        new.any(|d| d.code == Some(DiagnosticCode(code)))
    }

    /// Appends a diagnostic to the bag.
    pub fn emit(&mut self, diagnostic: Diagnostic) {
        self.diagnostics.push(diagnostic);
    }

    /// Returns `true` if at least one [`Severity::Error`] has been recorded.
    pub fn has_errors(&self) -> bool {
        self.diagnostics.iter().any(Diagnostic::is_error)
    }

    /// Number of [`Severity::Error`] diagnostics in the bag.
    pub fn error_count(&self) -> usize {
        self.diagnostics.iter().filter(|d| d.is_error()).count()
    }

    /// Number of [`Severity::Warning`] diagnostics in the bag.
    pub fn warning_count(&self) -> usize {
        self.diagnostics
            .iter()
            .filter(|d| matches!(d.severity, Severity::Warning))
            .count()
    }

    /// Total number of diagnostics recorded.
    pub fn len(&self) -> usize {
        self.diagnostics.len()
    }

    /// Returns `true` if no diagnostics have been recorded.
    pub fn is_empty(&self) -> bool {
        self.diagnostics.is_empty()
    }

    /// Immutable view of recorded diagnostics.
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    /// Appends all diagnostics from `other`.
    pub fn extend(&mut self, other: Self) {
        self.diagnostics.extend(other.diagnostics);
    }

    /// Consumes the bag and returns the underlying vector.
    pub fn into_vec(self) -> Vec<Diagnostic> {
        self.diagnostics
    }

    /// Removes all recorded diagnostics.
    pub fn clear(&mut self) {
        self.diagnostics.clear();
    }

    /// Sorts diagnostics deterministically by `(file, start, end, severity, code, message)`
    /// so golden **Reject** test output is invariant under parallel checking order.
    pub fn sort_deterministic(&mut self) {
        fn sort_key(d: &Diagnostic) -> (u32, u32, u32, Severity, &str, &str) {
            let (file, start, end) = match d.primary_span() {
                Some(s) => (s.file.raw(), s.start.raw(), s.end.raw()),
                None => (u32::MAX, u32::MAX, u32::MAX),
            };
            (
                file,
                start,
                end,
                d.severity,
                d.code.map(DiagnosticCode::as_str).unwrap_or(""),
                d.message.as_str(),
            )
        }
        self.diagnostics
            .sort_by(|a, b| sort_key(a).cmp(&sort_key(b)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::FileId;

    #[test]
    fn diagnostic_builder_and_bag_counts() {
        let f0 = FileId::new(0);
        let span = Span::from_offsets(f0, 10, 18);

        let diag = Diagnostic::error("type mismatch")
            .with_code("E0102")
            .with_primary_label(span, "expected `Int`, found `Void`")
            .with_note("`print(_:)` returns `Void`")
            .with_help("call `print` in its own statement");

        assert!(diag.is_error());
        assert_eq!(diag.code, Some(DiagnosticCode("E0102")));
        assert_eq!(diag.primary_span(), Some(span));

        let mut bag = DiagnosticBag::new();
        assert!(bag.is_empty());
        assert!(!bag.has_errors());

        bag.emit(Diagnostic::warning("unused variable"));
        assert!(!bag.has_errors());
        assert_eq!(bag.warning_count(), 1);
        assert_eq!(bag.error_count(), 0);

        bag.emit(diag);
        assert!(bag.has_errors());
        assert_eq!(bag.error_count(), 1);
        assert_eq!(bag.len(), 2);
    }

    #[test]
    fn a_dummy_span_adds_no_label() {
        let real = Span::from_offsets(FileId::new(0), 2, 5);
        let diag = Diagnostic::error("no place")
            .with_primary_label(Span::DUMMY, "nowhere")
            .with_secondary_label(Span::DUMMY, "nowhere")
            .with_label(Label::primary(Span::DUMMY, "nowhere"));
        assert!(diag.labels.is_empty());
        assert_eq!(diag.primary_span(), None);
        let diag = diag.with_secondary_label(real, "here");
        assert_eq!(diag.labels.len(), 1);
        assert_eq!(diag.primary_span(), Some(real));
    }

    #[test]
    fn only_a_safe_fix_gives_edits_to_apply() {
        let span = Span::from_offsets(FileId::new(0), 2, 5);
        let edit = TextEdit {
            span,
            text: "case _".to_owned(),
        };
        let advice = Suggestion::replace(span, "case _", "write `case _`");
        assert_eq!(advice.edits, vec![edit.clone()]);
        assert!(!advice.safe);
        let advised = Diagnostic::error("advice")
            .with_help("plain")
            .with_suggestion(advice);
        assert_eq!(advised.safe_edits(), None);
        let fixed = advised.with_suggestion(Suggestion::safe_fix("fix", vec![edit.clone()]));
        assert_eq!(fixed.safe_edits(), Some(&[edit][..]));
    }

    #[test]
    fn deterministic_sorting_orders_by_file_and_offset() {
        let f0 = FileId::new(0);
        let f1 = FileId::new(1);
        let mut bag = DiagnosticBag::new();

        bag.emit(Diagnostic::error("global link failure"));
        bag.emit(
            Diagnostic::error("second file")
                .with_primary_label(Span::from_offsets(f1, 0, 4), "here"),
        );
        bag.emit(
            Diagnostic::error("later in file 0")
                .with_primary_label(Span::from_offsets(f0, 20, 25), "later"),
        );
        bag.emit(
            Diagnostic::error("earlier in file 0")
                .with_primary_label(Span::from_offsets(f0, 4, 8), "earlier"),
        );

        bag.sort_deterministic();
        let messages: Vec<&str> = bag
            .diagnostics()
            .iter()
            .map(|d| d.message.as_str())
            .collect();
        assert_eq!(
            messages,
            vec![
                "earlier in file 0",
                "later in file 0",
                "second file",
                "global link failure",
            ]
        );
    }
}
