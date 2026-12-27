//! MIR function, local slot declarations, lexical scopes, basic blocks, and
//! cross-task handoff site metadata.

use std::collections::BTreeSet;

use finch_diagnostics::Span;

use crate::ir::MirModule;
use crate::ir::place::Operand;
use crate::ir::stmt::{Rvalue, Statement, StatementKind};
use crate::ir::term::{Terminator, TerminatorKind};
use crate::ir::types::{BlockId, ExitActionId, FuncId, LocalId, MirType, ScopeId};

/// Classification of a local slot inside a [`MirFunction`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LocalKind {
    /// Reserved return slot `_0`.
    Return,
    /// Function parameter `_1..=N`.
    Param,
    /// Named user variable (`let` or `var`).
    User,
    /// Compiler-generated temporary.
    Temp,
    /// Compiler-generated `Bool` initialization drop flag tracking a conditional ARC local.
    DropFlag {
        /// The ARC local whose initialization state this boolean flag tracks.
        tracked: LocalId,
    },
    /// A lazy join has supplied the current iteration's result. A false flag
    /// says nothing about ownership of a result from an earlier iteration.
    JoinFlag { tracked: LocalId },
}

impl LocalKind {
    pub(crate) fn tracked_slot(self) -> Option<LocalId> {
        match self {
            Self::DropFlag { tracked } | Self::JoinFlag { tracked } => Some(tracked),
            _ => None,
        }
    }
}

/// Declaration metadata for one local slot (`_N`) in a [`MirFunction`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalDecl {
    /// Concrete monomorphized slot type.
    pub ty: MirType,
    /// Role of this local slot.
    pub kind: LocalKind,
    /// `true` if the binding may be reassigned (`var` or mutable temporary).
    pub is_mutable: bool,
    /// `true` for weak reference slots (primarily class properties; locals are strong).
    ///
    /// The slot is empty when the function starts and can always be read. ARC
    /// elaboration clears it on every exit.
    pub is_weak: bool,
    /// The slot reads a value that another owner keeps alive. It holds no
    /// claim, so nothing may release it or move out of it.
    pub is_borrowed: bool,
    /// Optional human-readable source name (for pretty-printing and diagnostics).
    pub name: Option<String>,
    /// Declaration source span.
    pub span: Span,
    /// Lexical/cleanup scope owning this local.
    pub scope: ScopeId,
}

impl LocalDecl {
    /// Creates a local declaration with explicit metadata.
    pub fn new(
        ty: MirType,
        kind: LocalKind,
        is_mutable: bool,
        name: Option<String>,
        span: Span,
        scope: ScopeId,
    ) -> Self {
        Self {
            ty,
            kind,
            is_mutable,
            is_weak: false,
            is_borrowed: false,
            name,
            span,
            scope,
        }
    }

    /// Does this slot own a counted reference while it is initialized?
    pub(crate) fn owns_claim(&self, module: &MirModule) -> bool {
        !self.is_weak && !self.is_borrowed && self.ty.needs_arc(module)
    }
}

/// Lexical and cleanup scope metadata (historical design archive: `book/mir.md#function-schema`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeData {
    /// Unique scope ID in [`MirFunction::scopes`].
    pub id: ScopeId,
    /// Enclosing parent scope (`None` only for `ScopeId::ROOT`).
    pub parent: Option<ScopeId>,
    /// Locals owned by this scope (released in reverse order on scope exit).
    pub owned_locals: Vec<LocalId>,
    /// Optional `scoped` `onExit` obligation associated with this scope.
    pub exit_action: Option<ExitActionId>,
    /// Optional runtime child-task scope handle local (`rt_scope_begin` / `rt_scope_drain`).
    pub child_scope_local: Option<LocalId>,
    /// Source span of the lexical block/operation.
    pub span: Span,
}

impl ScopeData {
    /// Creates a new scope with no locals, exit action, or child scope handle yet.
    pub fn new(id: ScopeId, parent: Option<ScopeId>, span: Span) -> Self {
        Self {
            id,
            parent,
            owned_locals: Vec::new(),
            exit_action: None,
            child_scope_local: None,
            span,
        }
    }
}

/// Metadata describing one `scoped` `onExit` cleanup obligation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitActionMeta {
    /// Unique ID in [`MirFunction::exit_actions`].
    pub id: ExitActionId,
    /// Scope that owns this exit action.
    pub scope: ScopeId,
    /// Optional acquired resource local passed into `onExit`.
    pub resource_local: Option<LocalId>,
    /// Source span of the `scoped` call.
    pub span: Span,
}

