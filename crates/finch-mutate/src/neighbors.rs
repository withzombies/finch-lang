//! What can stand in place of a call of the library, from the list beside it,
//! `stdlib/mutations.tsv`. A row names declarations and never a text.

use std::collections::HashMap;
use std::sync::LazyLock;

use finch_sema::BuiltinOwner;
use finch_sema::hir::{CallTarget, HirExpr, HirExprKind};
use finch_sema::rewrite::{Declared, DeclaredItem, Tools};

use crate::interface::Neighbor;

const ROWS: &str = include_str!("../../../stdlib/mutations.tsv");

/// The rows of the list, in its order.
pub static NEIGHBORS: LazyLock<Vec<Neighbor>> = LazyLock::new(|| {
    let lines = ROWS.lines();
    let lines = lines.filter(|line| !line.is_empty() && !line.starts_with('#'));
    lines.filter_map(row).collect()
});

/// `kind`, what a person wrote, what stands there instead, and the question.
fn row(line: &'static str) -> Option<Neighbor> {
    let mut cells = line.split('\t');
    let row = Neighbor {
        kind: cells.next()?,
        written: cells.next()?,
        instead: cells.next()?,
        question: cells.next()?,
    };
    cells.next().is_none().then_some(row)
}

/// What a row puts in the place of a call.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Instead {
    /// Another declaration with the same types.
    Named(DeclaredItem),
    Value(Value),
}

/// A value that needs no other declaration.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Value {
    /// The receiver of the call.
    Receiver,
    /// The argument at this position.
    Argument(usize),
    True,
    /// The value of a `Result<Void, E>` that went well.
    Nothing,
    Ok(Box<Value>),
    /// The function in one argument runs with other arguments, `body(db)`.
    Run(usize, Vec<usize>),
}

impl Value {
    fn parse(text: &str, parameters: &[String]) -> Option<Self> {
        let position = |name: &str| parameters.iter().position(|known| known == name);
        if let Some(inner) = text.strip_prefix(".ok(") {
            let inner = Self::parse(inner.strip_suffix(')')?, parameters)?;
            return Some(Self::Ok(Box::new(inner)));
        }
        if let Some((function, rest)) = text.split_once('(')
            && !function.is_empty()
        {
            let names = rest.strip_suffix(')')?.split(", ");
            let names = names.filter(|name| !name.is_empty());
            let arguments = names.map(position).collect::<Option<_>>()?;
            return Some(Self::Run(position(function)?, arguments));
        }
        match text {
            "()" => Some(Self::Nothing),
            "self" => Some(Self::Receiver),
            "true" => Some(Self::True),
            name => position(name).map(Self::Argument),
        }
    }
}

/// The rows of a program: those whose declarations it has.
#[derive(Default)]
pub(crate) struct Known {
    rows: HashMap<DeclaredItem, Vec<(&'static Neighbor, Instead)>>,
}

impl Known {
    pub(crate) fn of(tools: &dyn Tools) -> Self {
        let library = tools.library();
        let library: HashMap<&str, &Declared> = library
            .iter()
            .map(|declared| (declared.name.as_str(), declared))
            .collect();
        let mut rows: HashMap<_, Vec<_>> = HashMap::new();
        for row in NEIGHBORS.iter() {
            let Some(written) = library.get(row.written) else {
                continue;
            };
            let named = library.get(row.instead);
            let named = named.map(|declared| Instead::Named(declared.item));
            let value = || Value::parse(row.instead, &written.parameters).map(Instead::Value);
            if let Some(instead) = named.or_else(value) {
                rows.entry(written.item).or_default().push((row, instead));
            }
        }
        Self { rows }
    }

    /// The rows for what `expr` calls or reads.
    pub(crate) fn rows(&self, expr: &HirExpr) -> &[(&'static Neighbor, Instead)] {
        let rows = item(expr).and_then(|item| self.rows.get(&item));
        rows.map_or(&[], Vec::as_slice)
    }
}

/// What a person named with `expr`. The compiler makes calls too, and those have
/// no name in the source.
fn item(expr: &HirExpr) -> Option<DeclaredItem> {
    let (item, name) = match &expr.kind {
        HirExprKind::Call {
            target: CallTarget::Direct { def_id, .. },
            names,
            ..
        } => (DeclaredItem::Function(*def_id), names.callee),
        HirExprKind::FieldAccess {
            receiver,
            builtin: Some(property),
            name_span,
            ..
        } => {
            let owner = BuiltinOwner::of(&receiver.ty)?;
            (DeclaredItem::Property(owner, *property), *name_span)
        }
        HirExprKind::EnumUnit {
            enum_def,
            tag,
            name_span,
        } => (DeclaredItem::Case(*enum_def, *tag), *name_span),
        _ => return None,
    };
    (!name.is_dummy()).then_some(item)
}
