//! Imports of functions that the object does not define: the runtime
//! functions with the signatures that `finch-abi` records, and foreign
//! functions with a signature inferred from the call.

use std::collections::HashSet;

use cranelift_codegen::ir::{AbiParam, Signature, types};
use cranelift_module::{FuncId as ClifFuncId, Linkage, Module};
use finch_abi::symbols;
use finch_mir::{MirCallee, MirFunction, MirType, Operand, TerminatorKind};

use super::{ModuleCodegen, rust_bridge};
use crate::abi::{EntryMode, known_runtime_signature};
use crate::error::CodegenError;
use crate::isa::default_call_conv;
use crate::layout::{PTR_CLIF_TYPE, StorageRepr};

impl ModuleCodegen<'_> {
    pub(super) fn declare_referenced_externs(
        &mut self,
        entry_mode: EntryMode,
    ) -> Result<(), CodegenError> {
        if entry_mode == EntryMode::RuntimeMain && self.resolve_entry_func().is_some() {
            let _ = self.ensure_known_runtime_import(symbols::RT_RUNTIME_MAIN)?;
        }

        // Function bodies import most runtime functions when they first call
        // them. The calls that MIR spells out are checked here.
        // Only explicit Runtime calls populate this set. A previous Foreign
        // or trusted Builtin import must never authorize a raw runtime name.
        let mut runtime_calls = HashSet::new();
        for mir_fn in &self.mir.functions {
            for block in &mir_fn.blocks {
                if let Some(term) = &block.terminator
                    && let TerminatorKind::Call {
                        callee,
                        args,
                        dest,
                        err,
                        cancel,
                        ..
                    } = &term.kind
                {
                    match callee {
                        MirCallee::Builtin(id) => {
                            let decl = id.declaration();
                            if !decl.targets.contains(&self.target)
                                || args.len() != decl.params.len()
                            {
                                return Err(CodegenError::Module(format!(
                                    "incompatible builtin declaration for `{}`",
                                    decl.symbol
                                )));
                            }
                            if decl.lowering == finch_abi::builtins::Lowering::Runtime {
                                self.ensure_known_runtime_import(decl.symbol)?;
                            }
                        }
                        MirCallee::Runtime(name) | MirCallee::Foreign(name) => {
                            let runtime = matches!(callee, MirCallee::Runtime(_));
                            if runtime && !runtime_calls.insert(name.as_str()) {
                                continue;
                            }
                            if finch_abi::builtins::lookup_symbol(name).is_some() {
                                return Err(CodegenError::Module(format!(
                                    "private builtin {name} requires a trusted declaration"
                                )));
                            }
                            if !runtime && let Some(abi) = self.mir.rust_functions.get(name) {
                                rust_bridge::declare(self, name, abi)?;
                                continue;
                            }
                            if runtime && finch_abi::is_inline(name) {
                                // Terminator lowering expands the operation
                                // into calls of other functions.
                                continue;
                            }
                            let sig =
                                match known_runtime_signature(name, default_call_conv(self.target))
                                {
                                    Some(sig) => sig,
                                    // The two channel functions and a foreign
                                    // function take their signature from the call.
                                    None if runtime
                                        && finch_abi::lookup_runtime_symbol(name).is_none() =>
                                    {
                                        return Err(CodegenError::Module(format!(
                                            "unknown runtime operation {name}"
                                        )));
                                    }
                                    None => self.infer_extern_signature(
                                        mir_fn,
                                        args,
                                        dest.as_ref(),
                                        err.is_some() || cancel.is_some(),
                                    ),
                                };
                            self.declare_import(name, &sig)?;
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(())
    }

    /// Ensures a known `finch-rt` symbol is declared as an `Import` in the object module.
    pub fn ensure_known_runtime_import(&mut self, name: &str) -> Result<ClifFuncId, CodegenError> {
        if let Some(id) = self.extern_funcs.get(name) {
            return Ok(*id);
        }
        let call_conv = default_call_conv(self.target);
        let sig = known_runtime_signature(name, call_conv).ok_or_else(|| {
            CodegenError::Module(format!("unknown built-in runtime symbol `{name}`"))
        })?;
        self.declare_import(name, &sig)
    }

    /// Reuse an existing declaration only when the inferred ABI agrees.
    /// Let Cranelift diagnose incompatible declarations as usual.
    pub(super) fn declare_import(
        &mut self,
        name: &str,
        sig: &Signature,
    ) -> Result<ClifFuncId, CodegenError> {
        if let Some(&id) = self.extern_funcs.get(name)
            && &self
                .object_module
                .declarations()
                .get_function_decl(id)
                .signature
                == sig
        {
            return Ok(id);
        }
        let id = self
            .object_module
            .declare_function(name, Linkage::Import, sig)?;
        let old = self.extern_funcs.insert(name.to_owned(), id);
        if finch_abi::traps::names_caller(name) {
            if let Some(old_id) = old {
                self.checked_trap_funcs
                    .retain(|&existing| existing != old_id);
            }
            if !self.checked_trap_funcs.contains(&id) {
                self.checked_trap_funcs.push(id);
            }
        }
        Ok(id)
    }

    /// Infer a signature from the MIR call site when there is no fixed ABI.
    fn infer_extern_signature(
        &mut self,
        mir_fn: &MirFunction,
        args: &[Operand],
        dest: Option<&finch_mir::Place>,
        has_status_edges: bool,
    ) -> Signature {
        let mut sig = Signature::new(default_call_conv(self.target));
        let result = dest.and_then(|place| self.mir.place_ty(mir_fn, place));
        let result = result.map(|ty| self.layouts.type_layout(self.mir, &ty).repr);
        match result {
            // The caller passes the address of an aggregate result first.
            Some(StorageRepr::Memory { .. }) => sig.params.push(AbiParam::new(PTR_CLIF_TYPE)),
            Some(StorageRepr::Scalar(ty)) => sig.returns.push(AbiParam::new(ty)),
            Some(StorageRepr::ZeroSized) | None if has_status_edges => {
                sig.returns.push(AbiParam::new(types::I8));
            }
            Some(StorageRepr::ZeroSized) | None => {}
        }
        for arg in args {
            let ty = self.operand_ty(mir_fn, arg);
            let slot = self.layouts.type_layout(self.mir, &ty).parameter();
            let signed = matches!(ty, MirType::Int { signed: true, .. });
            sig.params
                .extend(slot.map(|slot| crate::abi::c_parameter(slot, signed)));
        }
        sig
    }
}

#[cfg(test)]
mod tests {
    use finch_abi::symbols;
    use finch_mir::{MirBuilder, MirCallee, MirModule, MirType, Operand, Span};

    /// Codegen expands an inline operation into calls of other functions, so
    /// the object names those and never the operation. A join was once
    /// imported under its own name as well, which a runtime had to export.
    #[test]
    fn an_inline_operation_is_expanded_and_never_imported() {
        let mut mir = MirModule::new("join");
        let mut main = MirBuilder::new_function(
            mir.next_func_id(),
            "finch_main",
            vec![],
            MirType::Void,
            Span::DUMMY,
        );
        main.func_mut().is_cancellable = false;
        let next = main.new_block();
        main.call(
            MirCallee::runtime(symbols::RT_TASK_JOIN),
            vec![Operand::const_i64(0)],
            None,
            next,
            None,
            None,
            false,
            Span::DUMMY,
        );
        main.switch_to_block(next);
        main.ret(Span::DUMMY);
        mir.entry_fn = Some(mir.add_function(main.finish()));

        let object = match crate::CodegenOptions::host()
            .and_then(|options| crate::compile_module(&mir, &options))
        {
            Ok(object) => object.object_bytes,
            Err(error) => panic!("{error}"),
        };
        let names = |name: &str| {
            object
                .windows(name.len())
                .any(|bytes| bytes == name.as_bytes())
        };
        assert!(symbols::is_inline(symbols::RT_TASK_JOIN));
        assert!(!names(symbols::RT_TASK_JOIN));
        assert!(names(symbols::RT_PAR_CLAIM));
        assert!(names(symbols::RT_PAR_JOIN_OWNED));
    }
}