/// How an outgoing argument crosses a task boundary at a publication site
/// (`guide/src/isolation-and-sending.md#handing-ownership-to-a-child`;
/// historical design archive: `book/handoff.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HandoffMode {
    /// Exclusive ownership transfer (`move`): retires sender-side aliases,
    /// flushes suspects if needed, and emits `MakeSharedLeaves` for aliased descendants.
    Transfer,
    /// Shared copy across tasks (`T: Send`): emits `MakeShared` before the call.
    ShareCopy,
}

/// Per-argument publication metadata attached to a cross-task call site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffArg {
    /// Index into `TerminatorKind::Call::args` of the outgoing argument.
    pub arg_index: usize,
    /// Exclusive `Transfer` vs `ShareCopy`.
    pub mode: HandoffMode,
    /// Redundant sender-side alias locals belonging to the transferred region
    /// that must receive `RcDec` + `StorageDead` before `FlushSuspects`.
    pub aliases: Vec<LocalId>,
    /// `true` when an acyclic payload (e.g. a byte buffer) relies on draining a
    /// dead incoming cycle to retire outside claims (historical design archive: `book/handoff.md#when-a-cycle-owns-the-buffer`).
    pub relies_on_drain: bool,
}

/// Cross-task publication metadata for a specific [`TerminatorKind::Call`](crate::ir::TerminatorKind::Call) block.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HandoffMeta {
    /// Outgoing argument descriptors for this publication call.
    pub args: Vec<HandoffArg>,
}

impl HandoffMeta {
    /// A single moved payload with no surviving sender-side aliases.
    pub fn transfer(arg_index: usize) -> Self {
        Self::single(arg_index, HandoffMode::Transfer)
    }

    /// A single outgoing payload with no aliases to retire.
    pub(crate) fn single(arg_index: usize, mode: HandoffMode) -> Self {
        Self {
            args: vec![HandoffArg {
                arg_index,
                mode,
                aliases: Vec::new(),
                relies_on_drain: false,
            }],
        }
    }
}

/// A single basic block in a [`MirFunction`] CFG.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BasicBlock {
    /// Block ID (`bb0`, `bb1`, ...).
    pub id: BlockId,
    /// Sequential non-branching statements.
    pub statements: Vec<Statement>,
    /// Block terminator (`None` only while under construction; rejected by verifier).
    pub terminator: Option<Terminator>,
}

impl BasicBlock {
    /// Creates an empty unterminated basic block.
    pub fn new(id: BlockId) -> Self {
        Self {
            id,
            statements: Vec::new(),
            terminator: None,
        }
    }

    /// Returns `true` if this block already has a terminator.
    pub const fn is_terminated(&self) -> bool {
        self.terminator.is_some()
    }
}

/// A complete MIR function with typed locals, lexical scopes, and a basic-block CFG.
///
/// Invariants:
/// - `locals[0]` (`_0`) is always the return slot (`LocalKind::Return`).
/// - `locals[1..=params.len()]` are the function parameters (`LocalKind::Param`).
/// - `scopes[0]` (`ScopeId::ROOT`) is always the root function scope.
/// - `blocks[0]` (`BlockId::ENTRY` / `bb0`) is always the entry block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirFunction {
    /// Function ID in [`MirModule::functions`](crate::ir::MirModule::functions).
    pub id: FuncId,
    /// Mangled/canonical symbol name (e.g. `"finch_main"`, `"decorate"`).
    pub symbol: String,
    /// Parameter local IDs (`_1..=N`).
    pub params: Vec<LocalId>,
    /// Non-owning storage parameters (+0). The caller keeps their owner
    /// alive through normal completion and both failure continuations.
    pub borrowed_params: BTreeSet<LocalId>,
    /// Function return type (matches `locals[0].ty`).
    pub return_ty: MirType,
    /// Optional propagated error type (for functions using the 3-status `Err` path).
    pub error_ty: Option<MirType>,
    /// Whether this function participates in cooperative cancellation (`CallStatus::Cancel`).
    pub is_cancellable: bool,
    /// Set on a `par let` thunk whose parent waits for it straight away.
    /// It may run on the parent's stack instead of a new task.
    pub parent_waits: bool,
    /// `true` for `onExit` / `Drop.drop` functions that execute with cancellation masked.
    pub is_exit_action: bool,
    /// Set on a function that can call itself. If its task has to stop when
    /// it starts, this function runs instead. It takes the same arguments,
    /// releases them and reports the cancellation.
    pub stop: Option<FuncId>,
    /// Local slot declarations (`_0` return slot, `_1..` params, then user/temps).
    pub locals: Vec<LocalDecl>,
    /// Lexical and cleanup scopes (`scope#0` is root).
    pub scopes: Vec<ScopeData>,
    /// Registered `scoped` `onExit` actions in this function.
    pub exit_actions: Vec<ExitActionMeta>,
    /// Turn acquired at method entry. Release after dropping private locals
    /// and before dropping the pinned receiver.
    pub actor_guard: Option<ExitActionId>,
    /// CFG basic blocks (`bb0` is entry).
    pub blocks: Vec<BasicBlock>,
    /// Source span of the function declaration.
    pub span: Span,
}

