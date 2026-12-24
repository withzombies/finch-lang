//! Functions and types belong to a module. One written inside a function is
//! parsed as a whole, so that the message can show how to write it instead.

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use crate::ast::{Decl, DeclKind, FuncDecl, Stmt, StmtKind};

use super::Parser;

impl Parser<'_> {
    pub(super) fn parse_decl_stmt(&mut self, bag: &mut DiagnosticBag) -> Stmt {
        let start = self.cur_span();
        let errors = bag.len();
        let decl = self.parse_decl(bag);
        // A declaration with a syntax error is not used either, but the
        // syntax error comes first.
        if bag.len() == errors
            && let Some(diagnostic) = self.local_decl_error(&decl, start)
        {
            self.local_decls.push(diagnostic);
        }
        Stmt {
            id: self.next_id(),
            span: decl.span,
            kind: StmtKind::Decl(Box::new(decl)),
        }
    }

    fn local_decl_error(&self, decl: &Decl, start: Span) -> Option<Diagnostic> {
        let what = match &decl.kind {
            DeclKind::Func(_) => "function",
            DeclKind::Struct(_) => "struct",
            DeclKind::Class(d) if d.is_actor => "actor",
            DeclKind::Class(_) => "class",
            DeclKind::Enum(_) => "enum",
            DeclKind::Trait(_) => "trait",
            DeclKind::TypeAlias(_) => "type alias",
            DeclKind::Impl(_) => "an `impl` block",
            DeclKind::Import(_) | DeclKind::ModuleLet(_) | DeclKind::Error => return None,
        };
        let (subject, name) = match (decl.kind.name(), &decl.kind) {
            (Some(name), _) => (format!("{what} `{}`", name.name), name.span),
            (None, DeclKind::Impl(d)) => (what.to_string(), d.target_ty.span),
            (None, _) => return None,
        };
        let closure = match &decl.kind {
            DeclKind::Func(func) => self.as_closure(func),
            _ => None,
        };
        let help = match closure {
            Some(closure) => {
                format!("write a closure, as in `{closure}`, or move the function out")
            }
            None => "move it out, next to the function that uses it".to_string(),
        };
        Some(
            Diagnostic::error(format!("{subject} cannot be declared inside a function"))
                .with_code("E0129")
                .with_primary_label(
                    start.merge_or_self(name),
                    "only allowed at the top level of a file",
                )
                .with_help(help),
        )
    }

    /// `let name = { (n: Int) -> Int in ... }`. A closure has no type
    /// parameters and no default arguments.
    fn as_closure(&self, func: &FuncDecl) -> Option<String> {
        if !func.generics.is_empty()
            || (func.params.iter()).any(|p| p.default.is_some() || p.is_variadic)
        {
            return None;
        }
        let params: Vec<_> = func
            .params
            .iter()
            .map(|p| format!("{}: {}", p.int_name.name, self.source_slice(p.ty.span)))
            .collect();
        let result = func
            .ret_ty
            .as_ref()
            .map(|ty| format!(" -> {}", self.source_slice(ty.span)))
            .unwrap_or_default();
        let header = match (params.is_empty(), result.is_empty()) {
            (true, true) => String::new(),
            _ => format!("({}){result} in ", params.join(", ")),
        };
        Some(format!("let {} = {{ {header}... }}", func.name.name))
    }
}
