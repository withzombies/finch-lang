//! Typed runtime declarations visible inside trusted standard library modules.

use super::{
    CallableKey, DefKind, ExitEffectSummary, ExitViolationKind, ExitViolationReason, FuncKind,
    FuncSig, HirGenericParam, IntKind, MaxInvocations, ModuleId, Owner, PackageId, ParamSig,
    ParamSummary, SemaContext, Span, TupleFieldTy, Ty, Vis, WellKnown, arg, signature,
};

impl SemaContext {
    /// The trusted io module defines the public surface in Finch. Only its
    /// own source can see the primitive operations and the raw endpoint pair.
    pub(super) fn seed_udp_operations(&mut self, module: ModuleId) {
        use WellKnown::{
            UdpBind, UdpClose, UdpConnect, UdpLocal, UdpPeer, UdpReceive, UdpSend, UdpSendTo,
            UdpSocket,
        };
        self.seed_opaque(UdpSocket, module, "UdpSocket", 0, true, vec![], true);
        let socket = || Ty::well_known_opaque(UdpSocket, vec![]);
        let receiver = || arg("socket", socket());
        let bytes = || Ty::array(Ty::u8());
        let data = || arg("bytes", bytes());
        let endpoint = || arg("endpoint", Ty::String);
        let packet = Ty::Tuple(vec![
            TupleFieldTy {
                label: None,
                ty: bytes(),
            },
            TupleFieldTy {
                label: None,
                ty: Ty::String,
            },
        ]);
        for (id, name, params, ok) in [
            (UdpBind, "rt_finch_udp_bind", vec![endpoint()], socket()),
            (
                UdpConnect,
                "rt_finch_udp_connect",
                vec![endpoint()],
                socket(),
            ),
            (UdpLocal, "rt_finch_udp_local", vec![receiver()], Ty::String),
            (UdpPeer, "rt_finch_udp_peer", vec![receiver()], Ty::String),
            (
                UdpSend,
                "rt_finch_udp_send",
                vec![receiver(), data()],
                Ty::Void,
            ),
            (
                UdpSendTo,
                "rt_finch_udp_send_to",
                vec![receiver(), data(), endpoint()],
                Ty::Void,
            ),
            (
                UdpReceive,
                "rt_finch_udp_receive",
                vec![receiver(), arg("limit", Ty::int())],
                packet,
            ),
        ] {
            let result = Ty::result(ok, Ty::well_known_enum(WellKnown::IOError, vec![]));
            self.register_builtin(
                Owner::Private(module),
                signature(id, name, params, result).effects(ExitEffectSummary {
                    can_park: true,
                    reasons: vec![ExitViolationReason {
                        kind: ExitViolationKind::Parks,
                        detail: "UDP I/O is not permitted during cleanup".to_owned(),
                        call_chain: vec![name.to_owned()],
                    }],
                    ..ExitEffectSummary::default()
                }),
            );
        }
        self.register_builtin(
            Owner::Private(module),
            signature(UdpClose, "rt_finch_udp_close", vec![receiver()], Ty::Void).exit_safe(),
        );
    }

    /// A scoped task key has exactly one payload type. The trusted tasks
    /// implementation never exposes these key-based operations to callers.
    pub(super) fn seed_scoped_slots(&mut self, module: ModuleId) {
        for (wk, name) in [
            (WellKnown::TaskScopedBind, "bindScopedValue"),
            (WellKnown::TaskScopedRead, "readScopedValue"),
        ] {
            let id = self.alloc_type_param();
            let value = Ty::Param {
                id,
                name: "T".into(),
            };
            self.register_builtin(
                Owner::Private(module),
                signature(
                    wk,
                    name,
                    vec![arg("key", Ty::int()), arg("value", value.clone())],
                    if wk == WellKnown::TaskScopedRead {
                        value
                    } else {
                        Ty::int()
                    },
                )
                .generic(vec![HirGenericParam {
                    id,
                    name: "T".into(),
                    bounds: vec![WellKnown::Send.def_id()],
                }]),
            );
        }
    }

    /// Expose the scoped factory only to the verified iterator library.
    /// Both callbacks use normal closure ABI and their precise generic types.
    pub(super) fn seed_pull_stream_factory(&mut self, module: ModuleId) {
        let (c, cursor) = self.type_parameter("C", vec![WellKnown::Cursor.def_id()]);
        let (t, item) = self.type_parameter("T", vec![]);

        let scope = Ty::well_known_opaque(WellKnown::Scope, vec![]);
        let wk = WellKnown::StreamFromPull;
        self.register_builtin(
            Owner::Private(module),
            signature(
                wk,
                "makePullStream",
                vec![
                    arg("open", Ty::func(vec![scope], cursor.clone())).usage(ParamSummary {
                        escapes: true,
                        max_invocations: MaxInvocations::Many,
                        ..ParamSummary::default()
                    }),
                    arg("next", Ty::func(vec![cursor], Ty::optional(item.clone()))).usage(
                        ParamSummary {
                            escapes: true,
                            max_invocations: MaxInvocations::Many,
                            ..ParamSummary::default()
                        },
                    ),
                ],
                Ty::well_known_opaque(WellKnown::Stream, vec![item]),
            )
            .generic(vec![c, t]),
        );
    }