impl MirFunction {
    /// An empty function that takes and returns what this one does: the same
    /// parameter declarations, return type, error type and span. Every other
    /// flag has its default, for the caller to decide.
    pub(crate) fn with_params_of(&self, id: FuncId, symbol: String) -> Self {
        let decl = |&param: &LocalId| {
            let LocalDecl { name, ty, span, .. } = &self.locals[param.index()];
            (name.clone(), ty.clone(), *span)
        };
        let params = self.params.iter().map(decl).collect();
        let mut like = Self::new(id, symbol, params, self.return_ty.clone(), self.span);
        like.error_ty.clone_from(&self.error_ty);
        like
    }

    /// Creates a new `MirFunction` with `_0` return slot, parameter locals `_1..=N`,
    /// root scope `scope#0`, and empty entry block `bb0`.
    pub fn new(
        id: FuncId,
        symbol: impl Into<String>,
        param_defs: Vec<(Option<String>, MirType, Span)>,
        return_ty: MirType,
        span: Span,
    ) -> Self {
        let mut locals = Vec::with_capacity(1 + param_defs.len());
        locals.push(LocalDecl::new(
            return_ty.clone(),
            LocalKind::Return,
            true,
            Some("_return".to_owned()),
            span,
            ScopeId::ROOT,
        ));

        let mut root_scope = ScopeData::new(ScopeId::ROOT, None, span);
        let mut params = Vec::with_capacity(param_defs.len());
        for (name, ty, pspan) in param_defs {
            let local_id = LocalId::new(locals.len() as u32);
            locals.push(LocalDecl::new(
                ty,
                LocalKind::Param,
                false,
                name,
                pspan,
                ScopeId::ROOT,
            ));
            params.push(local_id);
            root_scope.owned_locals.push(local_id);
        }

        Self {
            id,
            symbol: symbol.into(),
            params,
            borrowed_params: BTreeSet::new(),
            return_ty,
            error_ty: None,
            is_cancellable: true,
            parent_waits: false,
            is_exit_action: false,
            stop: None,
            locals,
            scopes: vec![root_scope],
            exit_actions: Vec::new(),
            actor_guard: None,
            blocks: vec![BasicBlock::new(BlockId::ENTRY)],
            span,
        }
    }

    /// Explicit transfers and shared arguments in block order.
    pub fn handoffs(&self) -> impl Iterator<Item = (BlockId, &HandoffMeta)> {
        self.blocks.iter().filter_map(|block| {
            if let TerminatorKind::Call {
                handoff: Some(meta),
                ..
            } = &block.terminator.as_ref()?.kind
            {
                Some((block.id, meta.as_ref()))
            } else {
                None
            }
        })
    }

    /// Returns the declaration of `local`, if in bounds.
    pub fn local_decl(&self, local: LocalId) -> Option<&LocalDecl> {
        self.locals.get(local.index())
    }

    /// Can a closure value point at this function? A closure call always
    /// passes an outcome record sized for a result without an error payload,
    /// so its entry is cancellable and declares no error type.
    pub const fn is_closure_entry(&self) -> bool {
        self.is_cancellable && self.error_ty.is_none()
    }

    /// Does this local read a value that somebody else owns?
    pub fn is_borrowed(&self, local: LocalId) -> bool {
        self.local_decl(local).is_some_and(|decl| decl.is_borrowed)
    }

    /// Does this local own a counted reference while it is initialized? A
    /// parameter in `borrowed_params` does not. [`LocalDecl::owns_claim`] does
    /// not know that set and says that it does. The two can differ only
    /// because `verify/storage.rs` rejects every move, replacement, release
    /// and end of storage of such a parameter.
    pub(crate) fn owns_claim(&self, module: &MirModule, local: LocalId) -> bool {
        !self.borrowed_params.contains(&local)
            && self
                .local_decl(local)
                .is_some_and(|decl| decl.owns_claim(module))
    }

