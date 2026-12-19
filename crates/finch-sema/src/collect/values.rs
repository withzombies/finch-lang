//! Primitive and container methods. Receiver parameters are bound by the checker.

use super::{
    ExitEffectSummary, ExitViolationKind, ExitViolationReason, HirWherePredicate, IntKind,
    MaxInvocations, Owner, ParamSummary, SemaContext, TupleFieldTy, Ty, TypeParamId, WellKnown,
    arg, labeled, named, signature,
};

impl SemaContext {
    pub(super) fn seed_value_methods(&mut self) {
        self.seed_array_methods();
        self.seed_optional_methods();
        self.seed_result_methods();
        self.seed_string_methods();
        self.seed_dictionary_methods();
        self.seed_set_methods();
        self.seed_number_methods();
    }

    fn seed_array_methods(&mut self) {
        // ---- Built-in Array<T> methods ----
        // Use a dedicated receiver placeholder TypeParamId(0) or handle specially in infer.rs.
        // We seed canonical DefIds so callback/exit summaries work seamlessly by DefId!
        let arr_elem = Ty::Param {
            id: TypeParamId::new(0),
            name: "Element".to_string(),
        };
        let (arr_u, arr_u_ty) = self.type_parameter("U", vec![]);

        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayAppendingMethod,
                "appending",
                vec![arg("value", arr_elem.clone()).usage(ParamSummary {
                    escapes: true,
                    retains_env_in_return: true,
                    ..ParamSummary::default()
                })],
                Ty::array(arr_elem.clone()),
            ),
        );
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayContainsMethod,
                "contains",
                vec![arg("value", arr_elem.clone())],
                Ty::Bool,
            ),
        );
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayContainsWhereMethod,
                "contains",
                vec![labeled(
                    "where",
                    "predicate",
                    Ty::func(vec![arr_elem.clone()], Ty::Bool),
                )],
                Ty::Bool,
            ),
        );
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayForEachMethod,
                "forEach",
                vec![arg("body", Ty::func(vec![arr_elem.clone()], Ty::Void))],
                Ty::Void,
            ),
        );
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayMapMethod,
                "map",
                vec![arg(
                    "transform",
                    Ty::func(vec![arr_elem.clone()], arr_u_ty.clone()),
                )],
                Ty::array(arr_u_ty),
            )
            .generic(vec![arr_u]),
        );
        let (pm_u, pm_u_ty) = self.type_parameter("U", vec![WellKnown::Send.def_id()]);

        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayParMapMethod,
                "parMap",
                vec![
                    named("limit", Ty::int()).default_int(0),
                    arg(
                        "transform",
                        Ty::func(vec![arr_elem.clone()], pm_u_ty.clone()),
                    )
                    .usage(ParamSummary {
                        escapes: false,
                        crosses_task: true,
                        max_invocations: MaxInvocations::Many,
                        trace: vec![
                            "`Array.parMap` runs transform concurrently across worker tasks"
                                .to_string(),
                        ],
                        ..ParamSummary::default()
                    }),
                ],
                Ty::array(pm_u_ty),
            )
            .generic(vec![pm_u])
            .effects(ExitEffectSummary {
                can_spawn: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::SpawnsChild,
                    detail: "`Array.parMap` spawns parallel worker tasks".to_string(),
                    call_chain: vec!["Array.parMap".to_string()],
                }],
                ..ExitEffectSummary::default()
            }),
        );
        let (pmo_u, pmo_u_ty) = self.type_parameter("U", vec![WellKnown::Send.def_id()]);

        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayParMapOrderedMethod,
                "parMapOrdered",
                vec![
                    named("limit", Ty::int()).default_int(0),
                    arg(
                        "transform",
                        Ty::func(vec![arr_elem.clone()], pmo_u_ty.clone()),
                    )
                    .usage(ParamSummary {
                        escapes: false,
                        crosses_task: true,
                        max_invocations: MaxInvocations::Many,
                        trace: vec![
                            "`Array.parMapOrdered` runs transform concurrently across worker tasks"
                                .to_string(),
                        ],
                        ..ParamSummary::default()
                    }),
                ],
                Ty::array(pmo_u_ty),
            )
            .generic(vec![pmo_u])
            .effects(ExitEffectSummary {
                can_spawn: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::SpawnsChild,
                    detail: "`Array.parMapOrdered` spawns parallel worker tasks".to_string(),
                    call_chain: vec!["Array.parMapOrdered".to_string()],
                }],
                ..ExitEffectSummary::default()
            }),
        );
        if let Some(sig) = self
            .funcs
            .get_mut(&WellKnown::ArrayParMapOrderedMethod.def_id())
        {
            sig.where_predicates = vec![HirWherePredicate::Bound {
                ty: arr_elem.clone(),
                trait_def: WellKnown::Send.def_id(),
            }];
        }
        let (apr_acc, apr_acc_ty) = self.type_parameter("Acc", vec![WellKnown::Send.def_id()]);

        let apr_cb = ParamSummary {
            escapes: false,
            crosses_task: true,
            max_invocations: MaxInvocations::Many,
            trace: vec![
                "`Array.parReduce` runs reduction closure concurrently across worker tasks"
                    .to_string(),
            ],
            ..ParamSummary::default()
        };
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayParReduceMethod,
                "parReduce",
                vec![
                    named("limit", Ty::int()).default_int(0),
                    named("identity", Ty::func(vec![], apr_acc_ty.clone())).usage(apr_cb.clone()),
                    named(
                        "fold",
                        Ty::func(
                            vec![apr_acc_ty.clone(), arr_elem.clone()],
                            apr_acc_ty.clone(),
                        ),
                    )
                    .usage(apr_cb.clone()),
                    named(
                        "merge",
                        Ty::func(
                            vec![apr_acc_ty.clone(), apr_acc_ty.clone()],
                            apr_acc_ty.clone(),
                        ),
                    )
                    .usage(apr_cb),
                ],
                apr_acc_ty,
            )
            .generic(vec![apr_acc])
            .effects(ExitEffectSummary {
                can_spawn: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::SpawnsChild,
                    detail: "`Array.parReduce` spawns parallel worker tasks".to_string(),
                    call_chain: vec!["Array.parReduce".to_string()],
                }],
                ..ExitEffectSummary::default()
            }),
        );
        if let Some(sig) = self
            .funcs
            .get_mut(&WellKnown::ArrayParReduceMethod.def_id())
        {
            sig.where_predicates = vec![HirWherePredicate::Bound {
                ty: arr_elem.clone(),
                trait_def: WellKnown::Send.def_id(),
            }];
        }
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayParEachMethod,
                "parEach",
                vec![
                    named("limit", Ty::int()).default_int(0),
                    arg("body", Ty::func(vec![arr_elem.clone()], Ty::Void)).usage(ParamSummary {
                        escapes: false,
                        crosses_task: true,
                        max_invocations: MaxInvocations::Many,
                        trace: vec![
                            "`Array.parEach` runs body concurrently across worker tasks"
                                .to_string(),
                        ],
                        ..ParamSummary::default()
                    }),
                ],
                Ty::Void,
            )
            .effects(ExitEffectSummary {
                can_spawn: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::SpawnsChild,
                    detail: "`Array.parEach` spawns parallel worker tasks".to_string(),
                    call_chain: vec!["Array.parEach".to_string()],
                }],
                ..ExitEffectSummary::default()
            }),
        );
        // Additional Array<T> Swift/Rust-style methods
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayFilterMethod,
                "filter",
                vec![arg("predicate", Ty::func(vec![arr_elem.clone()], Ty::Bool))],
                Ty::array(arr_elem.clone()),
            ),
        );
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayGetMethod,
                "get",
                vec![arg("index", Ty::int())],
                Ty::optional(arr_elem.clone()),
            ),
        );
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArraySliceMethod,
                "slice",
                vec![arg(
                    "range",
                    Ty::well_known_opaque(WellKnown::Range, vec![Ty::int()]),
                )],
                Ty::array(arr_elem.clone()),
            ),
        );
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayAppendingContentsOfMethod,
                "appending",
                vec![labeled("contentsOf", "other", Ty::array(arr_elem.clone()))],
                Ty::array(arr_elem.clone()),
            ),
        );
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayInsertingAtMethod,
                "inserting",
                vec![
                    arg("value", arr_elem.clone()),
                    labeled("at", "index", Ty::int()),
                ],
                Ty::array(arr_elem.clone()),
            ),
        );
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayRemovingAtMethod,
                "removing",
                vec![labeled("at", "index", Ty::int())],
                Ty::array(arr_elem.clone()),
            ),
        );
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayRemovingFirstMethod,
                "removingFirst",
                vec![],
                Ty::array(arr_elem.clone()),
            ),
        );
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayRemovingLastMethod,
                "removingLast",
                vec![],
                Ty::array(arr_elem.clone()),
            ),
        );
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayReplacingAtWithMethod,
                "replacing",
                vec![
                    labeled("at", "index", Ty::int()),
                    labeled("with", "value", arr_elem.clone()),
                ],
                Ty::array(arr_elem.clone()),
            ),
        );
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayReversedMethod,
                "reversed",
                vec![],
                Ty::array(arr_elem.clone()),
            ),
        );
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArraySortedMethod,
                "sorted",
                vec![],
                Ty::array(arr_elem.clone()),
            ),
        );
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArraySortedByMethod,
                "sorted",
                vec![labeled(
                    "by",
                    "areInIncreasingOrder",
                    Ty::func(vec![arr_elem.clone(), arr_elem.clone()], Ty::Bool),
                )],
                Ty::array(arr_elem.clone()),
            ),
        );
        let (cm_u, cm_u_ty) = self.type_parameter("U", vec![]);

        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayCompactMapMethod,
                "compactMap",
                vec![arg(
                    "transform",
                    Ty::func(vec![arr_elem.clone()], Ty::optional(cm_u_ty.clone())),
                )],
                Ty::array(cm_u_ty),
            )
            .generic(vec![cm_u]),
        );
        let (fm_u, fm_u_ty) = self.type_parameter("U", vec![]);

        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayFlatMapMethod,
                "flatMap",
                vec![arg(
                    "transform",
                    Ty::func(vec![arr_elem.clone()], Ty::array(fm_u_ty.clone())),
                )],
                Ty::array(fm_u_ty),
            )
            .generic(vec![fm_u]),
        );
        let (red_acc, red_acc_ty) = self.type_parameter("Acc", vec![]);

        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayReduceMethod,
                "reduce",
                vec![
                    arg("initial", red_acc_ty.clone()),
                    arg(
                        "combine",
                        Ty::func(
                            vec![red_acc_ty.clone(), arr_elem.clone()],
                            red_acc_ty.clone(),
                        ),
                    )
                    .usage(ParamSummary {
                        feeds_result_back: true,
                        ..ParamSummary::default()
                    }),
                ],
                red_acc_ty,
            )
            .generic(vec![red_acc]),
        );
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayEnumeratedMethod,
                "enumerated",
                vec![],
                Ty::array(Ty::Tuple(vec![
                    TupleFieldTy {
                        label: None,
                        ty: Ty::int(),
                    },
                    TupleFieldTy {
                        label: None,
                        ty: arr_elem.clone(),
                    },
                ])),
            ),
        );
        self.seed_search_methods(&arr_elem);
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayAllSatisfyMethod,
                "allSatisfy",
                vec![arg("predicate", Ty::func(vec![arr_elem.clone()], Ty::Bool))],
                Ty::Bool,
            ),
        );
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayJoinMethod,
                "join",
                vec![arg("separator", Ty::String)],
                Ty::String,
            ),
        );
        let arr_cursor_ty = Ty::AssocProj {
            base: Box::new(Ty::array(arr_elem.clone())),
            trait_def: WellKnown::Iterable.def_id(),
            assoc_name: "Iter".to_string(),
        };
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayCursorInMethod,
                "cursor",
                vec![labeled(
                    "in",
                    "scope",
                    Ty::well_known_opaque(WellKnown::Scope, vec![]),
                )],
                arr_cursor_ty,
            ),
        );
        let arr_stream_spawn = ExitEffectSummary {
            can_spawn: true,
            reasons: vec![ExitViolationReason {
                kind: ExitViolationKind::SpawnsChild,
                detail: "buffered array stream spawns a producer task".to_string(),
                call_chain: vec!["Array.stream".to_string()],
            }],
            ..ExitEffectSummary::default()
        };
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayBufferMethod,
                "buffer",
                vec![named("capacity", Ty::int())],
                Ty::well_known_opaque(WellKnown::Stream, vec![arr_elem.clone()]),
            )
            .effects(arr_stream_spawn.clone()),
        );
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayLatestMethod,
                "latest",
                vec![],
                Ty::well_known_opaque(WellKnown::Stream, vec![arr_elem.clone()]),
            )
            .effects(arr_stream_spawn),
        );
        self.register_builtin(
            Owner::Primitive("Array"),
            signature(
                WellKnown::ArrayStreamMethod,
                "stream",
                vec![],
                Ty::well_known_opaque(WellKnown::Stream, vec![arr_elem]),
            )
            .exit_safe(),
        );
    }

    fn seed_optional_methods(&mut self) {
        // ---- Built-in Optional<T> methods ----
        let opt_info = &self.enums[&WellKnown::Optional.def_id()];
        let ot = Ty::Param {
            id: opt_info.generics[0].id,
            name: "T".to_string(),
        };
        let (om_u, om_u_ty) = self.type_parameter("U", vec![]);

        self.register_builtin(
            Owner::Primitive("Optional"),
            signature(
                WellKnown::OptionalMapMethod,
                "map",
                vec![arg("transform", Ty::func(vec![ot.clone()], om_u_ty.clone())).at_most_once()],
                Ty::optional(om_u_ty),
            )
            .generic(vec![om_u]),
        );
        let (oat_u, oat_u_ty) = self.type_parameter("U", vec![]);

        self.register_builtin(
            Owner::Primitive("Optional"),
            signature(
                WellKnown::OptionalAndThenMethod,
                "andThen",
                vec![
                    arg(
                        "next",
                        Ty::func(vec![ot.clone()], Ty::optional(oat_u_ty.clone())),
                    )
                    .at_most_once(),
                ],
                Ty::optional(oat_u_ty),
            )
            .generic(vec![oat_u]),
        );
        self.register_builtin(
            Owner::Primitive("Optional"),
            signature(
                WellKnown::OptionalUnwrapOrMethod,
                "unwrapOr",
                vec![arg("fallback", ot.clone())],
                ot,
            ),
        );
    }

    fn seed_result_methods(&mut self) {
        // ---- Built-in Result<T, E> methods (`guide/src/error-handling.md#transforming-results-with-standard-methods`) ----
        let res_info = &self.enums[&WellKnown::Result.def_id()];
        let rt = Ty::Param {
            id: res_info.generics[0].id,
            name: "T".to_string(),
        };
        let re = Ty::Param {
            id: res_info.generics[1].id,
            name: "E".to_string(),
        };
        let (rm_u, rm_u_ty) = self.type_parameter("U", vec![]);

        self.register_builtin(
            Owner::Primitive("Result"),
            signature(
                WellKnown::ResultMapMethod,
                "map",
                vec![arg("transform", Ty::func(vec![rt.clone()], rm_u_ty.clone())).at_most_once()],
                Ty::result(rm_u_ty, re.clone()),
            )
            .generic(vec![rm_u]),
        );
        let (rme_f, rme_f_ty) = self.type_parameter("F", vec![]);

        self.register_builtin(
            Owner::Primitive("Result"),
            signature(
                WellKnown::ResultMapErrorMethod,
                "mapError",
                vec![arg("transform", Ty::func(vec![re.clone()], rme_f_ty.clone())).at_most_once()],
                Ty::result(rt.clone(), rme_f_ty),
            )
            .generic(vec![rme_f]),
        );
        let (rat_u, rat_u_ty) = self.type_parameter("U", vec![]);

        self.register_builtin(
            Owner::Primitive("Result"),
            signature(
                WellKnown::ResultAndThenMethod,
                "andThen",
                vec![
                    arg(
                        "next",
                        Ty::func(vec![rt.clone()], Ty::result(rat_u_ty.clone(), re.clone())),
                    )
                    .at_most_once(),
                ],
                Ty::result(rat_u_ty, re.clone()),
            )
            .generic(vec![rat_u]),
        );
        self.register_builtin(
            Owner::Primitive("Result"),
            signature(
                WellKnown::ResultUnwrapOrMethod,
                "unwrapOr",
                vec![arg("fallback", rt.clone())],
                rt.clone(),
            ),
        );
        self.register_builtin(
            Owner::Primitive("Result"),
            signature(WellKnown::ResultOkMethod, "ok", vec![], Ty::optional(rt)),
        );
        self.register_builtin(
            Owner::Primitive("Result"),
            signature(WellKnown::ResultErrMethod, "err", vec![], Ty::optional(re)),
        );
    }

    fn seed_string_methods(&mut self) {
        // ---- Built-in String methods ----
        self.register_builtin(
            Owner::Primitive("String"),
            signature(
                WellKnown::StringNormalizedMethod,
                "normalized",
                vec![arg(
                    "form",
                    Ty::well_known_enum(WellKnown::NormalizationForm, vec![]),
                )],
                Ty::String,
            ),
        );
        self.register_builtin(
            Owner::Primitive("String"),
            signature(
                WellKnown::StringPrefixMethod,
                "prefix",
                vec![arg("count", Ty::int())],
                Ty::String,
            ),
        );
        self.register_builtin(
            Owner::Primitive("String"),
            signature(
                WellKnown::StringSliceUtf8Method,
                "slice",
                vec![labeled(
                    "utf8",
                    "range",
                    Ty::well_known_opaque(WellKnown::Range, vec![Ty::int()]),
                )],
                Ty::optional(Ty::String),
            ),
        );
        self.register_builtin(
            Owner::Primitive("String"),
            signature(
                WellKnown::StringSuffixMethod,
                "suffix",
                vec![arg("count", Ty::int())],
                Ty::String,
            ),
        );
        self.register_builtin(
            Owner::Primitive("String"),
            signature(
                WellKnown::StringDropFirstMethod,
                "dropFirst",
                vec![arg("count", Ty::int()).default_int(1)],
                Ty::String,
            ),
        );
        self.register_builtin(
            Owner::Primitive("String"),
            signature(
                WellKnown::StringDropLastMethod,
                "dropLast",
                vec![arg("count", Ty::int()).default_int(1)],
                Ty::String,
            ),
        );
        self.register_builtin(
            Owner::Primitive("String"),
            signature(
                WellKnown::StringHasPrefixMethod,
                "hasPrefix",
                vec![arg("prefix", Ty::String)],
                Ty::Bool,
            ),
        );
        self.register_builtin(
            Owner::Primitive("String"),
            signature(
                WellKnown::StringHasSuffixMethod,
                "hasSuffix",
                vec![arg("suffix", Ty::String)],
                Ty::Bool,
            ),
        );
        self.register_builtin(
            Owner::Primitive("String"),
            signature(
                WellKnown::StringContainsMethod,
                "contains",
                vec![arg("substring", Ty::String)],
                Ty::Bool,
            ),
        );
        self.register_builtin(
            Owner::Primitive("String"),
            signature(
                WellKnown::StringByteOffsetOfMethod,
                "byteOffset",
                vec![labeled("of", "substring", Ty::String)],
                Ty::optional(Ty::int()),
            ),
        );
        self.register_builtin(
            Owner::Primitive("String"),
            signature(
                WellKnown::StringTrimmedMethod,
                "trimmed",
                vec![],
                Ty::String,
            ),
        );
        self.register_builtin(
            Owner::Primitive("String"),
            signature(
                WellKnown::StringLowercasedMethod,
                "lowercased",
                vec![],
                Ty::String,
            ),
        );
        self.register_builtin(
            Owner::Primitive("String"),
            signature(
                WellKnown::StringUppercasedMethod,
                "uppercased",
                vec![],
                Ty::String,
            ),
        );
        self.register_builtin(
            Owner::Primitive("String"),
            signature(
                WellKnown::StringReplacingMethod,
                "replacing",
                vec![
                    arg("target", Ty::String),
                    labeled("with", "replacement", Ty::String),
                ],
                Ty::String,
            ),
        );
        self.register_builtin(
            Owner::Primitive("String"),
            signature(
                WellKnown::StringSplitSeparatorMethod,
                "split",
                vec![named("separator", Ty::String)],
                Ty::array(Ty::String),
            ),
        );
        self.register_builtin(
            Owner::Primitive("String"),
            signature(
                WellKnown::StringLinesMethod,
                "lines",
                vec![],
                Ty::array(Ty::String),
            ),
        );
        self.register_builtin(
            Owner::Primitive("String"),
            signature(
                WellKnown::StringRepeatingMethod,
                "repeating",
                vec![arg("count", Ty::int())],
                Ty::String,
            ),
        );
    }

    fn seed_dictionary_methods(&mut self) {
        // ---- Built-in Dictionary<K, V> / Map<K, V> methods ----
        let dk = Ty::Param {
            id: TypeParamId::new(0),
            name: "K".to_string(),
        };
        let dv = Ty::Param {
            id: TypeParamId::new(u32::MAX - 1),
            name: "V".to_string(),
        };
        self.register_builtin(
            Owner::Primitive("Dict"),
            signature(
                WellKnown::DictRemovingMethod,
                "removing",
                vec![arg("key", dk.clone())],
                Ty::dict(dk.clone(), dv.clone()),
            ),
        );
        self.register_builtin(
            Owner::Primitive("Dict"),
            signature(
                WellKnown::DictContainsKeyMethod,
                "containsKey",
                vec![arg("key", dk.clone())],
                Ty::Bool,
            ),
        );
        self.register_builtin(
            Owner::Primitive("Dict"),
            signature(
                WellKnown::DictGetDefaultMethod,
                "get",
                vec![
                    arg("key", dk.clone()),
                    labeled("default", "fallback", dv.clone()),
                ],
                dv.clone(),
            ),
        );
        self.register_builtin(
            Owner::Primitive("Dict"),
            signature(
                WellKnown::DictInsertingForKeyMethod,
                "inserting",
                vec![
                    arg("value", dv.clone()),
                    labeled("forKey", "key", dk.clone()),
                ],
                Ty::dict(dk.clone(), dv.clone()),
            ),
        );
        self.register_builtin(
            Owner::Primitive("Dict"),
            signature(
                WellKnown::DictMergingMethod,
                "merging",
                vec![arg("other", Ty::dict(dk.clone(), dv.clone()))],
                Ty::dict(dk.clone(), dv.clone()),
            ),
        );
        let (dmv_u, dmv_u_ty) = self.type_parameter("U", vec![]);

        self.register_builtin(
            Owner::Primitive("Dict"),
            signature(
                WellKnown::DictMapValuesMethod,
                "mapValues",
                vec![arg(
                    "transform",
                    Ty::func(vec![dv.clone()], dmv_u_ty.clone()),
                )],
                Ty::dict(dk.clone(), dmv_u_ty),
            )
            .generic(vec![dmv_u]),
        );
        self.register_builtin(
            Owner::Primitive("Dict"),
            signature(
                WellKnown::DictFilterMethod,
                "filter",
                vec![arg(
                    "predicate",
                    Ty::func(vec![dk.clone(), dv.clone()], Ty::Bool),
                )],
                Ty::dict(dk.clone(), dv.clone()),
            ),
        );
        self.register_builtin(
            Owner::Primitive("Dict"),
            signature(WellKnown::DictKeysMethod, "keys", vec![], Ty::array(dk)),
        );
        self.register_builtin(
            Owner::Primitive("Dict"),
            signature(WellKnown::DictValuesMethod, "values", vec![], Ty::array(dv)),
        );
    }

    fn seed_set_methods(&mut self) {
        // ---- Built-in Set<T> methods ----
        let se = Ty::Param {
            id: TypeParamId::new(0),
            name: "Element".to_string(),
        };
        self.register_builtin(
            Owner::Primitive("Set"),
            signature(
                WellKnown::SetContainsMethod,
                "contains",
                vec![arg("value", se.clone())],
                Ty::Bool,
            ),
        );
        self.register_builtin(
            Owner::Primitive("Set"),
            signature(
                WellKnown::SetInsertingMethod,
                "inserting",
                vec![arg("value", se.clone())],
                Ty::set(se.clone()),
            ),
        );
        self.register_builtin(
            Owner::Primitive("Set"),
            signature(
                WellKnown::SetRemovingMethod,
                "removing",
                vec![arg("value", se.clone())],
                Ty::set(se.clone()),
            ),
        );
        self.register_builtin(
            Owner::Primitive("Set"),
            signature(
                WellKnown::SetUnionMethod,
                "union",
                vec![arg("other", Ty::set(se.clone()))],
                Ty::set(se.clone()),
            ),
        );
        self.register_builtin(
            Owner::Primitive("Set"),
            signature(
                WellKnown::SetIntersectionMethod,
                "intersection",
                vec![arg("other", Ty::set(se.clone()))],
                Ty::set(se.clone()),
            ),
        );
        self.register_builtin(
            Owner::Primitive("Set"),
            signature(
                WellKnown::SetSubtractingMethod,
                "subtracting",
                vec![arg("other", Ty::set(se.clone()))],
                Ty::set(se.clone()),
            ),
        );
        self.register_builtin(
            Owner::Primitive("Set"),
            signature(
                WellKnown::SetSymmetricDifferenceMethod,
                "symmetricDifference",
                vec![arg("other", Ty::set(se.clone()))],
                Ty::set(se.clone()),
            ),
        );
        self.register_builtin(
            Owner::Primitive("Set"),
            signature(
                WellKnown::SetIsSubsetOfMethod,
                "isSubset",
                vec![labeled("of", "other", Ty::set(se.clone()))],
                Ty::Bool,
            ),
        );
        self.register_builtin(
            Owner::Primitive("Set"),
            signature(
                WellKnown::SetIsSupersetOfMethod,
                "isSuperset",
                vec![labeled("of", "other", Ty::set(se.clone()))],
                Ty::Bool,
            ),
        );
        self.register_builtin(
            Owner::Primitive("Set"),
            signature(
                WellKnown::SetIsDisjointWithMethod,
                "isDisjoint",
                vec![labeled("with", "other", Ty::set(se.clone()))],
                Ty::Bool,
            ),
        );
        self.register_builtin(
            Owner::Primitive("Set"),
            signature(
                WellKnown::SetToArrayMethod,
                "toArray",
                vec![],
                Ty::array(se.clone()),
            ),
        );
        self.register_builtin(
            Owner::Primitive("Set"),
            signature(
                WellKnown::SetStreamMethod,
                "stream",
                vec![],
                Ty::well_known_opaque(WellKnown::Stream, vec![se]),
            )
            .exit_safe(),
        );
    }

    fn seed_number_methods(&mut self) {
        // ---- Built-in integer checked/saturating/math methods ----
        let int_self = Ty::SelfTy;
        for (wk, name, is_opt) in [
            (WellKnown::IntCheckedAddMethod, "checkedAdd", true),
            (WellKnown::IntCheckedSubMethod, "checkedSubtract", true),
            (WellKnown::IntCheckedMulMethod, "checkedMultiply", true),
            (WellKnown::IntCheckedDivMethod, "checkedDivide", true),
            (WellKnown::IntSatAddMethod, "saturatingAdd", false),
            (WellKnown::IntSatSubMethod, "saturatingSubtract", false),
            (WellKnown::IntSatMulMethod, "saturatingMultiply", false),
            (WellKnown::IntSatDivMethod, "saturatingDivide", false),
            (WellKnown::IntMinMethod, "min", false),
            (WellKnown::IntMaxMethod, "max", false),
        ] {
            let ret = if is_opt {
                Ty::optional(int_self.clone())
            } else {
                int_self.clone()
            };
            self.register_builtin(
                Owner::Primitive("Int"),
                signature(wk, name, vec![arg("other", int_self.clone())], ret).exit_safe(),
            );
        }
        for (wk, name) in [
            (WellKnown::IntSatNegMethod, "saturatingNegate"),
            (WellKnown::IntSatAbsMethod, "saturatingAbs"),
        ] {
            self.register_builtin(
                Owner::Primitive("Int"),
                signature(wk, name, vec![], int_self.clone()).exit_safe(),
            );
        }
        self.register_builtin(
            Owner::Primitive("Int"),
            signature(
                WellKnown::IntSatPowMethod,
                "saturatingPow",
                vec![named("exponent", Ty::Int(IntKind::UInt))],
                int_self.clone(),
            )
            .exit_safe(),
        );
        self.register_builtin(
            Owner::Primitive("Int"),
            signature(WellKnown::IntAbsMethod, "abs", vec![], int_self.clone()).exit_safe(),
        );
        self.register_builtin(
            Owner::Primitive("Int"),
            signature(
                WellKnown::IntClampedToMethod,
                "clamped",
                vec![labeled(
                    "to",
                    "range",
                    Ty::well_known_opaque(WellKnown::ClosedRange, vec![int_self.clone()]),
                )],
                int_self,
            )
            .exit_safe(),
        );

        // ---- Built-in Float64 bit-cast & IEEE-754 classification methods ----
        self.register_builtin(
            Owner::Primitive("Float64"),
            signature(
                WellKnown::Float64ToBitsMethod,
                "toBits",
                vec![],
                Ty::Int(IntKind::UInt64),
            )
            .exit_safe(),
        );
        for (wk, name) in [
            (WellKnown::Float64IsNaNMethod, "isNaN"),
            (WellKnown::Float64IsInfiniteMethod, "isInfinite"),
            (WellKnown::Float64IsFiniteMethod, "isFinite"),
            (WellKnown::Float64IsSignNegativeMethod, "isSignNegative"),
        ] {
            self.register_builtin(
                Owner::Primitive("Float64"),
                signature(wk, name, vec![], Ty::Bool).exit_safe(),
            );
        }
    }
}
