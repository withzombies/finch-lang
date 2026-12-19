//! Propagate parameter origins along local bindings and writes. Only an
//! iterator binding projects the input into an element of the source.

use std::collections::{HashMap, HashSet};

use super::{HirParam, SemaContext, Ty, is_item_of};
use crate::ids::LocalId;

/// A reducer can put an item into its accumulator, then pass it through a
/// different type on the next iteration. Preserve which part of the source
/// can reach that value, including when the source itself also has uses.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Origin {
    pub(super) param: usize,
    pub(super) element: bool,
}

/// During discovery an expression names the locals it reads. During effect
/// checking it carries only resolved parameter origins. Keeping those
/// separate lets both passes use the same expression and pattern rules.
#[derive(Default)]
pub(super) struct Sources {
    pub(super) params: HashSet<Origin>,
    locals: Vec<LocalId>,
}

impl Sources {
    pub(super) fn is_empty(&self) -> bool {
        self.params.is_empty() && self.locals.is_empty()
    }

    pub(super) fn extend(&mut self, other: Self) {
        self.params.extend(other.params);
        self.locals.extend(other.locals);
    }
}

#[derive(Clone, Copy)]
pub(super) struct Projection<'a> {
    pub(super) iterable: &'a Ty,
    pub(super) item: &'a Ty,
}

#[derive(Clone, Copy)]
struct Edge<'a> {
    target: LocalId,
    projection: Option<Projection<'a>>,
}

impl Edge<'_> {
    fn apply(self, ctx: &SemaContext, params: &[HirParam], mut origin: Origin) -> Origin {
        if let Some(Projection { iterable, item }) = self.projection {
            let source = &params[origin.param].ty;
            if source != item && (source == iterable || is_item_of(ctx, source, item)) {
                origin.element = true;
            }
        }
        origin
    }
}

enum Phase<'a> {
    Direct,
    Discover(HashMap<LocalId, Vec<Edge<'a>>>),
    Resolved,
}

pub(super) struct Origins<'a> {
    ctx: &'a SemaContext,
    params: &'a [HirParam],
    known: HashMap<LocalId, HashSet<Origin>>,
    phase: Phase<'a>,
}

impl<'a> Origins<'a> {
    pub(super) fn new(ctx: &'a SemaContext, params: &'a [HirParam], has_writes: bool) -> Self {
        let known = params
            .iter()
            .enumerate()
            .map(|(param, p)| {
                (
                    p.local_id,
                    HashSet::from([Origin {
                        param,
                        element: false,
                    }]),
                )
            })
            .collect();
        let phase = if has_writes {
            Phase::Discover(HashMap::new())
        } else {
            Phase::Direct
        };
        Self {
            ctx,
            params,
            known,
            phase,
        }
    }

    pub(super) fn read(&self, id: LocalId) -> Sources {
        match self.phase {
            Phase::Discover(_) => Sources {
                locals: vec![id],
                ..Sources::default()
            },
            _ => Sources {
                params: self.known.get(&id).cloned().unwrap_or_default(),
                ..Sources::default()
            },
        }
    }

    pub(super) fn bind(
        &mut self,
        target: LocalId,
        inputs: &Sources,
        projection: Option<Projection<'a>>,
    ) {
        let edge = Edge { target, projection };
        match &mut self.phase {
            Phase::Discover(outgoing) => {
                for &local in &inputs.locals {
                    outgoing.entry(local).or_default().push(edge);
                }
            }
            Phase::Direct if !inputs.params.is_empty() => {
                let dest = self.known.entry(target).or_default();
                dest.extend(
                    inputs
                        .params
                        .iter()
                        .map(|&o| edge.apply(self.ctx, self.params, o)),
                );
            }
            Phase::Direct | Phase::Resolved => {}
        }
    }

    /// Each (local, parameter, projection) fact enters the worklist at most
    /// once, even in a cycle. Return the edge count for work-bound tests.
    pub(super) fn propagate(&mut self) -> usize {
        let Phase::Discover(outgoing) = std::mem::replace(&mut self.phase, Phase::Resolved) else {
            return 0;
        };
        let mut pending: Vec<_> = self
            .known
            .iter()
            .flat_map(|(&local, origins)| origins.iter().map(move |&origin| (local, origin)))
            .collect();
        let mut visits = 0;
        while let Some((local, origin)) = pending.pop() {
            let Some(edges) = outgoing.get(&local) else {
                continue;
            };
            visits += edges.len();
            for &edge in edges {
                let fact = edge.apply(self.ctx, self.params, origin);
                if self.known.entry(edge.target).or_default().insert(fact) {
                    pending.push((edge.target, fact));
                }
            }
        }
        visits
    }
}