    /// Does this local read a value that another owner keeps alive?
    pub fn reads_without_claim(&self, local: LocalId) -> bool {
        self.borrowed_params.contains(&local) || self.is_borrowed(local)
    }

    /// These locals and every local that receives a whole copy of one,
    /// directly or through another copy.
    pub(crate) fn with_copies(
        &self,
        locals: impl IntoIterator<Item = LocalId>,
    ) -> BTreeSet<LocalId> {
        let mut found: BTreeSet<_> = locals.into_iter().collect();
        loop {
            let before = found.len();
            for stmt in self.blocks.iter().flat_map(|block| &block.statements) {
                if let StatementKind::Assign {
                    dest,
                    value: Rvalue::Use(Operand::Copy(source) | Operand::Move(source)),
                } = &stmt.kind
                    && let (Some(dest), Some(source)) = (dest.whole(), source.whole())
                    && found.contains(&source)
                {
                    found.insert(dest);
                }
            }
            if found.len() == before {
                return found;
            }
        }
    }

    /// Append a statement to a block.
    pub(crate) fn push(&mut self, at: BlockId, statement: Statement) {
        self.blocks[at.index()].statements.push(statement);
    }

    /// End a block.
    pub(crate) fn terminate(&mut self, at: BlockId, kind: TerminatorKind, span: Span) {
        self.blocks[at.index()].terminator = Some(Terminator::new(kind, span));
    }

    /// Returns the basic block for `id`, if in bounds.
    pub fn block(&self, id: BlockId) -> Option<&BasicBlock> {
        self.blocks.get(id.index())
    }

    /// Returns the scope metadata for `id`, if in bounds.
    pub fn scope(&self, id: ScopeId) -> Option<&ScopeData> {
        self.scopes.get(id.index())
    }

    /// Allocates a new local slot in `scope` and registers it in `scope.owned_locals`.
    pub fn add_local(
        &mut self,
        ty: MirType,
        kind: LocalKind,
        is_mutable: bool,
        name: Option<String>,
        span: Span,
        scope: ScopeId,
    ) -> LocalId {
        let id = LocalId::new(self.locals.len() as u32);
        self.locals
            .push(LocalDecl::new(ty, kind, is_mutable, name, span, scope));
        if let Some(scope_data) = self.scopes.get_mut(scope.index()) {
            scope_data.owned_locals.push(id);
        }
        id
    }

    /// Allocates a new child lexical scope under `parent`.
    pub fn add_scope(&mut self, parent: ScopeId, span: Span) -> ScopeId {
        let id = ScopeId::new(self.scopes.len() as u32);
        self.scopes.push(ScopeData::new(id, Some(parent), span));
        id
    }

    /// Allocates a new basic block and returns its [`BlockId`].
    pub fn add_block(&mut self) -> BlockId {
        let id = BlockId::new(self.blocks.len() as u32);
        self.blocks.push(BasicBlock::new(id));
        id
    }

    /// Returns a vector indexed by `BlockId` marking every block that can reach
    /// itself along a non-empty path in the CFG (i.e. belongs to a loop).
    ///
    /// Runs in `O(V + E)` time using iterative Tarjan strongly connected
    /// components so large CFGs cannot blow the stack or trigger quadratic DFS.
    pub fn loop_blocks(&self) -> Vec<bool> {
        let succs = self.successor_indices();
        loop_blocks_from_succs(&succs)
    }

    /// Returns a vector indexed by `BlockId` indicating whether any call,
    /// allocation, non-empty string literal, or loop is reachable via at least
    /// one CFG edge from that block.
    pub fn work_after(&self) -> Vec<bool> {
        let succs = self.successor_indices();
        let in_loop = loop_blocks_from_succs(&succs);
        let mut works: Vec<bool> = self
            .blocks
            .iter()
            .zip(in_loop)
            .map(|(block, looped)| {
                looped
                    || block.statements.iter().any(|s| s.kind.does_work())
                    || block
                        .terminator
                        .as_ref()
                        .is_some_and(|t| t.kind.does_work())
            })
            .collect();
        let follows = |works: &[bool], at: usize| {
            succs
                .get(at)
                .is_some_and(|next| next.iter().any(|&b| works.get(b).copied().unwrap_or(true)))
        };
        let mut changed = true;
        while changed {
            changed = false;
            for at in (0..works.len()).rev() {
                if !works[at] && follows(&works, at) {
                    works[at] = true;
                    changed = true;
                }
            }
        }
        (0..works.len()).map(|at| follows(&works, at)).collect()
    }

