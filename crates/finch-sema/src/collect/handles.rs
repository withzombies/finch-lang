//! Methods looked up by the declaration ID of an opaque standard library type.

use super::{
    ExitEffectSummary, ExitViolationKind, ExitViolationReason, HirWherePredicate, IntKind,
    MaxInvocations, Owner, ParamSummary, SemaContext, TupleFieldTy, Ty, WellKnown, arg, named,
    signature,
};

impl SemaContext {
    pub(super) fn seed_handle_methods(&mut self) {
        self.seed_sync_methods();
        self.seed_scalar_methods();
        self.seed_stream_methods();
        self.seed_io_methods();
    }

    fn seed_sync_methods(&mut self) {
        // Scope.spawn(_ work: () -> Void)
        self.register_builtin(
            Owner::Method(WellKnown::Scope),
            signature(
                WellKnown::ScopeSpawnMethod,
                "spawn",
                vec![arg("work", Ty::func(vec![], Ty::Void)).usage(ParamSummary {
                    escapes: true,
                    crosses_task: true,
                    max_invocations: MaxInvocations::ZeroOrOne,
                    trace: vec!["`scope.spawn` runs on a child task".to_string()],
                    ..ParamSummary::default()
                })],
                Ty::Void,
            )
            .effects(ExitEffectSummary {
                can_spawn: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::SpawnsChild,
                    detail: "`scope.spawn` starts a child task".to_string(),
                    call_chain: vec!["Scope.spawn".to_string()],
                }],
                ..ExitEffectSummary::default()
            }),
        );
        // Scope.serve<State, E: Send>(_ service: Service<State>, _ makeState: () -> Result<State, E>) -> Result<Void, StartupError<E>>
        let (s_state, state_ty) = self.type_parameter("State", vec![]);
        let (s_err, err_ty) = self.type_parameter("E", vec![WellKnown::Send.def_id()]);

        self.register_builtin(
            Owner::Method(WellKnown::Scope),
            signature(
                WellKnown::ScopeServeMethod,
                "serve",
                vec![
                    arg(
                        "service",
                        Ty::well_known_opaque(WellKnown::Service, vec![state_ty.clone()]),
                    ),
                    arg(
                        "makeState",
                        Ty::func(vec![], Ty::result(state_ty, err_ty.clone())),
                    )
                    .usage(ParamSummary {
                        escapes: true,
                        crosses_task: true,
                        max_invocations: MaxInvocations::ZeroOrOne,
                        trace: vec![
                            "`scope.serve` runs the service factory on the owner task".to_string(),
                        ],
                        ..ParamSummary::default()
                    }),
                ],
                Ty::result(
                    Ty::Void,
                    Ty::well_known_enum(WellKnown::StartupError, vec![err_ty]),
                ),
            )
            .generic(vec![s_state, s_err])
            .effects(ExitEffectSummary {
                can_park: true,
                can_spawn: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::SpawnsChild,
                    detail: "`scope.serve` starts a service owner task and waits for readiness"
                        .to_string(),
                    call_chain: vec!["Scope.serve".to_string()],
                }],
                ..ExitEffectSummary::default()
            }),
        );

        // Service<State>.call<R: Send>(_ work: (State) -> R) -> Result<R, ServiceError>
        let svc_state_tp = self.opaques[&WellKnown::Service.def_id()].generics[0].id;
        let svc_state_ty = Ty::Param {
            id: svc_state_tp,
            name: "State".to_string(),
        };
        let (r_tp, r_ty) = self.type_parameter("R", vec![WellKnown::Send.def_id()]);

        self.register_builtin(
            Owner::Method(WellKnown::Service),
            signature(
                WellKnown::ServiceCallMethod,
                "call",
                vec![
                    arg("work", Ty::func(vec![svc_state_ty], r_ty.clone())).usage(ParamSummary {
                        escapes: true,
                        crosses_task: true,
                        max_invocations: MaxInvocations::ZeroOrOne,
                        trace: vec!["`Service.call` submits closure to the owner task".to_string()],
                        ..ParamSummary::default()
                    }),
                ],
                Ty::result(r_ty, Ty::well_known_enum(WellKnown::ServiceError, vec![])),
            )
            .generic(vec![r_tp])
            .effects(ExitEffectSummary {
                can_park: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::Parks,
                    detail: "`Service.call` waits for mailbox capacity and reply".to_string(),
                    call_chain: vec!["Service.call".to_string()],
                }],
                ..ExitEffectSummary::default()
            }),
        );

        // Atomic<Int> methods: read(), add(_:), fetchAdd(_:)
        self.register_builtin(
            Owner::Method(WellKnown::Atomic),
            signature(WellKnown::AtomicReadMethod, "read", vec![], Ty::int()).exit_safe(),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Atomic),
            signature(
                WellKnown::AtomicAddMethod,
                "add",
                vec![arg("delta", Ty::int())],
                Ty::int(),
            )
            .exit_safe(),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Atomic),
            signature(
                WellKnown::AtomicFetchAddMethod,
                "fetchAdd",
                vec![arg("delta", Ty::int())],
                Ty::int(),
            )
            .exit_safe(),
        );

        // Mutex<T>: read(), update(_:), withLock(_:), unlock()
        let mtx_t_tp = self.opaques[&WellKnown::Mutex.def_id()].generics[0].id;
        let mtx_t = Ty::Param {
            id: mtx_t_tp,
            name: "T".to_string(),
        };
        let mtx_park = ExitEffectSummary {
            can_park: true,
            reasons: vec![ExitViolationReason {
                kind: ExitViolationKind::Parks,
                detail: "acquiring a `Mutex` can park".to_string(),
                call_chain: vec!["Mutex.lock".to_string()],
            }],
            ..ExitEffectSummary::default()
        };
        self.register_builtin(
            Owner::Method(WellKnown::Mutex),
            signature(WellKnown::MutexReadMethod, "read", vec![], mtx_t.clone())
                .effects(mtx_park.clone()),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Mutex),
            signature(
                WellKnown::MutexUpdateMethod,
                "update",
                vec![arg("transform", Ty::func(vec![mtx_t.clone()], mtx_t.clone())).at_most_once()],
                mtx_t.clone(),
            )
            .effects(mtx_park.clone()),
        );
        let (mtx_r_tp, mtx_r) = self.type_parameter("R", vec![]);

        self.register_builtin(
            Owner::Method(WellKnown::Mutex),
            signature(
                WellKnown::MutexWithLockMethod,
                "withLock",
                vec![
                    arg(
                        "body",
                        Ty::func(
                            vec![mtx_t.clone()],
                            Ty::Tuple(vec![
                                TupleFieldTy {
                                    label: None,
                                    ty: mtx_t,
                                },
                                TupleFieldTy {
                                    label: None,
                                    ty: mtx_r.clone(),
                                },
                            ]),
                        ),
                    )
                    .at_most_once(),
                ],
                mtx_r,
            )
            .generic(vec![mtx_r_tp])
            .effects(mtx_park),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Mutex),
            signature(WellKnown::MutexUnlockMethod, "unlock", vec![], Ty::Void).effects(
                ExitEffectSummary {
                    audited_safe: true,
                    ..ExitEffectSummary::default()
                },
            ),
        );

        // Semaphore: acquire(), tryAcquire(), release(), withPermit(_:), tryWithPermit(_:)
        self.register_builtin(
            Owner::Method(WellKnown::Semaphore),
            signature(
                WellKnown::SemaphoreAcquireMethod,
                "acquire",
                vec![],
                Ty::Void,
            )
            .effects(ExitEffectSummary {
                can_park: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::Parks,
                    detail: "`Semaphore.acquire` can park waiting for a permit".to_string(),
                    call_chain: vec!["Semaphore.acquire".to_string()],
                }],
                ..ExitEffectSummary::default()
            }),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Semaphore),
            signature(
                WellKnown::SemaphoreTryAcquireMethod,
                "tryAcquire",
                vec![],
                Ty::well_known_enum(WellKnown::PermitAttempt, vec![]),
            )
            .effects(ExitEffectSummary {
                audited_safe: true,
                ..ExitEffectSummary::default()
            }),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Semaphore),
            signature(
                WellKnown::SemaphoreReleaseMethod,
                "release",
                vec![],
                Ty::Void,
            )
            .effects(ExitEffectSummary {
                audited_safe: true,
                ..ExitEffectSummary::default()
            }),
        );
        let (sem_t, sem_ty) = self.type_parameter("T", vec![]);

        self.register_builtin(
            Owner::Method(WellKnown::Semaphore),
            signature(
                WellKnown::SemaphoreWithPermitMethod,
                "withPermit",
                vec![arg("work", Ty::func(vec![], sem_ty.clone())).at_most_once()],
                sem_ty,
            )
            .generic(vec![sem_t])
            .effects(ExitEffectSummary {
                can_park: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::Parks,
                    detail: "`Semaphore.withPermit` can park acquiring a permit".to_string(),
                    call_chain: vec!["Semaphore.withPermit".to_string()],
                }],
                ..ExitEffectSummary::default()
            }),
        );
        let (sem_t2, sem_ty2) = self.type_parameter("T", vec![]);

        self.register_builtin(
            Owner::Method(WellKnown::Semaphore),
            signature(
                WellKnown::SemaphoreTryWithPermitMethod,
                "tryWithPermit",
                vec![arg("work", Ty::func(vec![], sem_ty2.clone())).at_most_once()],
                Ty::optional(sem_ty2),
            )
            .generic(vec![sem_t2]),
        );

        // Cancellation: cancel(), isCancelled() (NO `reset()` per `guide/src/green-threads.md#cancellation-boundaries-with-taskscancellation`)
        self.register_builtin(
            Owner::Method(WellKnown::Cancellation),
            signature(
                WellKnown::CancellationCancelMethod,
                "cancel",
                vec![],
                Ty::Void,
            )
            .exit_safe(),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Cancellation),
            signature(
                WellKnown::CancellationIsCancelledMethod,
                "isCancelled",
                vec![],
                Ty::Bool,
            )
            .exit_safe(),
        );
    }

    fn seed_scalar_methods(&mut self) {
        // Hasher: combine<T: Hashable>(_ value: T), finish() -> Int
        let (h_tp, h_tp_ty) = self.type_parameter("T", vec![WellKnown::Hashable.def_id()]);
        self.register_builtin(
            Owner::Method(WellKnown::Hasher),
            signature(
                WellKnown::HasherCombineMethod,
                "combine",
                vec![arg("value", h_tp_ty)],
                Ty::Void,
            )
            .generic(vec![h_tp]),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Hasher),
            signature(WellKnown::HasherFinishMethod, "finish", vec![], Ty::int()),
        );

        let scalar = Ty::well_known_opaque(WellKnown::UnicodeScalar, vec![]);
        for (view, method, element) in [
            (
                WellKnown::Utf8View,
                WellKnown::Utf8ViewToArrayMethod,
                Ty::u8(),
            ),
            (
                WellKnown::Utf16View,
                WellKnown::Utf16ViewToArrayMethod,
                Ty::Int(IntKind::UInt16),
            ),
            (
                WellKnown::Utf32View,
                WellKnown::Utf32ViewToArrayMethod,
                Ty::Int(IntKind::UInt32),
            ),
            (
                WellKnown::ScalarView,
                WellKnown::ScalarViewToArrayMethod,
                scalar.clone(),
            ),
        ] {
            self.register_builtin(
                Owner::Method(view),
                signature(method, "toArray", vec![], Ty::array(element)),
            );
        }
        self.register_builtin(
            Owner::Static(WellKnown::UnicodeScalar),
            signature(
                WellKnown::UnicodeScalarFromIntMethod,
                "fromInt",
                vec![arg("value", Ty::int())],
                Ty::optional(scalar),
            ),
        );
        self.register_builtin(
            Owner::Method(WellKnown::UnicodeScalar),
            signature(
                WellKnown::UnicodeScalarValueMethod,
                "value",
                vec![],
                Ty::int(),
            ),
        );

        // tasks.Pool: limit() -> Int
        self.register_builtin(
            Owner::Method(WellKnown::Pool),
            signature(WellKnown::PoolLimitMethod, "limit", vec![], Ty::int()).exit_safe(),
        );
    }

    fn seed_stream_methods(&mut self) {
        // streams.Feeder<T>: push(_:) -> Bool, pushAll(_:) -> Void, close() -> Void
        let fd_t_tp = self.opaques[&WellKnown::Feeder.def_id()].generics[0].id;
        let fd_t = Ty::Param {
            id: fd_t_tp,
            name: "T".to_string(),
        };
        self.register_builtin(
            Owner::Method(WellKnown::Feeder),
            signature(
                WellKnown::FeederPushMethod,
                "push",
                vec![arg("item", fd_t.clone())],
                Ty::Bool,
            ),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Feeder),
            signature(
                WellKnown::FeederPushAllMethod,
                "pushAll",
                vec![arg("items", Ty::array(fd_t))],
                Ty::Void,
            ),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Feeder),
            signature(WellKnown::FeederCloseMethod, "close", vec![], Ty::Void).exit_safe(),
        );

        // Numeric range queries never enumerate or compute a successor endpoint.
        for (owner, contains, exact_count) in [
            (
                WellKnown::Range,
                WellKnown::RangeContainsMethod,
                WellKnown::RangeExactCountMethod,
            ),
            (
                WellKnown::ClosedRange,
                WellKnown::ClosedRangeContainsMethod,
                WellKnown::ClosedRangeExactCountMethod,
            ),
        ] {
            self.register_builtin(
                Owner::Method(owner),
                signature(
                    contains,
                    "contains",
                    vec![arg("value", Ty::int())],
                    Ty::Bool,
                )
                .exit_safe(),
            );
            self.register_builtin(
                Owner::Method(owner),
                signature(exact_count, "exactCount", vec![], Ty::optional(Ty::int())).exit_safe(),
            );
        }

        // Range<T>.stream() -> Stream<T> and ClosedRange<T>.stream() -> Stream<T> (pure lazy wrappers)
        let range_t_tp = self.opaques[&WellKnown::Range.def_id()].generics[0].id;
        let range_t = Ty::Param {
            id: range_t_tp,
            name: "T".to_string(),
        };
        self.register_builtin(
            Owner::Method(WellKnown::Range),
            signature(
                WellKnown::RangeStreamMethod,
                "stream",
                vec![],
                Ty::well_known_opaque(WellKnown::Stream, vec![range_t]),
            )
            .exit_safe(),
        );
        let crange_t_tp = self.opaques[&WellKnown::ClosedRange.def_id()].generics[0].id;
        let crange_t = Ty::Param {
            id: crange_t_tp,
            name: "T".to_string(),
        };
        self.register_builtin(
            Owner::Method(WellKnown::ClosedRange),
            signature(
                WellKnown::ClosedRangeStreamMethod,
                "stream",
                vec![],
                Ty::well_known_opaque(WellKnown::Stream, vec![crange_t]),
            )
            .exit_safe(),
        );

        // Stream<T>: buffer(capacity:), latest(), map(_:), filter(_:), parMap(limit:maxInFlight:_:),
        // parMapOrdered(limit:maxInFlight:_:), parReduce(limit:identity:fold:merge:), parEach(limit:_:),
        // batched(size:flushAfterMs:), stream(), toArray()
        let str_t_tp = self.opaques[&WellKnown::Stream.def_id()].generics[0].id;
        let str_t = Ty::Param {
            id: str_t_tp,
            name: "T".to_string(),
        };
        let stream_spawn = ExitEffectSummary {
            can_spawn: true,
            reasons: vec![ExitViolationReason {
                kind: ExitViolationKind::SpawnsChild,
                detail: "concurrent stream stage spawns child tasks".to_string(),
                call_chain: vec!["Stream".to_string()],
            }],
            ..ExitEffectSummary::default()
        };
        self.register_builtin(
            Owner::Method(WellKnown::Stream),
            signature(
                WellKnown::StreamBufferMethod,
                "buffer",
                vec![named("capacity", Ty::int())],
                Ty::well_known_opaque(WellKnown::Stream, vec![str_t.clone()]),
            )
            .effects(stream_spawn.clone()),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Stream),
            signature(
                WellKnown::StreamLatestMethod,
                "latest",
                vec![],
                Ty::well_known_opaque(WellKnown::Stream, vec![str_t.clone()]),
            )
            .effects(stream_spawn.clone()),
        );
        let (sm_u, sm_u_ty) = self.type_parameter("U", vec![]);

        self.register_builtin(
            Owner::Method(WellKnown::Stream),
            signature(
                WellKnown::StreamMapMethod,
                "map",
                vec![
                    arg("transform", Ty::func(vec![str_t.clone()], sm_u_ty.clone())).usage(
                        ParamSummary {
                            escapes: true,
                            crosses_task: false,
                            max_invocations: MaxInvocations::Many,
                            ..ParamSummary::default()
                        },
                    ),
                ],
                Ty::well_known_opaque(WellKnown::Stream, vec![sm_u_ty]),
            )
            .generic(vec![sm_u]),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Stream),
            signature(
                WellKnown::StreamFilterMethod,
                "filter",
                vec![
                    arg("predicate", Ty::func(vec![str_t.clone()], Ty::Bool)).usage(ParamSummary {
                        escapes: true,
                        crosses_task: false,
                        max_invocations: MaxInvocations::Many,
                        ..ParamSummary::default()
                    }),
                ],
                Ty::well_known_opaque(WellKnown::Stream, vec![str_t.clone()]),
            ),
        );
        let (spm_u, spm_u_ty) = self.type_parameter("U", vec![WellKnown::Send.def_id()]);

        self.register_builtin(
            Owner::Method(WellKnown::Stream),
            signature(
                WellKnown::StreamParMapMethod,
                "parMap",
                vec![
                    named("limit", Ty::int()).default_int(0),
                    named("maxInFlight", Ty::int()).default_int(0),
                    arg("transform", Ty::func(vec![str_t.clone()], spm_u_ty.clone())).usage(
                        ParamSummary {
                            escapes: true,
                            crosses_task: true,
                            max_invocations: MaxInvocations::Many,
                            trace: vec![
                                "`Stream.parMap` runs transform concurrently across worker tasks"
                                    .to_string(),
                            ],
                            ..ParamSummary::default()
                        },
                    ),
                ],
                Ty::well_known_opaque(WellKnown::Stream, vec![spm_u_ty]),
            )
            .generic(vec![spm_u])
            .effects(stream_spawn.clone()),
        );
        let (spmo_u, spmo_u_ty) = self.type_parameter("U", vec![WellKnown::Send.def_id()]);

        self.register_builtin(
            Owner::Method(WellKnown::Stream),
            signature(
                WellKnown::StreamParMapOrderedMethod,
                "parMapOrdered",
                vec![
                    named("limit", Ty::int()).default_int(0),
                    named("maxInFlight", Ty::int()).default_int(0),
                    arg(
                        "transform",
                        Ty::func(vec![str_t.clone()], spmo_u_ty.clone()),
                    )
                    .usage(ParamSummary {
                        escapes: true,
                        crosses_task: true,
                        max_invocations: MaxInvocations::Many,
                        trace: vec![
                        "`Stream.parMapOrdered` runs transform concurrently across worker tasks"
                            .to_string(),
                    ],
                        ..ParamSummary::default()
                    }),
                ],
                Ty::well_known_opaque(WellKnown::Stream, vec![spmo_u_ty]),
            )
            .generic(vec![spmo_u])
            .effects(stream_spawn.clone()),
        );
        if let Some(sig) = self
            .funcs
            .get_mut(&WellKnown::StreamParMapOrderedMethod.def_id())
        {
            sig.where_predicates = vec![HirWherePredicate::Bound {
                ty: str_t.clone(),
                trait_def: WellKnown::Send.def_id(),
            }];
        }
        // Fallible stream pipeline combinators on `Stream<Result<Ok, E>>`:
        // `tryMap(_:)`, `tryParMap(limit:maxInFlight:_:)`, `tryParMapOrdered(limit:maxInFlight:_:)`.
        let (stm_u, stm_u_ty) = self.type_parameter("U", vec![]);
        let (stm_ok, stm_ok_ty) = self.type_parameter("Ok", vec![]);
        let (stm_err, stm_err_ty) = self.type_parameter("E", vec![]);

        self.register_builtin(
            Owner::Method(WellKnown::Stream),
            signature(
                WellKnown::StreamTryMapMethod,
                "tryMap",
                vec![
                    arg(
                        "transform",
                        Ty::func(
                            vec![stm_ok_ty.clone()],
                            Ty::result(stm_u_ty.clone(), stm_err_ty.clone()),
                        ),
                    )
                    .usage(ParamSummary {
                        escapes: true,
                        crosses_task: false,
                        max_invocations: MaxInvocations::Many,
                        ..ParamSummary::default()
                    }),
                ],
                Ty::well_known_opaque(
                    WellKnown::Stream,
                    vec![Ty::result(stm_u_ty, stm_err_ty.clone())],
                ),
            )
            .generic(vec![stm_u, stm_ok, stm_err]),
        );
        if let Some(sig) = self.funcs.get_mut(&WellKnown::StreamTryMapMethod.def_id()) {
            sig.owner_ty = Some(Ty::well_known_opaque(
                WellKnown::Stream,
                vec![Ty::result(stm_ok_ty, stm_err_ty)],
            ));
        }
        for (wk, name) in [
            (WellKnown::StreamTryParMapMethod, "tryParMap"),
            (WellKnown::StreamTryParMapOrderedMethod, "tryParMapOrdered"),
        ] {
            let (u, u_ty) = self.type_parameter("U", vec![WellKnown::Send.def_id()]);
            let (ok, ok_ty) = self.type_parameter("Ok", vec![WellKnown::Send.def_id()]);
            let (err, err_ty) = self.type_parameter("E", vec![WellKnown::Send.def_id()]);

            self.register_builtin(
                Owner::Method(WellKnown::Stream),
                signature(
                    wk,
                    name,
                    vec![
                        named("limit", Ty::int()).default_int(0),
                        named("maxInFlight", Ty::int()).default_int(0),
                        arg(
                            "transform",
                            Ty::func(
                                vec![ok_ty.clone()],
                                Ty::result(u_ty.clone(), err_ty.clone()),
                            ),
                        )
                        .usage(ParamSummary {
                            escapes: true,
                            crosses_task: true,
                            max_invocations: MaxInvocations::Many,
                            trace: vec![format!(
                                "`Stream.{name}` runs transform concurrently across worker tasks"
                            )],
                            ..ParamSummary::default()
                        }),
                    ],
                    Ty::well_known_opaque(
                        WellKnown::Stream,
                        vec![Ty::result(u_ty, err_ty.clone())],
                    ),
                )
                .generic(vec![u, ok, err])
                .effects(stream_spawn.clone()),
            );
            if let Some(sig) = self.funcs.get_mut(&wk.def_id()) {
                sig.owner_ty = Some(Ty::well_known_opaque(
                    WellKnown::Stream,
                    vec![Ty::result(ok_ty, err_ty)],
                ));
            }
        }
        let (spr_acc, spr_acc_ty) = self.type_parameter("Acc", vec![WellKnown::Send.def_id()]);

        let spr_cb = ParamSummary {
            escapes: true,
            crosses_task: true,
            max_invocations: MaxInvocations::Many,
            trace: vec![
                "`Stream.parReduce` runs reduction closure concurrently across worker tasks"
                    .to_string(),
            ],
            ..ParamSummary::default()
        };
        self.register_builtin(
            Owner::Method(WellKnown::Stream),
            signature(
                WellKnown::StreamParReduceMethod,
                "parReduce",
                vec![
                    named("limit", Ty::int()).default_int(0),
                    named("identity", Ty::func(vec![], spr_acc_ty.clone())).usage(spr_cb.clone()),
                    named(
                        "fold",
                        Ty::func(vec![spr_acc_ty.clone(), str_t.clone()], spr_acc_ty.clone()),
                    )
                    .usage(spr_cb.clone()),
                    named(
                        "merge",
                        Ty::func(
                            vec![spr_acc_ty.clone(), spr_acc_ty.clone()],
                            spr_acc_ty.clone(),
                        ),
                    )
                    .usage(spr_cb),
                ],
                spr_acc_ty,
            )
            .generic(vec![spr_acc])
            .effects(stream_spawn.clone()),
        );
        if let Some(sig) = self
            .funcs
            .get_mut(&WellKnown::StreamParReduceMethod.def_id())
        {
            sig.where_predicates = vec![HirWherePredicate::Bound {
                ty: str_t.clone(),
                trait_def: WellKnown::Send.def_id(),
            }];
        }
        self.register_builtin(
            Owner::Method(WellKnown::Stream),
            signature(
                WellKnown::StreamBatchedMethod,
                "batched",
                vec![
                    named("size", Ty::int()),
                    named("flushAfterMs", Ty::int()).default_int(0),
                ],
                Ty::well_known_opaque(WellKnown::Stream, vec![Ty::array(str_t.clone())]),
            )
            .effects(ExitEffectSummary {
                can_park: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::Parks,
                    detail: "`Stream.batched` may wait for a flush timeout".to_string(),
                    call_chain: vec!["Stream.batched".to_string()],
                }],
                ..ExitEffectSummary::default()
            }),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Stream),
            signature(
                WellKnown::StreamStreamMethod,
                "stream",
                vec![],
                Ty::well_known_opaque(WellKnown::Stream, vec![str_t.clone()]),
            )
            .exit_safe(),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Stream),
            signature(
                WellKnown::StreamParEachMethod,
                "parEach",
                vec![
                    named("limit", Ty::int()).default_int(0),
                    arg("body", Ty::func(vec![str_t.clone()], Ty::Void)).usage(ParamSummary {
                        escapes: false,
                        crosses_task: true,
                        max_invocations: MaxInvocations::Many,
                        trace: vec![
                            "`Stream.parEach` runs body concurrently across worker tasks"
                                .to_string(),
                        ],
                        ..ParamSummary::default()
                    }),
                ],
                Ty::Void,
            )
            .effects(stream_spawn),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Stream),
            signature(
                WellKnown::StreamToArrayMethod,
                "toArray",
                vec![],
                Ty::array(str_t),
            ),
        );

        // Channel<T>.send(_ value: T) (requires `move` for private state) -> Result<Void, SendError>
        let ch_t_tp = self.opaques[&WellKnown::Channel.def_id()].generics[0].id;
        let ch_t = Ty::Param {
            id: ch_t_tp,
            name: "T".to_string(),
        };
        self.register_builtin(
            Owner::Method(WellKnown::Channel),
            signature(
                WellKnown::ChannelSendMethod,
                "send",
                vec![arg("value", ch_t.clone()).transfer()],
                Ty::result(Ty::Void, Ty::well_known_enum(WellKnown::SendError, vec![])),
            )
            .effects(ExitEffectSummary {
                can_park: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::Parks,
                    detail: "`Channel.send` can park waiting for buffer space".to_string(),
                    call_chain: vec!["Channel.send".to_string()],
                }],
                ..ExitEffectSummary::default()
            }),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Channel),
            signature(
                WellKnown::ChannelRecvMethod,
                "recv",
                vec![],
                Ty::optional(ch_t),
            )
            .effects(ExitEffectSummary {
                can_park: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::Parks,
                    detail: "`Channel.recv` can park waiting for an item".to_string(),
                    call_chain: vec!["Channel.recv".to_string()],
                }],
                ..ExitEffectSummary::default()
            }),
        );
    }

    fn seed_io_methods(&mut self) {
        // Socket, Listener, File & Reader I/O methods (I/O waits park; close/localPort are exit-safe)
        let sock_park = ExitEffectSummary {
            can_park: true,
            reasons: vec![ExitViolationReason {
                kind: ExitViolationKind::Parks,
                detail: "socket I/O can suspend the task".to_string(),
                call_chain: vec!["Socket.io".to_string()],
            }],
            ..ExitEffectSummary::default()
        };
        self.register_builtin(
            Owner::Static(WellKnown::Socket),
            signature(
                WellKnown::SocketConnectHostMethod,
                "connect",
                vec![
                    named("host", Ty::String),
                    named("port", Ty::int()),
                    named("timeoutMs", Ty::int()),
                ],
                Ty::result(
                    Ty::well_known_opaque(WellKnown::Socket, vec![]),
                    Ty::well_known_enum(WellKnown::IOError, vec![]),
                ),
            )
            .effects(sock_park.clone()),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Socket),
            signature(
                WellKnown::SocketPeerEndpointMethod,
                "peerEndpoint",
                vec![],
                Ty::result(Ty::String, Ty::well_known_enum(WellKnown::IOError, vec![])),
            )
            .effects(sock_park.clone()),
        );
        self.register_builtin(
            Owner::Static(WellKnown::Socket),
            signature(
                WellKnown::SocketConnectMethod,
                "connect",
                vec![arg("address", Ty::String)],
                Ty::result(
                    Ty::well_known_opaque(WellKnown::Socket, vec![]),
                    Ty::well_known_enum(WellKnown::IOError, vec![]),
                ),
            )
            .effects(sock_park.clone()),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Socket),
            signature(
                WellKnown::SocketReadMethod,
                "read",
                vec![named("maxBytes", Ty::int())],
                Ty::result(
                    Ty::array(Ty::u8()),
                    Ty::well_known_enum(WellKnown::IOError, vec![]),
                ),
            )
            .effects(sock_park.clone()),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Socket),
            signature(
                WellKnown::SocketReadByteMethod,
                "readByte",
                vec![],
                Ty::result(Ty::int(), Ty::well_known_enum(WellKnown::IOError, vec![])),
            )
            .effects(sock_park.clone()),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Socket),
            signature(
                WellKnown::SocketReadLineMethod,
                "readLine",
                vec![],
                Ty::result(Ty::String, Ty::well_known_enum(WellKnown::IOError, vec![])),
            )
            .effects(sock_park.clone()),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Socket),
            signature(
                WellKnown::SocketWriteAllMethod,
                "writeAll",
                vec![arg("text", Ty::String)],
                Ty::result(Ty::Void, Ty::well_known_enum(WellKnown::IOError, vec![])),
            )
            .effects(sock_park.clone()),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Socket),
            signature(
                WellKnown::SocketWriteBytesMethod,
                "writeBytes",
                vec![arg("bytes", Ty::array(Ty::u8()))],
                Ty::result(Ty::Void, Ty::well_known_enum(WellKnown::IOError, vec![])),
            )
            .effects(sock_park.clone()),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Socket),
            signature(WellKnown::SocketCloseMethod, "close", vec![], Ty::Void).exit_safe(),
        );

        // Listener: bind(_:), accept(), localPort(), connections(), close()
        self.register_builtin(
            Owner::Static(WellKnown::Listener),
            signature(
                WellKnown::ListenerBindMethod,
                "bind",
                vec![arg("address", Ty::String)],
                Ty::result(
                    Ty::well_known_opaque(WellKnown::Listener, vec![]),
                    Ty::well_known_enum(WellKnown::IOError, vec![]),
                ),
            )
            .effects(sock_park.clone()),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Listener),
            signature(
                WellKnown::ListenerAcceptMethod,
                "accept",
                vec![],
                Ty::result(
                    Ty::well_known_opaque(WellKnown::Socket, vec![]),
                    Ty::well_known_enum(WellKnown::IOError, vec![]),
                ),
            )
            .effects(sock_park),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Listener),
            signature(
                WellKnown::ListenerLocalPortMethod,
                "localPort",
                vec![],
                Ty::int(),
            )
            .exit_safe(),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Listener),
            signature(
                WellKnown::ListenerConnectionsMethod,
                "connections",
                vec![],
                Ty::well_known_opaque(
                    WellKnown::Stream,
                    vec![Ty::well_known_opaque(WellKnown::Socket, vec![])],
                ),
            ),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Listener),
            signature(WellKnown::ListenerCloseMethod, "close", vec![], Ty::Void).exit_safe(),
        );

        let file_park = ExitEffectSummary {
            can_park: true,
            reasons: vec![ExitViolationReason {
                kind: ExitViolationKind::Parks,
                detail: "file I/O can suspend the task".to_string(),
                call_chain: vec!["File.io".to_string()],
            }],
            ..ExitEffectSummary::default()
        };
        self.register_builtin(
            Owner::Static(WellKnown::File),
            signature(
                WellKnown::FileOpenMethod,
                "open",
                vec![arg("path", Ty::String)],
                Ty::result(
                    Ty::well_known_opaque(WellKnown::File, vec![]),
                    Ty::well_known_enum(WellKnown::IOError, vec![]),
                ),
            )
            .effects(file_park.clone()),
        );
        self.register_builtin(
            Owner::Static(WellKnown::File),
            signature(
                WellKnown::FileOpenReadOnlyMethod,
                "openReadOnly",
                vec![arg("path", Ty::String)],
                Ty::result(
                    Ty::well_known_opaque(WellKnown::File, vec![]),
                    Ty::well_known_enum(WellKnown::IOError, vec![]),
                ),
            )
            .effects(file_park.clone()),
        );
        self.register_builtin(
            Owner::Method(WellKnown::File),
            signature(
                WellKnown::FileReadLineMethod,
                "readLine",
                vec![],
                Ty::result(Ty::String, Ty::well_known_enum(WellKnown::IOError, vec![])),
            )
            .effects(file_park.clone()),
        );
        self.register_builtin(
            Owner::Method(WellKnown::File),
            signature(
                WellKnown::FileReadAllMethod,
                "readAll",
                vec![],
                Ty::result(Ty::String, Ty::well_known_enum(WellKnown::IOError, vec![])),
            )
            .effects(file_park.clone()),
        );
        self.register_builtin(
            Owner::Method(WellKnown::File),
            signature(
                WellKnown::FileWriteAllMethod,
                "writeAll",
                vec![arg("text", Ty::String)],
                Ty::result(Ty::Void, Ty::well_known_enum(WellKnown::IOError, vec![])),
            )
            .effects(file_park.clone()),
        );
        self.register_builtin(
            Owner::Method(WellKnown::File),
            signature(
                WellKnown::FileWriteBytesMethod,
                "writeBytes",
                vec![arg("bytes", Ty::array(Ty::u8()))],
                Ty::result(Ty::Void, Ty::well_known_enum(WellKnown::IOError, vec![])),
            )
            .effects(file_park.clone()),
        );
        self.register_builtin(
            Owner::Method(WellKnown::File),
            signature(
                WellKnown::FileReaderMethod,
                "reader",
                vec![],
                Ty::result(
                    Ty::well_known_opaque(WellKnown::Reader, vec![]),
                    Ty::well_known_enum(WellKnown::IOError, vec![]),
                ),
            )
            .effects(file_park.clone()),
        );
        self.register_builtin(
            Owner::Method(WellKnown::File),
            signature(WellKnown::FileCloseMethod, "close", vec![], Ty::Void).exit_safe(),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Reader),
            signature(
                WellKnown::ReaderReadLineMethod,
                "readLine",
                vec![],
                Ty::result(Ty::String, Ty::well_known_enum(WellKnown::IOError, vec![])),
            )
            .effects(file_park.clone()),
        );
        self.register_builtin(
            Owner::Method(WellKnown::Reader),
            signature(
                WellKnown::ReaderReadBytesMethod,
                "readBytes",
                vec![named("maxBytes", Ty::int())],
                Ty::result(
                    Ty::array(Ty::u8()),
                    Ty::well_known_enum(WellKnown::IOError, vec![]),
                ),
            )
            .effects(file_park),
        );
    }
}
