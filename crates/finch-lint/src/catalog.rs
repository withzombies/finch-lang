//! One catalog for CLI discovery, rule names, suppressions and tests.

use core::fmt;

macro_rules! define_lints {
    ($($id:ident, $name:literal, $fix:literal, $summary:literal;)+) => {
        /// Stable diagnostic codes. Existing codes must never be renumbered.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum LintCode {
            $(#[doc = $summary] $id,)+
        }

        impl LintCode {
            pub const ALL: [Self; [$(stringify!($id)),+].len()] = [$(Self::$id),+];

            pub const fn code(self) -> &'static str {
                match self { $(Self::$id => stringify!($id),)+ }
            }
            pub const fn name(self) -> &'static str {
                match self { $(Self::$id => $name,)+ }
            }
            pub const fn summary(self) -> &'static str {
                match self { $(Self::$id => $summary,)+ }
            }
            /// Some instances of this rule have a machine-applicable fix.
            pub const fn fixable(self) -> bool {
                match self { $(Self::$id => $fix,)+ }
            }
        }

        impl LintRule {
            pub const fn all() -> [Self; LintCode::ALL.len()] {
                [$(LintCode::$id.rule()),+]
            }
        }
    };
}

define_lints! {
    L0001, "never-mutated-var", true,
        "Prefer `let` for a local that never changes.";
    L0002, "c-style-index-loop", false,
        "Iterate over elements when the index only selects the next one.";
    L0003, "collapsible-match", false,
        "Use an Optional or Result operation for a simple two-arm match.";
    L0004, "anonymous-wide-tuple", false,
        "Give a return value with three or more fields a named type.";
    L0005, "too-many-parameters", false,
        "Consider grouping more than six parameters.";
    L0006, "redundant-bool-expr", true,
        "Simplify literal comparisons, double negation and boolean branches.";
    L0007, "repeated-compile-in-loop", false,
        "Move repeated regex compilation outside a loop.";
    L0008, "sequential-work-in-loop", false,
        "Review serial blocking work inside a loop for possible concurrency.";
    L0009, "manual-middleware-stack", false,
        "Use the HTTP library’s built-in client constructors.";
    L0010, "deep-nesting", false,
        "Flatten control flow nested more than four levels deep.";
    L0011, "prefer-guard-early-return", false,
        "Use a guard to exit a loop iteration or flatten nested conditions.";
    L0012, "single-line-if-else-statement", false,
        "Expand a single-line if/else statement or bind its result.";
    L0013, "redundant-test-import", true,
        "Remove `@Test` from an import that is for tests anyway, or that a regular import covers.";
    L0014, "file-too-long", false,
        "Split source files longer than 500 lines.";
    L0015, "unused-import", true,
        "Remove unused imports or move them to the file that uses them.";
    L0016, "prefer-tuple-destructuring", true,
        "Bind tuple elements by name instead of reading several positions.";
    L0017, "prefer-is-empty", true,
        "Use `isEmpty` for a collection or string count compared to zero.";
    L0018, "unused-result", false,
        "Handle a discarded Result or explicitly ignore it with `let _ =`.";
    L0019, "manual-swap", true,
        "Swap two locals directly with a tuple assignment.";
    L0020, "self-assignment", false,
        "A local is assigned its own value.";
    L0021, "self-comparison", false,
        "Comparing the same local to itself gives a constant answer.";
    L0022, "redundant-bool-operand", true,
        "Remove a redundant operand from short-circuit boolean logic.";
    L0023, "unused-copy", false,
        "A synthesized struct copy is discarded without using the replacement.";
    L0024, "manual-coalesce", true,
        "Use `??` when an if-let expression only supplies a fallback.";
    L0025, "duplicate-condition", false,
        "An else-if condition repeats an earlier check of the same value.";
    L0026, "empty-loop-range", false,
        "A literal range gives a for loop no values to visit.";
    L0027, "boolean-status-return", false,
        "Express a payload and a likely success flag as one enum.";
    L0028, "endless-recursion", false,
        "Every path through a function calls it again, so it cannot return.";
    L0029, "collection-copied-in-loop", false,
        "An update in a loop copies the whole collection on every iteration.";
    L0030, "collection-copied-through-variable", false,
        "A collection is changed in a variable while its old place still holds it.";
    L0031, "operator-not-arithmetic", false,
        "The method behind an arithmetic operator joins its sides, ignores one or always stops.";
    L0032, "guard-that-fails-a-test", true,
        "Use `#require` instead of a guard or an arm that only fails the test.";
    L0033, "collection-read-after-change", false,
        "A collection is changed while its old value is needed later, which copies it.";
    L0034, "field-copied-by-call", false,
        "A method copies the collection in a field, because something it runs could look at the field or wait.";
}

impl LintCode {
    /// These checks involve an API design judgment, even when all types are known.
    pub const fn extended_only(self) -> bool {
        matches!(self, Self::L0027)
    }

    /// Returns the full [`LintRule`] descriptor for this code.
    pub const fn rule(self) -> LintRule {
        LintRule {
            code: self,
            name: self.name(),
            summary: self.summary(),
        }
    }

    /// Parses a lint code (`L0001`, case-insensitive) or rule name
    /// (`never-mutated-var` or `never_mutated_var`, case-insensitive).
    pub fn parse(token: &str) -> Option<Self> {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return None;
        }
        for code in Self::ALL {
            if trimmed.eq_ignore_ascii_case(code.code()) {
                return Some(code);
            }
            if trimmed.eq_ignore_ascii_case(code.name()) {
                return Some(code);
            }
            if trimmed.len() == code.name().len()
                && trimmed
                    .bytes()
                    .zip(code.name().bytes())
                    .all(|(a, b)| a.to_ascii_lowercase() == b || (a == b'_' && b == b'-'))
            {
                return Some(code);
            }
        }
        None
    }
}

impl fmt::Display for LintCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// Metadata describing a single lint rule in the catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LintRule {
    pub code: LintCode,
    pub name: &'static str,
    pub summary: &'static str,
}

/// Both command line drivers share the same list.
pub fn format_catalog() -> String {
    use fmt::Write as _;
    let mut text =
        String::from("Code   Fix  Group     Name                           Description\n");
    for rule in LintRule::all() {
        let available = if rule.code.fixable() { "yes" } else { "-" };
        let group = if rule.code.extended_only() {
            "extended"
        } else {
            "default"
        };
        let _ = writeln!(
            text,
            "{}  {available:<3}  {group:<8}  {:<30} {}",
            rule.code, rule.name, rule.summary
        );
    }
    text
}