    /// The blocks that each block can go to, by index.
    pub(crate) fn successor_indices(&self) -> Vec<Vec<usize>> {
        self.blocks
            .iter()
            .map(|b| {
                b.terminator
                    .as_ref()
                    .map(|t| {
                        t.kind
                            .successors()
                            .into_iter()
                            .map(BlockId::index)
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .collect()
    }

    /// Registers a new `scoped` `onExit` obligation and attaches it to `scope`.
    pub fn add_exit_action(
        &mut self,
        scope: ScopeId,
        resource_local: Option<LocalId>,
        span: Span,
    ) -> ExitActionId {
        let id = ExitActionId::new(self.exit_actions.len() as u32);
        self.exit_actions.push(ExitActionMeta {
            id,
            scope,
            resource_local,
            span,
        });
        if let Some(scope_data) = self.scopes.get_mut(scope.index()) {
            scope_data.exit_action = Some(id);
        }
        id
    }
}

/// Iterative Tarjan SCC marking every node belonging to a self-loop or an SCC
/// of size `>= 2`. Out-of-bounds successor indices are ignored.
fn loop_blocks_from_succs(succs: &[Vec<usize>]) -> Vec<bool> {
    let n = succs.len();
    let mut in_loop = vec![false; n];
    let mut indices = vec![u32::MAX; n];
    let mut lowlink = vec![0u32; n];
    let mut on_stack = vec![false; n];
    let mut scc_stack: Vec<usize> = Vec::new();
    let mut call_stack: Vec<(usize, usize)> = Vec::new();
    let mut next_index = 0u32;

    for root in 0..n {
        if indices[root] != u32::MAX {
            continue;
        }
        indices[root] = next_index;
        lowlink[root] = next_index;
        next_index += 1;
        scc_stack.push(root);
        on_stack[root] = true;
        call_stack.push((root, 0));

        while let Some((v, edge_idx)) = call_stack.pop() {
            if let Some(&to) = succs[v].get(edge_idx) {
                call_stack.push((v, edge_idx + 1));
                if to >= n {
                    continue;
                }
                if to == v {
                    in_loop[v] = true;
                }
                if indices[to] == u32::MAX {
                    indices[to] = next_index;
                    lowlink[to] = next_index;
                    next_index += 1;
                    scc_stack.push(to);
                    on_stack[to] = true;
                    call_stack.push((to, 0));
                } else if on_stack[to] {
                    lowlink[v] = lowlink[v].min(indices[to]);
                }
            } else {
                if lowlink[v] == indices[v]
                    && let Some(pos) = scc_stack.iter().rposition(|&w| w == v)
                {
                    let slice = &scc_stack[pos..];
                    let is_cycle = slice.len() >= 2;
                    for &w in slice {
                        on_stack[w] = false;
                        if is_cycle {
                            in_loop[w] = true;
                        }
                    }
                    scc_stack.truncate(pos);
                }
                if let Some(&(parent, _)) = call_stack.last() {
                    lowlink[parent] = lowlink[parent].min(lowlink[v]);
                }
            }
        }
    }
    in_loop
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loop_blocks_handles_diamonds_self_loops_sccs_and_unreachable_cycles() {
        // 0 -> 1, 0 -> 2 (diamond entry, acyclic)
        // 1 -> 2, 2 -> 3 (acyclic)
        // 3 -> 4, 4 -> 3, 4 -> 5 (2-node cycle reaching exit 5)
        // 5 -> 5 (self-loop exit)
        // 6 -> 7, 7 -> 6 (unreachable 2-node cycle)
        let succs = vec![
            vec![1, 2],
            vec![2],
            vec![3],
            vec![4],
            vec![3, 5],
            vec![5],
            vec![7],
            vec![6],
        ];
        assert_eq!(
            loop_blocks_from_succs(&succs),
            vec![false, false, false, true, true, true, true, true]
        );
    }

    #[test]
    fn loop_blocks_does_not_mark_predecessors_or_successors_of_cycle() {
        // 0 -> 1 -> 2 -> 1, 2 -> 3 -> 4
        let succs = vec![vec![1], vec![2], vec![1, 3], vec![4], vec![]];
        assert_eq!(
            loop_blocks_from_succs(&succs),
            vec![false, true, true, false, false]
        );
    }
}