    fn seed_private_runtime_intrinsic(
        &mut self,
        module_id: ModuleId,
        package_id: PackageId,
        decl: &finch_abi::builtins::Builtin,
    ) {
        use finch_abi::builtins::Effects;
        let def_id = self.def_gen.next_id();
        let name = decl.symbol;
        let params = decl.params;
        let ret_ty = runtime_type(&decl.result);
        let key = CallableKey::new(
            name,
            params.iter().map(|p| p.label.map(str::to_owned)).collect(),
        );
        self.runtime_builtins.insert(def_id, decl.id);
        self.register_def(
            def_id,
            module_id,
            package_id,
            name,
            Vis::Private,
            DefKind::FreeFunc,
            Span::DUMMY,
        );
        let cb_summaries = vec![ParamSummary::default(); params.len()];
        let param_sigs: Vec<ParamSig> = params
            .iter()
            .enumerate()
            .map(|(index, param)| ParamSig {
                ext_label: param.label.map(str::to_owned),
                int_name: param
                    .label
                    .map_or_else(|| format!("arg{index}"), str::to_owned),
                ty: runtime_type(&param.ty),
                is_sending: false,
                is_variadic: false,
                default_expr: None,
                default_const: None,
                span: Span::DUMMY,
            })
            .collect();
        self.funcs.insert(
            def_id,
            FuncSig {
                def_id,
                module_id,
                package_id,
                kind: FuncKind::Free,
                name: name.to_string(),
                callable_key: key.clone(),
                vis: Vis::Private,
                is_test: false,
                is_static: false,
                owner_def: None,
                owner_ty: None,
                trait_def: None,
                impl_id: None,
                generics: vec![],
                where_predicates: vec![],
                params: param_sigs,
                ret_ty,
                ret_sending: false,
                has_body: false,
                is_external_ffi: false,
                ffi_c_symbol: None,
                ffi_is_blocking: false,
                span: Span::DUMMY,
            },
        );
        self.callback_summaries.insert(def_id, cb_summaries);
        let mut summary = ExitEffectSummary::default();
        match decl.effects {
            Effects::Pure | Effects::Cleanup => summary.audited_safe = true,
            Effects::Suspend => {
                summary.can_park = true;
                summary.reasons.push(ExitViolationReason {
                    kind: ExitViolationKind::Parks,
                    detail: format!("runtime operation `{name}` may suspend"),
                    call_chain: Vec::new(),
                });
            }
            Effects::Allocate | Effects::Blocking | Effects::Wait | Effects::Release => {
                let blocks = decl.effects != Effects::Allocate;
                summary.can_block = blocks;
                summary.unbounded_work = !blocks;
                summary.reasons.push(ExitViolationReason {
                    kind: if blocks {
                        ExitViolationKind::BlocksWorker
                    } else {
                        ExitViolationKind::UnboundedLoop
                    },
                    detail: if blocks {
                        format!("runtime operation `{name}` may block")
                    } else {
                        format!("runtime operation `{name}` may allocate or perform unbounded work")
                    },
                    call_chain: Vec::new(),
                });
            }
        }
        self.exit_summaries.insert(def_id, summary);
        if let Some(m) = self.modules.get_mut(&module_id) {
            m.funcs.entry(key).or_default().push(def_id);
            m.funcs_by_base
                .entry(name.to_string())
                .or_default()
                .push(def_id);
        }
    }

    pub(super) fn seed_runtime_builtins(
        &mut self,
        source_modules: &[ModuleId],
        target_mid: ModuleId,
        target_pkg: PackageId,
    ) {
        let modules: Vec<_> = source_modules
            .iter()
            .filter_map(|&id| {
                crate::module_loader::embedded_stdlib_sources(id).map(|(module, _)| module)
            })
            .collect();
        for decl in finch_abi::builtins::ALL {
            if decl.lowering == finch_abi::builtins::Lowering::Runtime
                && modules.iter().any(|module| decl.modules.contains(module))
            {
                self.seed_private_runtime_intrinsic(target_mid, target_pkg, decl);
            }
        }
    }
}

pub(super) fn runtime_type(ty: &finch_abi::builtins::Type) -> Ty {
    use finch_abi::builtins::Type;
    match ty {
        Type::Bool => Ty::Bool,
        Type::Int => Ty::int(),
        Type::UInt => Ty::Int(IntKind::UInt),
        Type::Float64 => Ty::Float64,
        Type::Bytes | Type::ExclusiveBytes => Ty::array(Ty::Int(IntKind::UInt8)),
        Type::Utf16Units => Ty::array(Ty::Int(IntKind::UInt16)),
        Type::Utf32Units => Ty::array(Ty::Int(IntKind::UInt32)),
        Type::Scalars => Ty::array(Ty::well_known_opaque(WellKnown::UnicodeScalar, vec![])),
        Type::Text => Ty::String,
        Type::Optional(inner) => Ty::optional(runtime_type(inner)),
        Type::Fallible(inner) => Ty::result(runtime_type(inner), Ty::int()),
        Type::Tuple(fields) => Ty::Tuple(
            fields
                .iter()
                .map(|ty| TupleFieldTy {
                    label: None,
                    ty: runtime_type(ty),
                })
                .collect(),
        ),
    }
}
