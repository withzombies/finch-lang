//! Trait methods that the compiler writes: their signatures, from the
//! requirements that the prelude declares, and the choice of a body.

use finch_diagnostics::Span;
use finch_sema::{DefId, Ty, WellKnown};

use super::LowerCtx;
use super::codec_methods::is_format;
use super::monomorphize::MirParamDef;
use crate::ir::{FuncId, LocalId, MirType, Operand, Place, TerminatorKind};

impl<'pkg> LowerCtx<'pkg> {
    /// The parameters and the result of a trait method that the compiler
    /// writes, from the requirement that the prelude declares. A method
    /// written for one type has an id of its own and the same labels.
    pub(super) fn synthesized_signature(
        &mut self,
        trait_def: DefId,
        method: DefId,
        target: &Ty,
        type_args: &[Ty],
    ) -> (Vec<MirParamDef>, MirType) {
        let declared = &self.package.prelude_requirements;
        let own = self.functions.get(&method).map(|f| &f.callable_key);
        let requirement = declared.get(&method).or_else(|| {
            declared
                .values()
                .find(|r| r.trait_def == Some(trait_def) && Some(&r.callable_key) == own)
        });
        let Some(requirement) = requirement else {
            self.emit_internal_error("no declared signature for synthesized method", Span::DUMMY);
            return (Vec::new(), MirType::Void);
        };
        // A missing type argument is reported with the body.
        let missing = std::iter::repeat(&Ty::Void);
        let subst = requirement
            .generics
            .iter()
            .zip(type_args.iter().chain(missing))
            .map(|(&id, ty)| (id, ty.clone()))
            .collect();
        let mut params = Vec::new();
        if !requirement.is_static {
            params.push((Some("self".into()), self.lower_ty(target), Span::DUMMY));
        }
        for (name, ty) in &requirement.params {
            let ty = self.resolve_ty(ty, &subst, Some(target));
            params.push((Some(name.clone()), self.lower_ty(&ty), Span::DUMMY));
        }
        let result = self.resolve_ty(&requirement.result, &subst, Some(target));
        (params, self.lower_ty(&result))
    }

    /// Generates MIR body for compiler-synthesized `: Equatable`, `: Hashable`, `: Debug`, `: Encode`, `: Decode`,
    /// and the methods of the runtime's own encoder and decoder.
    pub(super) fn lower_synthesized_trait_method(
        &mut self,
        func_id: FuncId,
        trait_def: DefId,
        target_ty: Ty,
        method_def: DefId,
        type_args: Vec<Ty>,
    ) {
        if let Some(codec @ (WellKnown::Encode | WellKnown::Decode)) =
            WellKnown::from_def_id(trait_def)
            && method_def != WellKnown::DecodeVisitFieldsMethod.def_id()
            && matches!(target_ty, Ty::Struct { .. } | Ty::Enum { .. })
            && let [format] = type_args.as_slice()
        {
            return self.lower_record_codec(func_id, codec, target_ty, method_def, format);
        }
        let mut b = self.take_builder(func_id);
        let span = b.func().span;
        b.func_mut().is_cancellable = true;

        match WellKnown::from_def_id(trait_def) {
            Some(WellKnown::Equatable) => {
                self.compare_values(
                    &mut b,
                    Place::local(LocalId::new(1)),
                    Place::local(LocalId::new(2)),
                    &target_ty,
                    None,
                    LocalId::RETURN_PLACE,
                    span,
                );
                b.ret(span);
            }
            Some(WellKnown::Hashable) => {
                self.emit_synth_hashable(&mut b, &target_ty, span);
            }
            Some(WellKnown::Debug) if matches!(target_ty, Ty::Struct { .. } | Ty::Enum { .. }) => {
                self.emit_synth_debug(&mut b, &target_ty, span);
            }
            Some(WellKnown::Display) if target_ty.is_prelude_error() => {
                self.emit_error_description(&mut b, &target_ty, span);
            }
            Some(WellKnown::Debug) if target_ty.is_range() => {
                self.emit_range_debug(&mut b, &target_ty, span);
            }
            Some(kind @ (WellKnown::Debug | WellKnown::Display)) => {
                let receiver = Operand::copy_local(LocalId::new(1));
                let rendered = if kind == WellKnown::Debug {
                    self.emit_debug_with_cancel(&mut b, receiver, &target_ty, None, span)
                } else {
                    self.emit_to_string_with_cancel(&mut b, receiver, &target_ty, None, span)
                };
                b.return_value(Operand::move_local(rendered), span);
            }
            // Only a synthesized `decode` comes with a list of its fields.
            Some(WellKnown::Decode)
                if method_def == WellKnown::DecodeVisitFieldsMethod.def_id() =>
            {
                self.emit_codec_default(&mut b, &target_ty, method_def, &type_args, span);
            }
            Some(codec @ (WellKnown::Encode | WellKnown::Decode)) => match type_args.as_slice() {
                [format] if codec == WellKnown::Encode => {
                    self.emit_synth_encode(&mut b, &target_ty, format, span);
                }
                [format] => self.emit_synth_decode(&mut b, &target_ty, format, span),
                _ => self.emit_internal_error("missing format for synthesized codec", span),
            },
            // Only the compiler's opaque handles may enter the runtime codec
            // functions. A Finch type can inherit a prelude default.
            Some(format) if is_format(format) => {
                if target_ty == Ty::Never {
                    // No list and no record of this type exists.
                    b.terminate(TerminatorKind::Unreachable, span);
                } else if target_ty.is_well_known(format) {
                    self.emit_runtime_codec_method(&mut b, method_def, &type_args, span);
                } else {
                    self.emit_codec_default(&mut b, &target_ty, method_def, &type_args, span);
                }
            }
            _ => {
                b.return_value(Operand::const_void(), span);
            }
        }

        self.module.functions[func_id.index()] = b.finish();
    }

    /// The derived `encode`, `decode` or list of fields of a struct or enum.
    fn lower_record_codec(
        &mut self,
        func_id: FuncId,
        codec: WellKnown,
        target: Ty,
        method: DefId,
        format: &Ty,
    ) {
        let subst = self.build_owner_subst(&target);
        let (ok, err) = if codec == WellKnown::Encode {
            (Ty::Void, WellKnown::EncodeError)
        } else {
            (target.clone(), WellKnown::DecodeError)
        };
        let visits = self.lists_fields(method);
        let ret = if visits {
            Ty::Bool
        } else {
            Ty::result(ok, Ty::well_known_enum(err, vec![]))
        };
        self.define_with(func_id, true, subst, Some(target.clone()), ret, |f| {
            let span = f.b.func().span;
            if visits {
                f.visit_fields(&target, format, span);
            } else if codec == WellKnown::Encode {
                f.encode_record(&target, format, span);
            } else {
                f.decode_record(&target, format, span);
            }
            None
        });
    }
}
