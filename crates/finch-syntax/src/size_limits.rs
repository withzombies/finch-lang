//! The limits for the length of a file and of one function.
//!
//! A file should be short enough to read as a whole, for a person and for a
//! language model: 1,500 lines are about 18,000 tokens. The lint `L0014`
//! recommends much less.
//!
//! Several passes compare or keep facts for each pair of a statement and a
//! name in one function, so their time grows with the square of its length.
//! No function that people write comes near this limit. A generator that does
//! gets an error at once instead of a build that seems to hang.

use finch_diagnostics::{Diagnostic, DiagnosticBag, FileId, Span, codes};

use crate::ast::visit::{Visitor, walk_block, walk_expr, walk_func_decl, walk_stmt};
use crate::ast::{Block, Expr, ExprKind, FuncDecl, SourceFile, Stmt};

/// Lines in one file, with comments and blank lines.
const MAX_LINES: usize = 1_500;

/// Statements and `match` arms in one function, with those of its closures.
/// The elements of a literal do not count.
const MAX_STATEMENTS: usize = 800;

/// Report a file with more lines than the limit at its first line too many.
pub(crate) fn check_file(id: FileId, source: &str, bag: &mut DiagnosticBag) {
    let Some((end, _)) = source.match_indices('\n').nth(MAX_LINES - 1) else {
        return;
    };
    let start = end + 1;
    if start == source.len() {
        return;
    }
    let lines = source.lines().count();
    bag.emit(
        Diagnostic::error(format!("a file can have at most {MAX_LINES} lines"))
            .with_code(codes::E0132)
            .with_primary_label(
                Span::from_offsets(id, start as u32, start as u32),
                format!("line {} starts here, and the file has {lines}", MAX_LINES + 1),
            )
            .with_help("move related declarations into another file in the same folder, which is the same module"),
    );
}

/// Report each function of `file` that has more statements than the limit.
pub(crate) fn check_functions(file: &SourceFile, bag: &mut DiagnosticBag) {
    let mut size = FunctionSize {
        bag,
        name: None,
        count: None,
    };
    size.visit_source_file(file);
}

struct FunctionSize<'a> {
    bag: &'a mut DiagnosticBag,
    /// The name of the function around the current code.
    name: Option<Span>,
    /// The statements so far in the outermost body, or `None` outside of one.
    count: Option<usize>,
}

impl FunctionSize<'_> {
    fn add_one(&mut self) {
        if let Some(count) = &mut self.count {
            *count += 1;
        }
    }
}

impl<'ast> Visitor<'ast> for FunctionSize<'_> {
    fn visit_func_decl(&mut self, func: &'ast FuncDecl) {
        let outer = self.name;
        self.name = outer.or(Some(func.name.span));
        walk_func_decl(self, func);
        self.name = outer;
    }

    fn visit_block(&mut self, block: &'ast Block) {
        if self.count.is_some() {
            return walk_block(self, block);
        }
        self.count = Some(0);
        walk_block(self, block);
        let count = self.count.take().unwrap_or(0);
        if count > MAX_STATEMENTS {
            // An `init` or a computed property has no name to point at.
            let start = Span::new(block.span.file, block.span.start, block.span.start);
            self.bag.emit(too_long(count, self.name.unwrap_or(start)));
        }
    }

    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        self.add_one();
        walk_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        if let ExprKind::Match { arms, .. } = &expr.kind {
            arms.iter().for_each(|_| self.add_one());
        }
        walk_expr(self, expr);
    }
}

fn too_long(count: usize, span: Span) -> Diagnostic {
    Diagnostic::error(format!(
        "a function can have at most {MAX_STATEMENTS} statements and `match` arms"
    ))
    .with_code(codes::E0131)
    .with_primary_label(span, format!("this one has {count}, with its closures"))
    .with_help("divide it into smaller functions, or keep the data in an array or a dictionary")
}
