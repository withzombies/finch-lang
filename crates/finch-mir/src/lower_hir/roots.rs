//! Where lowering starts: `main`, the test harness, or the functions of a
//! library. `harness.rs` writes the entry of a test program.

use finch_diagnostics::Span;
use finch_sema::{DefId, Ty};

use super::LowerCtx;
use super::types::{RES_ERR_TAG, RES_OK_TAG};
use crate::ir::{MirCallee, MirType, Operand, Place};

impl<'pkg> LowerCtx<'pkg> {
    /// Enqueues compilation roots:
    /// - `options.test_mode == true`: discovers all `@Test` functions and emits a `finch_main` test harness.
    /// - `options.test_mode == false`: compiles `main` as `finch_main` (if present), or all concrete root-module functions for library compilation.
    pub fn lower_roots(&mut self) {
        if self.options.test_mode {
            self.lower_test_harness();
            return;
        }

        if let Some(function) = self.package.entry_point() {
            let mdef = function.def_id;
            // The native entry stub handles unit and 32/64-bit exit codes.
            // Keep all other return values inside Finch for normal cleanup.
            match &function.ret_ty {
                Ty::Void | Ty::Never => {}
                Ty::Int(kind) if kind.bits() >= 32 => {}
                Ty::Result { err, .. } => {
                    return self.lower_main_adapter(mdef, Some(err), function.span);
                }
                _ => return self.lower_main_adapter(mdef, None, function.span),
            }
            let main_fid = self.request_function_with_symbol(
                mdef,
                None,
                Vec::new(),
                Some("finch_main".to_string()),
            );
            self.module.entry_fn = Some(main_fid);
        } else {
            // Library / unit-test package without `main`: monomorphize all concrete
            // (non-generic) functions and inherent/trait methods in user modules.
            let mut root_fns: Vec<(DefId, Option<Ty>)> = Vec::new();
            for hmod in self.package.modules.values() {
                for f in &hmod.functions {
                    if f.generics.is_empty() && f.body.is_some() {
                        root_fns.push((f.def_id, None));
                    }
                }
                for imp in &hmod.impls {
                    if imp.generics.is_empty() {
                        for m in &imp.methods {
                            if m.generics.is_empty() && m.body.is_some() {
                                root_fns.push((m.def_id, Some(imp.target_ty.clone())));
                            }
                        }
                    }
                }
            }
            for (def_id, owner_ty) in root_fns {
                let _ = self.request_function(def_id, owner_ty, Vec::new());
            }
        }
    }

    /// Keep ordinary calls to `main` at their declared type. Only the process
    /// entry converts the return value into a status. In either case the ARC
    /// pass sees the owned local, including any Result payload with a Drop hook.
    fn lower_main_adapter(&mut self, def: DefId, error_ty: Option<&Ty>, span: Span) {
        let main = self.request_function(def, None, Vec::new());
        let result_ty = self.module.functions[main.index()].return_ty.clone();
        let entry = self.reserve_func("finch_main", Vec::new(), MirType::i64(), span);
        self.module.entry_fn = Some(entry);
        let mut b = self.take_builder(entry);
        b.func_mut().is_cancellable = true;
        let result = b.new_temp(result_ty, Some("result".into()), span);
        let cancelled = b.propagate_cancel_block(span);
        b.call_finch(
            MirCallee::Direct(main),
            Vec::new(),
            Some(Place::local(result)),
            Some(cancelled),
            span,
        );
        let Some(error_ty) = error_ty else {
            b.return_value(Operand::const_i64(0), span);
            self.module.functions[entry.index()] = b.finish();
            return;
        };
        let success = b.new_block();
        let failure = b.new_block();
        let tag = b.tag(result, span);
        b.switch_int(
            Operand::move_local(tag),
            vec![(i128::from(RES_OK_TAG), success)],
            failure,
            span,
        );

        b.switch_to_block(success);
        b.return_value(Operand::const_i64(0), span);

        b.switch_to_block(failure);
        let text = self.emit_report_with_cancel(
            &mut b,
            Operand::payload(result, RES_ERR_TAG),
            error_ty,
            Some(cancelled),
            span,
        );
        // A closed stderr must not change the status back to success.
        b.call_value(
            MirCallee::Builtin(finch_abi::builtins::BuiltinId::rt_term_write),
            vec![Operand::move_local(text), Operand::const_bool(true)],
            MirType::Bool,
            span,
        );
        b.return_value(Operand::const_i64(1), span);
        self.module.functions[entry.index()] = b.finish();
    }
}
