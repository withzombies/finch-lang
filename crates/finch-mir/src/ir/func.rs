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

    /// Does this local read a value that somebody else owns?
    pub fn is_borrowed(&self, local: LocalId) -> bool {
        self.local_decl(local).is_some_and(|decl| decl.is_borrowed)
    }

    pub(crate) fn owns_claim(&self, module: &MirModule, local: LocalId) -> bool {
        self.local_decl(local)
            .is_some_and(|decl| decl.owns_claim(module))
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
