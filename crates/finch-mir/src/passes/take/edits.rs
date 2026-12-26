//! Which locals hold a value that is changed later.

use std::collections::{BTreeMap, BTreeSet};

use crate::ir::{
    FuncId, LocalId, MirCallee, MirFunction, MirModule, MirType, Operand, Rvalue, StatementKind,
    TerminatorKind,
};
use crate::passes::arc_elaborate::takes_claim;
use crate::passes::borrow::changes_borrowed;

type Local = (FuncId, LocalId);

/// The locals whose value, or a part of it, can reach an operation that
/// changes a buffer in place. Every other value is only read, and can be lent.
pub(super) struct Edits(BTreeSet<Local>);

impl Edits {
    pub(super) fn of(module: &MirModule, functions: &[MirFunction]) -> Self {
        let mut graph = Graph {
            module,
            functions,
            found: BTreeSet::new(),
            sources: BTreeMap::new(),
        };
        for func in functions {
            graph.visit(func);
        }
        let mut pending: Vec<_> = graph.found.iter().copied().collect();
        while let Some(at) = pending.pop() {
            for &from in graph.sources.get(&at).into_iter().flatten() {
                if graph.found.insert(from) {
                    pending.push(from);
                }
            }
        }
        Self(graph.found)
    }

    pub(super) fn reach(&self, func: FuncId, local: LocalId) -> bool {
        self.0.contains(&(func, local))
    }
}

struct Graph<'a> {
    module: &'a MirModule,
    functions: &'a [MirFunction],
    found: BTreeSet<Local>,
    /// From a local to those that its value came from.
    sources: BTreeMap<Local, Vec<Local>>,
}

impl Graph<'_> {
    fn visit(&mut self, func: &MirFunction) {
        let counted: Vec<_> = func
            .locals
            .iter()
            .map(|decl| decl.owns_claim(self.module))
            .collect();
        let counted = |local: LocalId| counted[local.index()];
        // A method that gives back a value of the type of its receiver hands
        // its fields on. The caller may change them next.
        let gives_back = func
            .params
            .iter()
            .any(|param| holds(self.module, &func.return_ty, &func.locals[param.index()].ty));
        for stmt in func.blocks.iter().flat_map(|block| &block.statements) {
            let StatementKind::Assign { dest, value } = &stmt.kind else {
                continue;
            };
            if dest.is_array_element() {
                self.found.insert((func.id, dest.local));
            }
            match value {
                Rvalue::Use(op) => {
                    if let (Some(to), Some(from)) = (dest.whole(), op.place())
                        && counted(to)
                    {
                        let sources = self.sources.entry((func.id, to)).or_default();
                        sources.push((func.id, from.local));
                        if to == LocalId::RETURN_PLACE && gives_back {
                            self.found.insert((func.id, from.local));
                        }
                    }
                }
                Rvalue::Aggregate { operands, .. } if gives_back => {
                    let places = operands.iter().filter_map(Operand::place);
                    let parts = places.filter(|place| counted(place.local));
                    self.found.extend(parts.map(|place| (func.id, place.local)));
                }
                _ => {}
            }
        }
        for block in &func.blocks {
            let Some(TerminatorKind::Call { callee, args, .. }) =
                block.terminator.as_ref().map(|t| &t.kind)
            else {
                continue;
            };
            for (index, arg) in args.iter().enumerate() {
                let Some(place) = arg.place().filter(|place| counted(place.local)) else {
                    continue;
                };
                let local = (func.id, place.local);
                if let MirCallee::Direct(id) = callee {
                    let target = self.functions.get(id.index());
                    if let Some(&param) = target.and_then(|target| target.params.get(index)) {
                        self.sources.entry((*id, param)).or_default().push(local);
                    }
                } else if !self.module.lends_receiver(callee, index)
                    && (takes_claim(callee, index) || changes_borrowed(callee, index))
                {
                    // Nobody knows what a function behind a pointer does.
                    self.found.insert(local);
                }
            }
        }
    }
}

/// Is `part` the whole type, or the payload of an optional, a result or a tuple?
fn holds(module: &MirModule, whole: &MirType, part: &MirType) -> bool {
    !matches!(part, MirType::Class(_))
        && part.needs_arc(module)
        && (whole == part
            || match whole {
                MirType::Tuple(items) => items.iter().any(|item| holds(module, item, part)),
                MirType::Enum(id) => module.enum_def(*id).is_some_and(|def| {
                    let mut fields = def.variants.iter().flat_map(|variant| &variant.fields);
                    fields.any(|field| field == part)
                }),
                _ => false,
            })
}
