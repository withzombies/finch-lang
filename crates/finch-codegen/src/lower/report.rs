//! What the compiled code of a function tells the debugger and the runtime.
//! It uses only the program and the machine code, so that each thread can do it
//! for its own functions.

use cranelift_codegen::{Context, isa::TargetIsa};
use cranelift_module::FuncId;
use finch_diagnostics::SourceMap;
use finch_mir::{MirCallee, MirFunction, MirModule, TerminatorKind};

use super::debug::{self, Locations};
use super::emit::CallSites;
use super::stack::{Compiled, EntryCalls, Part};
use super::traps::NamedCalls;

/// How to describe a compiled function.
pub(super) enum Report<'a> {
    None,
    /// Finch code calls it and it calls Finch code.
    Passage,
    Finch(Box<Written<'a>>),
}

/// A function of the program and the places of its instructions.
pub(super) struct Written<'a> {
    pub(super) mir: &'a MirModule,
    pub(super) function: &'a MirFunction,
    pub(super) sources: Option<&'a SourceMap>,
    pub(super) locations: Locations,
    pub(super) has_debug_info: bool,
    /// Those of the runtime functions in `finch_abi::traps::CALLS` that the
    /// program imports.
    pub(super) checked: Vec<FuncId>,
}

impl Report<'_> {
    pub(super) fn make(
        &self,
        compiled: &mut Compiled,
        ctx: &Context,
        entry: Option<&EntryCalls>,
        isa: &dyn TargetIsa,
    ) {
        match self {
            Self::None => {}
            Self::Passage => {
                let calls = ctx.compiled_code().map(|code| code.buffer.call_sites());
                let returns = calls.into_iter().flatten().map(|call| call.ret_addr);
                compiled.passed.push(CallSites {
                    function: compiled.body,
                    returns: returns.collect(),
                    on_new_stack: false,
                });
                compiled.passed.extend(entry.map(|entry| CallSites {
                    function: Part::Entry,
                    returns: entry.all.clone(),
                    on_new_stack: false,
                }));
                let resumes = entry.and_then(|entry| entry.new_stack);
                compiled.passed.extend(resumes.map(on_new_stack));
            }
            Self::Finch(written) => written.describe(compiled, ctx, entry, isa),
        }
    }
}

fn on_new_stack(returns: u32) -> CallSites<Part> {
    CallSites {
        function: Part::Adapter,
        returns: vec![returns],
        on_new_stack: true,
    }
}

impl Written<'_> {
    fn describe(
        &self,
        compiled: &mut Compiled,
        ctx: &Context,
        entry: Option<&EntryCalls>,
        isa: &dyn TargetIsa,
    ) {
        let (function, Some(sources)) = (self.function, self.sources) else {
            return;
        };
        if self.has_debug_info {
            compiled.debug = debug::describe(sources, function, ctx, &self.locations, isa);
        }
        let is_named = |function: &MirFunction| {
            sources.get(function.span.file).is_some_and(|source| {
                let files = finch_abi::traps::NAMES_PROGRAM;
                files.iter().any(|file| source.name().starts_with(file))
            })
        };
        let calls_named = function.blocks.iter().any(|block| {
            let Some(TerminatorKind::Call {
                callee: MirCallee::Direct(callee),
                ..
            }) = block.terminator.as_ref().map(|end| &end.kind)
            else {
                return false;
            };
            self.mir.functions.get(callee.index()).is_some_and(is_named)
        });
        let declared = &self.mir.declared;
        let named = NamedCalls {
            checked: &self.checked,
            all: calls_named || is_named(function) || !declared.is_empty(),
            name: declared.around(function.span).unwrap_or_default(),
        };
        let traps = &mut compiled.traps;
        traps.record(
            sources,
            function,
            compiled.body,
            ctx,
            &self.locations,
            &named,
        );
        let Some(calls) = entry else { return };
        // A walk from the library to the program also passes these entries.
        let returns = if named.all {
            &calls.all
        } else {
            calls.growth.as_slice()
        };
        traps.record_entry(sources, function, Part::Entry, returns);
        if named.all
            && let Some(returns) = calls.new_stack
        {
            traps.record_passage(&on_new_stack(returns));
        }
    }
}
