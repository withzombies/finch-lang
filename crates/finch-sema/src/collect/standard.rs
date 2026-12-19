//! Module-qualified functions and their task and cleanup effects.

use super::{
    ConstValue, ExitEffectSummary, ExitViolationKind, ExitViolationReason, HirGenericParam,
    HirWherePredicate, IntKind, MaxInvocations, ModuleId, Owner, PackageId, ParamSummary,
    SemaContext, TupleFieldTy, Ty, WellKnown, arg, named, signature,
};

impl SemaContext {
    pub(super) fn seed_stdlib_module_functions(&mut self) {
        self.seed_task_functions();
        self.seed_lock_functions();
        self.seed_json_functions();
        for &(_, std_mid) in crate::module_loader::STDLIB_MODULES {
            self.seed_runtime_builtins(&[std_mid], std_mid, PackageId::STD);
        }
        self.seed_stream_functions();
    }

    fn seed_task_functions(&mut self) {
        // tasks.withTimeout<T, E>(milliseconds: Int, _ work: () -> Result<T, E>) -> Result<T, TimeoutError<E>>
        let (t1, t1_ty) = self.type_parameter("T", vec![]);
        let (e1, e1_ty) = self.type_parameter("E", vec![]);

        self.register_builtin(
            Owner::Free(ModuleId::STD_TASKS),
            signature(
                WellKnown::TasksWithTimeout,
                "withTimeout",
                vec![
                    named("milliseconds", Ty::int()),
                    arg(
                        "work",
                        Ty::func(vec![], Ty::result(t1_ty.clone(), e1_ty.clone())),
                    )
                    .at_most_once(),
                ],
                Ty::result(
                    t1_ty,
                    Ty::well_known_enum(WellKnown::TimeoutError, vec![e1_ty]),
                ),
            )
            .generic(vec![t1, e1])
            .effects(ExitEffectSummary {
                can_park: true,
                can_spawn: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::Parks,
                    detail: "`tasks.withTimeout` waits on a timer".to_string(),
                    call_chain: vec!["tasks.withTimeout".to_string()],
                }],
                ..ExitEffectSummary::default()
            }),
        );

        // tasks.withCancellation<T, E>(_ stop: Cancellation, _ body: () -> Result<T, E>) -> Result<T, CancellationError<E>>
        let (ct, ct_ty) = self.type_parameter("T", vec![]);
        let (ce, ce_ty) = self.type_parameter("E", vec![]);

        self.register_builtin(
            Owner::Free(ModuleId::STD_TASKS),
            signature(
                WellKnown::TasksWithCancellation,
                "withCancellation",
                vec![
                    arg(
                        "stop",
                        Ty::well_known_opaque(WellKnown::Cancellation, vec![]),
                    ),
                    arg(
                        "body",
                        Ty::func(vec![], Ty::result(ct_ty.clone(), ce_ty.clone())),
                    )
                    .at_most_once(),
                ],
                Ty::result(
                    ct_ty,
                    Ty::well_known_enum(WellKnown::CancellationError, vec![ce_ty]),
                ),
            )
            .generic(vec![ct, ce]),
        );

        // tasks.parRace<T: Send>(_ first: () -> T, _ second: () -> T) -> T
        let (pr_t, pr_ty) = self.type_parameter("T", vec![WellKnown::Send.def_id()]);

        self.register_builtin(
            Owner::Free(ModuleId::STD_TASKS),
            signature(
                WellKnown::TasksParRace,
                "parRace",
                vec![
                    arg("first", Ty::func(vec![], pr_ty.clone())).usage(ParamSummary {
                        escapes: true,
                        crosses_task: true,
                        max_invocations: MaxInvocations::ZeroOrOne,
                        trace: vec!["`tasks.parRace` runs competitor on a child task".to_string()],
                        ..ParamSummary::default()
                    }),
                    arg("second", Ty::func(vec![], pr_ty.clone())).usage(ParamSummary {
                        escapes: true,
                        crosses_task: true,
                        max_invocations: MaxInvocations::ZeroOrOne,
                        trace: vec!["`tasks.parRace` runs competitor on a child task".to_string()],
                        ..ParamSummary::default()
                    }),
                ],
                pr_ty,
            )
            .generic(vec![pr_t])
            .effects(ExitEffectSummary {
                can_park: true,
                can_spawn: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::SpawnsChild,
                    detail: "`tasks.parRace` spawns competing child tasks".to_string(),
                    call_chain: vec!["tasks.parRace".to_string()],
                }],
                ..ExitEffectSummary::default()
            }),
        );

        // tasks.sleep(milliseconds: Int) -> Void
        self.register_builtin(
            Owner::Free(ModuleId::STD_TASKS),
            signature(
                WellKnown::TasksSleep,
                "sleep",
                vec![named("milliseconds", Ty::int())],
                Ty::Void,
            )
            .effects(ExitEffectSummary {
                can_park: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::Parks,
                    detail: "`tasks.sleep` suspends the task".to_string(),
                    call_chain: vec!["tasks.sleep".to_string()],
                }],
                ..ExitEffectSummary::default()
            }),
        );

        // tasks.yieldNow() -> Void
        self.register_builtin(
            Owner::Free(ModuleId::STD_TASKS),
            signature(WellKnown::TasksYieldNow, "yieldNow", vec![], Ty::Void).effects(
                ExitEffectSummary {
                    can_park: true,
                    reasons: vec![ExitViolationReason {
                        kind: ExitViolationKind::Parks,
                        detail: "`tasks.yieldNow` yields the current task".to_string(),
                        call_chain: vec!["tasks.yieldNow".to_string()],
                    }],
                    ..ExitEffectSummary::default()
                },
            ),
        );

        // tasks.withPool<R>(limit: Int, _ body: () -> R) -> R
        // Runs `body` synchronously on the calling task (local task, NOT cross-task).
        let (wpl_r, wpl_r_ty) = self.type_parameter("R", vec![]);

        let with_pool_exit = ExitEffectSummary {
            can_spawn: true,
            reasons: vec![ExitViolationReason {
                kind: ExitViolationKind::SpawnsChild,
                detail: "`tasks.withPool` configures a concurrent worker pool scope".to_string(),
                call_chain: vec!["tasks.withPool".to_string()],
            }],
            ..ExitEffectSummary::default()
        };
        self.register_builtin(
            Owner::Free(ModuleId::STD_TASKS),
            signature(
                WellKnown::TasksWithPoolLimit,
                "withPool",
                vec![
                    named("limit", Ty::int()),
                    arg("body", Ty::func(vec![], wpl_r_ty.clone())).at_most_once(),
                ],
                wpl_r_ty,
            )
            .generic(vec![wpl_r])
            .effects(with_pool_exit.clone()),
        );

        // tasks.withPool<R>(_ pool: Pool, _ body: () -> R) -> R
        let (wph_r, wph_r_ty) = self.type_parameter("R", vec![]);

        self.register_builtin(
            Owner::Free(ModuleId::STD_TASKS),
            signature(
                WellKnown::TasksWithPoolHandle,
                "withPool",
                vec![
                    arg("pool", Ty::well_known_opaque(WellKnown::Pool, vec![])),
                    arg("body", Ty::func(vec![], wph_r_ty.clone())).at_most_once(),
                ],
                wph_r_ty,
            )
            .generic(vec![wph_r])
            .effects(with_pool_exit),
        );
    }

    fn seed_lock_functions(&mut self) {
        // sync.withLocks (2..=10 mutexes, `guide/src/actors-locks-and-cleanup.md#deadlock-free-multi-locking-with-syncwithlocks`)
        let lock_wks = [
            (2usize, WellKnown::SyncWithLocks2),
            (3, WellKnown::SyncWithLocks3),
            (4, WellKnown::SyncWithLocks4),
            (5, WellKnown::SyncWithLocks5),
            (6, WellKnown::SyncWithLocks6),
            (7, WellKnown::SyncWithLocks7),
            (8, WellKnown::SyncWithLocks8),
            (9, WellKnown::SyncWithLocks9),
            (10, WellKnown::SyncWithLocks10),
        ];
        let param_letters = ["A", "B", "C", "D", "E", "F", "G", "H", "I", "J"];
        let arg_names = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"];
        for (arity, wk) in lock_wks {
            let mut generics = Vec::with_capacity(arity + 1);
            let mut val_tys = Vec::with_capacity(arity);
            let mut params = Vec::with_capacity(arity + 1);
            for i in 0..arity {
                let tp = self.alloc_type_param();
                let name = param_letters[i];
                generics.push(HirGenericParam {
                    id: tp,
                    name: name.to_string(),
                    bounds: vec![WellKnown::Send.def_id()],
                });
                let pty = Ty::Param {
                    id: tp,
                    name: name.to_string(),
                };
                params.push(arg(
                    arg_names[i],
                    Ty::well_known_opaque(WellKnown::Mutex, vec![pty.clone()]),
                ));
                val_tys.push(pty);
            }
            let (tp_r, r_ty) = self.type_parameter("R", vec![]);

            generics.push(tp_r);
            let repl_tuple = Ty::Tuple(
                val_tys
                    .iter()
                    .map(|t| TupleFieldTy {
                        label: None,
                        ty: t.clone(),
                    })
                    .collect(),
            );
            let work_ret = Ty::Tuple(vec![
                TupleFieldTy {
                    label: None,
                    ty: repl_tuple,
                },
                TupleFieldTy {
                    label: None,
                    ty: r_ty.clone(),
                },
            ]);
            params.push(arg("work", Ty::func(val_tys, work_ret)).at_most_once());
            self.register_builtin(
                Owner::Free(ModuleId::STD_SYNC),
                signature(wk, "withLocks", params, r_ty)
                    .generic(generics)
                    .effects(ExitEffectSummary {
                        can_park: true,
                        reasons: vec![ExitViolationReason {
                            kind: ExitViolationKind::Parks,
                            detail: "`sync.withLocks` can park acquiring mutexes".to_string(),
                            call_chain: vec!["sync.withLocks".to_string()],
                        }],
                        ..ExitEffectSummary::default()
                    }),
            );
        }
    }

    fn seed_json_functions(&mut self) {
        // Json.encode<T: Encode>(_ value: T) -> Result<String, JsonError>
        let (jt, jt_ty) = self.type_parameter("T", vec![WellKnown::Encode.def_id()]);
        self.register_builtin(
            Owner::Free(ModuleId::STD_JSON),
            signature(
                WellKnown::JsonEncode,
                "encode",
                vec![arg("value", jt_ty)],
                Ty::result(
                    Ty::String,
                    Ty::well_known_enum(WellKnown::JsonError, vec![]),
                ),
            )
            .generic(vec![jt]),
        );
        // Both forms use the same Decode witness. Only the final check for
        // unread record fields depends on the optional call-site policy.
        for (id, params) in [
            (WellKnown::JsonDecode, vec![arg("text", Ty::String)]),
            (
                WellKnown::JsonDecodeIgnoringUnknownKeys,
                vec![
                    arg("text", Ty::String),
                    named("ignoringUnknownKeys", Ty::Bool),
                ],
            ),
        ] {
            let (param, ty) = self.type_parameter("T", vec![WellKnown::Decode.def_id()]);
            self.register_builtin(
                Owner::Free(ModuleId::STD_JSON),
                signature(
                    id,
                    "decode",
                    params,
                    Ty::result(ty, Ty::well_known_enum(WellKnown::JsonError, vec![])),
                )
                .generic(vec![param]),
            );
        }
        // Json.decodeInt(_ text: String) -> Result<Int, JsonError>
        self.register_builtin(
            Owner::Free(ModuleId::STD_JSON),
            signature(
                WellKnown::JsonDecodeInt,
                "decodeInt",
                vec![arg("text", Ty::String)],
                Ty::result(Ty::int(), Ty::well_known_enum(WellKnown::JsonError, vec![])),
            ),
        );
        // json.quote(_ text: String) -> String
        self.register_builtin(
            Owner::Free(ModuleId::STD_JSON),
            signature(
                WellKnown::JsonQuote,
                "quote",
                vec![arg("text", Ty::String)],
                Ty::String,
            ),
        );
    }

    fn seed_stream_functions(&mut self) {
        let iter_item_proj = |base: Ty| Ty::AssocProj {
            base: Box::new(Ty::AssocProj {
                base: Box::new(base),
                trait_def: WellKnown::Iterable.def_id(),
                assoc_name: "Iter".to_string(),
            }),
            trait_def: WellKnown::Cursor.def_id(),
            assoc_name: "Item".to_string(),
        };

        // streams.merge<A: Iterable & Send, B: Iterable & Send>(_ a: A, _ b: B) -> Stream<A.Iter.Item>
        // where A.Iter.Item == B.Iter.Item, A.Iter.Item: Send
        let (sa, sa_ty) = self.type_parameter(
            "A",
            vec![WellKnown::Iterable.def_id(), WellKnown::Send.def_id()],
        );
        let (sb, sb_ty) = self.type_parameter(
            "B",
            vec![WellKnown::Iterable.def_id(), WellKnown::Send.def_id()],
        );

        let a_item = iter_item_proj(sa_ty.clone());
        let b_item = iter_item_proj(sb_ty.clone());
        self.register_builtin(
            Owner::Free(ModuleId::STD_STREAMS),
            signature(
                WellKnown::StreamsMerge,
                "merge",
                vec![arg("first", sa_ty), arg("second", sb_ty)],
                Ty::well_known_opaque(WellKnown::Stream, vec![a_item.clone()]),
            )
            .generic(vec![sa, sb])
            .effects(ExitEffectSummary {
                can_spawn: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::SpawnsChild,
                    detail: "`streams.merge` starts producer tasks".to_string(),
                    call_chain: vec!["streams.merge".to_string()],
                }],
                ..ExitEffectSummary::default()
            }),
        );
        if let Some(sig) = self.funcs.get_mut(&WellKnown::StreamsMerge.def_id()) {
            sig.where_predicates = vec![
                HirWherePredicate::Equal {
                    lhs: a_item.clone(),
                    rhs: b_item,
                },
                HirWherePredicate::Bound {
                    ty: a_item,
                    trait_def: WellKnown::Send.def_id(),
                },
            ];
        }

        // streams.merge<S: Iterable & Send>(_ sources: [S]) -> Stream<S.Iter.Item> where S.Iter.Item: Send
        let (sm, sm_ty) = self.type_parameter(
            "S",
            vec![WellKnown::Iterable.def_id(), WellKnown::Send.def_id()],
        );

        let sm_item = iter_item_proj(sm_ty.clone());
        self.register_builtin(
            Owner::Free(ModuleId::STD_STREAMS),
            signature(
                WellKnown::StreamsMergeCollection,
                "merge",
                vec![arg("sources", Ty::array(sm_ty))],
                Ty::well_known_opaque(WellKnown::Stream, vec![sm_item.clone()]),
            )
            .generic(vec![sm])
            .effects(ExitEffectSummary {
                can_spawn: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::SpawnsChild,
                    detail: "`streams.merge` starts producer tasks".to_string(),
                    call_chain: vec!["streams.merge".to_string()],
                }],
                ..ExitEffectSummary::default()
            }),
        );
        if let Some(sig) = self
            .funcs
            .get_mut(&WellKnown::StreamsMergeCollection.def_id())
        {
            sig.where_predicates = vec![HirWherePredicate::Bound {
                ty: sm_item,
                trait_def: WellKnown::Send.def_id(),
            }];
        }

        // streams.worklist<T: Send, U: Send>(seeds: [T], limit: Int = 0, maxInFlight: Int = 0, _ worker: (T, Feeder<T>) -> U) -> Stream<U>
        let zero_int = ConstValue::Int {
            kind: IntKind::Int,
            value: 0,
        };
        let wl_exit = ExitEffectSummary {
            can_spawn: true,
            reasons: vec![ExitViolationReason {
                kind: ExitViolationKind::SpawnsChild,
                detail: "`streams.worklist` spawns concurrent worker tasks".to_string(),
                call_chain: vec!["streams.worklist".to_string()],
            }],
            ..ExitEffectSummary::default()
        };
        let (wl_t, wl_t_ty) = self.type_parameter("T", vec![WellKnown::Send.def_id()]);
        let (wl_u, wl_u_ty) = self.type_parameter("U", vec![WellKnown::Send.def_id()]);

        let wl_feeder_ty = Ty::well_known_opaque(WellKnown::Feeder, vec![wl_t_ty.clone()]);
        self.register_builtin(
            Owner::Free(ModuleId::STD_STREAMS),
            signature(
                WellKnown::StreamsWorklist,
                "worklist",
                vec![
                    named("seeds", Ty::array(wl_t_ty.clone())),
                    named("limit", Ty::int()),
                    named("maxInFlight", Ty::int()),
                    arg(
                        "worker",
                        Ty::func(vec![wl_t_ty, wl_feeder_ty], wl_u_ty.clone()),
                    )
                    .usage(ParamSummary {
                        escapes: true,
                        crosses_task: true,
                        max_invocations: MaxInvocations::Many,
                        trace: vec![
                            "`streams.worklist` runs worker concurrently across worker tasks"
                                .to_string(),
                        ],
                        ..ParamSummary::default()
                    }),
                ],
                Ty::well_known_opaque(WellKnown::Stream, vec![wl_u_ty]),
            )
            .generic(vec![wl_t, wl_u])
            .effects(wl_exit.clone()),
        );
        if let Some(sig) = self.funcs.get_mut(&WellKnown::StreamsWorklist.def_id()) {
            sig.params[1].default_const = Some(zero_int.clone());
            sig.params[2].default_const = Some(zero_int.clone());
        }

        // streams.worklist<T: Send, K: Hashable & Send, U: Send>(seeds: [T], dedupBy: (T) -> K, limit: Int = 0, maxInFlight: Int = 0, _ worker: (T, Feeder<T>) -> U) -> Stream<U>
        let (wld_t, wld_t_ty) = self.type_parameter("T", vec![WellKnown::Send.def_id()]);
        let (wld_k, wld_k_ty) = self.type_parameter(
            "K",
            vec![WellKnown::Hashable.def_id(), WellKnown::Send.def_id()],
        );
        let (wld_u, wld_u_ty) = self.type_parameter("U", vec![WellKnown::Send.def_id()]);

        let wld_feeder_ty = Ty::well_known_opaque(WellKnown::Feeder, vec![wld_t_ty.clone()]);
        self.register_builtin(
            Owner::Free(ModuleId::STD_STREAMS),
            signature(
                WellKnown::StreamsWorklistDedup,
                "worklist",
                vec![
                    named("seeds", Ty::array(wld_t_ty.clone())),
                    named("dedupBy", Ty::func(vec![wld_t_ty.clone()], wld_k_ty)).usage(
                        ParamSummary {
                            escapes: true,
                            crosses_task: true,
                            max_invocations: MaxInvocations::Many,
                            trace: vec![
                                "`streams.worklist` runs dedupBy concurrently across worker tasks"
                                    .to_string(),
                            ],
                            ..ParamSummary::default()
                        },
                    ),
                    named("limit", Ty::int()),
                    named("maxInFlight", Ty::int()),
                    arg(
                        "worker",
                        Ty::func(vec![wld_t_ty, wld_feeder_ty], wld_u_ty.clone()),
                    )
                    .usage(ParamSummary {
                        escapes: true,
                        crosses_task: true,
                        max_invocations: MaxInvocations::Many,
                        trace: vec![
                            "`streams.worklist` runs worker concurrently across worker tasks"
                                .to_string(),
                        ],
                        ..ParamSummary::default()
                    }),
                ],
                Ty::well_known_opaque(WellKnown::Stream, vec![wld_u_ty]),
            )
            .generic(vec![wld_t, wld_k, wld_u])
            .effects(wl_exit),
        );
        if let Some(sig) = self
            .funcs
            .get_mut(&WellKnown::StreamsWorklistDedup.def_id())
        {
            sig.params[2].default_const = Some(zero_int.clone());
            sig.params[3].default_const = Some(zero_int);
        }

        // streams.chain<A: Iterable, B: Iterable>(_ a: A, _ b: B) -> Stream<A.Iter.Item>
        // where A.Iter.Item == B.Iter.Item
        let (ca, ca_ty) = self.type_parameter("A", vec![WellKnown::Iterable.def_id()]);
        let (cb, cb_ty) = self.type_parameter("B", vec![WellKnown::Iterable.def_id()]);

        let ca_item = iter_item_proj(ca_ty.clone());
        let cb_item = iter_item_proj(cb_ty.clone());
        self.register_builtin(
            Owner::Free(ModuleId::STD_STREAMS),
            signature(
                WellKnown::StreamsChain,
                "chain",
                vec![arg("first", ca_ty), arg("second", cb_ty)],
                Ty::well_known_opaque(WellKnown::Stream, vec![ca_item.clone()]),
            )
            .generic(vec![ca, cb]),
        );
        if let Some(sig) = self.funcs.get_mut(&WellKnown::StreamsChain.def_id()) {
            sig.where_predicates = vec![HirWherePredicate::Equal {
                lhs: ca_item,
                rhs: cb_item,
            }];
        }

        // streams.zip<A: Iterable, B: Iterable>(_ a: A, _ b: B) -> Stream<(A.Iter.Item, B.Iter.Item)>
        let (za, za_ty) = self.type_parameter("A", vec![WellKnown::Iterable.def_id()]);
        let (zb, zb_ty) = self.type_parameter("B", vec![WellKnown::Iterable.def_id()]);

        let za_item = iter_item_proj(za_ty.clone());
        let zb_item = iter_item_proj(zb_ty.clone());
        self.register_builtin(
            Owner::Free(ModuleId::STD_STREAMS),
            signature(
                WellKnown::StreamsZip,
                "zip",
                vec![arg("first", za_ty), arg("second", zb_ty)],
                Ty::well_known_opaque(
                    WellKnown::Stream,
                    vec![Ty::Tuple(vec![
                        TupleFieldTy {
                            label: None,
                            ty: za_item,
                        },
                        TupleFieldTy {
                            label: None,
                            ty: zb_item,
                        },
                    ])],
                ),
            )
            .generic(vec![za, zb]),
        );
    }
}
