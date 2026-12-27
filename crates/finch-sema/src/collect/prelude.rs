//! Prelude traits, standard types and the five unqualified functions.

use super::{
    AssocTypeInfo, DefId, DefKind, EnumCaseInfo, EnumInfo, ExitEffectSummary, HirGenericParam,
    MaxInvocations, ModuleId, ModuleScope, OpaqueInfo, Owner, PackageId, ParamSummary, SemaContext,
    Span, TraitInfo, Ty, TypeAliasInfo, TypeFacts, Vis, WellKnown, arg, declare, func, handle,
    labeled, named, plain_enum, projection, scope, signature,
};

/// Whether tasks can share an opaque value.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Sharing {
    TaskLocal,
    Shared,
    /// Shared when its generic argument is `Send`.
    IfItem,
}

impl SemaContext {
    pub(super) fn seed_prelude_and_stdlib(&mut self) {
        self.modules.insert(
            ModuleId::PRELUDE,
            ModuleScope {
                id: ModuleId::PRELUDE,
                package_id: PackageId::STD,
                name: "prelude".to_string(),
                ..ModuleScope::default()
            },
        );
        for &(name, mid) in crate::module_loader::STDLIB_MODULES {
            self.modules.insert(
                mid,
                ModuleScope {
                    id: mid,
                    package_id: PackageId::STD,
                    name: name.to_string(),
                    ..ModuleScope::default()
                },
            );
        }
        self.seed_language_traits();
        self.seed_language_types();
        self.seed_prelude_functions();
        self.seed_stdlib_module_functions();
        self.seed_handle_methods();
        self.seed_value_methods();
    }

    fn seed_language_traits(&mut self) {
        use WellKnown::*;
        self.seed_trait(Send, "Send", &[], &[]);
        self.seed_trait(Drop, "Drop", &[], &[]);
        self.seed_trait(Cursor, "Cursor", &[("Item", &[])], &[Sequence]);
        self.seed_trait(Sequence, "Sequence", &[("Iter", &[Cursor])], &[Iterable]);
        self.seed_trait(Iterable, "Iterable", &[("Iter", &[Cursor])], &[]);
        self.seed_trait(Encode, "Encode", &[], &[]);
        self.seed_trait(Encoder, "Encoder", &[], &[]);
        self.seed_trait(Decode, "Decode", &[], &[]);
        self.seed_trait(FieldVisitor, "FieldVisitor", &[], &[]);
        self.seed_trait(RecordDecoder, "RecordDecoder", &[], &[]);
        self.seed_trait(Decoder, "Decoder", &[("Record", &[RecordDecoder])], &[]);
        self.seed_trait(Debug, "Debug", &[], &[]);
        self.seed_trait(Display, "Display", &[], &[]);
        self.seed_trait(Equatable, "Equatable", &[], &[]);
        self.seed_trait(Hashable, "Hashable", &[], &[Equatable]);
        self.seed_trait(Comparable, "Comparable", &[], &[Equatable]);
        self.seed_trait(Addable, "Addable", &[], &[]);
        self.seed_trait(Additive, "Additive", &[], &[Addable]);
        self.seed_trait(Signed, "Signed", &[], &[Additive]);
        self.seed_trait(Multiplicative, "Multiplicative", &[], &[]);
        self.seed_trait(Divisible, "Divisible", &[], &[]);
        self.seed_trait(Remainder, "Remainder", &[], &[]);
        self.seed_trait(Zero, "Zero", &[], &[Addable]);

        let associated = |of: WellKnown, name: &str| projection(Ty::SelfTy, of, name);
        let reply = self.type_parameter("R", &[]);
        declare! { self, Owner::Requirement(Drop);
            DropMethod "drop"() -> Ty::Void;
        }
        declare! { self, Owner::Requirement(Cursor);
            CursorNextMethod "next"() -> Ty::optional(associated(Cursor, "Item"));
        }
        // A Sequence names the cursor type returned by its scope-free factory.
        declare! { self, Owner::Requirement(Sequence);
            SequenceIterMethod "iter"() -> associated(Sequence, "Iter");
        }
        declare! { self, Owner::Requirement(Iterable);
            IterableCursorMethod "cursor"(labeled("in", "scope", scope()))
                -> associated(Iterable, "Iter");
        }
        // Every witness uses this body, so callers can rely on its effects.
        declare! { self, Owner::DefaultMethod(Iterable);
            IterableWithCursorMethod "withCursor"(
                arg("body", func([associated(Iterable, "Iter")], reply.ty())).at_most_once(),
            ) -> reply.ty(),
                stays([associated(Iterable, "Iter"), reply.ty()], "the body runs on the calling task"),
                generic([reply]),
                parks("withCursor", "`withCursor` may wait while draining producers"),
                also_spawns();
        }

        let encoded = || Ty::result(Ty::Void, plain_enum(EncodeError));
        let encoder = self.type_parameter("E", &[Encoder]);
        let field = self.type_parameter("T", &[Encode]);
        declare! { self, Owner::Requirement(Encode);
            EncodeMethod "encode"(labeled("to", "encoder", encoder.ty())) -> encoded(),
                generic([encoder]);
        }
        declare! { self, Owner::Requirement(Encoder);
            EncoderBeginRecordMethod "beginRecord"(arg("name", Ty::String)) -> encoded();
            EncoderFieldMethod "field"(arg("name", Ty::String), named("value", field.ty()))
                -> encoded(), generic([field]);
            EncoderEndRecordMethod "endRecord"() -> encoded();
            EncoderIntegerMethod "integer"(arg("value", Ty::int())) -> encoded();
        }
        declare! { self, Owner::DefaultMethod(Encoder);
            EncoderStringMethod "string"(arg("value", Ty::String)) -> encoded();
            EncoderBooleanMethod "boolean"(arg("value", Ty::Bool)) -> encoded();
            EncoderFloatMethod "float"(arg("value", Ty::Float64)) -> encoded();
            EncoderNullMethod "null"() -> encoded();
        }

        let decoded = |ok: Ty| Ty::result(ok, plain_enum(DecodeError));
        let value = self.type_parameter("T", &[Decode]);
        let field = self.type_parameter("T", &[Decode]);
        let required = self.type_parameter("T", &[Decode]);
        let decoder = self.type_parameter("D", &[Decoder]);
        declare! { self, Owner::Requirement(Decoder);
            DecoderRecordMethod "record"(arg("name", Ty::String))
                -> decoded(associated(Decoder, "Record"));
            DecoderIntegerMethod "integer"() -> decoded(Ty::int());
            DecoderStringMethod "string"() -> decoded(Ty::String);
        }
        declare! { self, Owner::DefaultMethod(Decoder);
            DecoderFloatMethod "float"() -> decoded(Ty::Float64);
            DecoderBooleanMethod "boolean"() -> decoded(Ty::Bool);
        }
        declare! { self, Owner::Requirement(Decoder);
            DecoderOptionalMethod "optional"() -> decoded(Ty::optional(value.ty())),
                generic([value]);
        }
        declare! { self, Owner::Requirement(RecordDecoder);
            RecordDecoderFieldMethod "field"(arg("name", Ty::String))
                -> decoded(Ty::well_known_enum(Field, vec![field.ty()])), generic([field]);
            RecordDecoderKeysMethod "keys"() -> Ty::array(Ty::String);
        }
        declare! { self, Owner::DefaultMethod(RecordDecoder);
            RecordDecoderRequiredMethod "required"(arg("name", Ty::String))
                -> decoded(required.ty()), generic([required]);
        }
        declare! { self, Owner::StaticRequirement(Decode);
            DecodeMethod "decode"(labeled("from", "decoder", decoder.ty()))
                -> decoded(Ty::SelfTy), generic([decoder]);
        }

        let field = self.type_parameter("T", &[Decode]);
        let visitor = self.type_parameter("V", &[FieldVisitor]);
        declare! { self, Owner::Requirement(FieldVisitor);
            FieldVisitorFieldMethod "field"(arg("name", Ty::String), named("hasDefault", Ty::Bool))
                -> Ty::Void, generic([field]);
        }
        declare! { self, Owner::StaticDefaultMethod(Decode);
            DecodeVisitFieldsMethod "visitFields"(arg("visitor", visitor.ty()))
                -> Ty::Bool, generic([visitor]);
        }

        declare! { self, Owner::Requirement(Debug);
            DebugDescriptionMethod "debugDescription"() -> Ty::String;
        }
        declare! { self, Owner::Requirement(Display);
            DisplayDescriptionMethod "description"() -> Ty::String;
        }
        declare! { self, Owner::Requirement(Equatable);
            EquatableEqualsMethod "equals"(arg("other", Ty::SelfTy)) -> Ty::Bool;
        }
        declare! { self, Owner::Requirement(Hashable);
            HashableHashMethod "hash"(labeled("into", "hasher", handle(Hasher, []))) -> Ty::Void;
        }
        declare! { self, Owner::Requirement(Comparable);
            ComparableCompareMethod "compare"(labeled("to", "other", Ty::SelfTy))
                -> plain_enum(Ordering);
        }
        declare! { self, Owner::Requirement(Addable);
            AddableAddingMethod "adding"(arg("other", Ty::SelfTy)) -> Ty::SelfTy;
        }
        declare! { self, Owner::Requirement(Additive);
            AdditiveSubtractingMethod "subtracting"(arg("other", Ty::SelfTy)) -> Ty::SelfTy;
        }
        declare! { self, Owner::Requirement(Signed);
            SignedNegatedMethod "negated"() -> Ty::SelfTy;
        }
        declare! { self, Owner::Requirement(Multiplicative);
            MultiplicativeMultipliedMethod "multiplied"(labeled("by", "other", Ty::SelfTy))
                -> Ty::SelfTy;
        }
        declare! { self, Owner::Requirement(Divisible);
            DivisibleDividedMethod "divided"(labeled("by", "other", Ty::SelfTy)) -> Ty::SelfTy;
        }
        declare! { self, Owner::Requirement(Remainder);
            RemainderRemainderMethod "remainder"(labeled("dividingBy", "other", Ty::SelfTy))
                -> Ty::SelfTy;
        }
        declare! { self, Owner::StaticRequirement(Zero);
            ZeroZeroMethod "zero"() -> Ty::SelfTy;
        }
    }

    fn seed_language_types(&mut self) {
        let [key, value] = ["K", "V"].map(|name| self.type_parameter(name, &[]));
        let map_def = WellKnown::MapAlias.def_id();
        self.register_def(
            map_def,
            ModuleId::PRELUDE,
            PackageId::STD,
            "Map",
            Vis::Pub,
            DefKind::TypeAlias,
            Span::DUMMY,
        );
        self.type_aliases.insert(
            map_def,
            TypeAliasInfo {
                def_id: map_def,
                module_id: ModuleId::PRELUDE,
                package_id: PackageId::STD,
                name: "Map".to_string(),
                vis: Vis::Pub,
                target: Ty::dict(key.ty(), value.ty()),
                generics: vec![key, value],
                span: Span::DUMMY,
            },
        );
        self.expose_type(ModuleId::PRELUDE, "Map", map_def);
        self.seed_enums();
        self.seed_opaques();

        // The modules that work with these prelude types name them too.
        use WellKnown::*;
        let modules: [(ModuleId, &[(&str, WellKnown)]); 5] = [
            (
                ModuleId::STD_TASKS,
                &[
                    ("Cancellation", Cancellation),
                    ("CancellationError", CancellationError),
                    ("TimeoutError", TimeoutError),
                ],
            ),
            (
                ModuleId::STD_SYNC,
                &[
                    ("Atomic", Atomic),
                    ("Mutex", Mutex),
                    ("Semaphore", Semaphore),
                    ("Service", Service),
                    ("ServiceError", ServiceError),
                    ("StartupError", StartupError),
                    ("PermitAttempt", PermitAttempt),
                ],
            ),
            (ModuleId::STD_STREAMS, &[("Stream", Stream)]),
            (
                ModuleId::STD_IO,
                &[
                    ("Socket", Socket),
                    ("Listener", Listener),
                    ("File", File),
                    ("Reader", Reader),
                    ("IOError", IOError),
                ],
            ),
            (ModuleId::STD_JSON, &[("JsonError", JsonError)]),
        ];
        for (module, types) in modules {
            for (name, id) in types {
                self.expose_type(module, name, id.def_id());
            }
        }
    }

    fn seed_enums(&mut self) {
        use WellKnown::*;
        let text = || Some(Ty::String);
        self.seed_enum(Never, "Never", [], []);
        let value = self.type_parameter("T", &[]);
        let some = Some(value.ty());
        self.seed_enum(
            Optional,
            "Optional",
            [value],
            [("none", None), ("some", some)],
        );
        let [value, error] = ["T", "E"].map(|name| self.type_parameter(name, &[]));
        let cases = [("ok", Some(value.ty())), ("err", Some(error.ty()))];
        self.seed_enum(Result, "Result", [value, error], cases);
        let value = self.type_parameter("T", &[]);
        let cases = [("missing", None), ("present", Some(value.ty()))];
        self.seed_enum(Field, "Field", [value], cases);
        self.seed_enum(
            NormalizationForm,
            "NormalizationForm",
            [],
            ["nfc", "nfd", "nfkc", "nfkd"].map(|name| (name, None)),
        );
        self.seed_enum(
            Ordering,
            "Ordering",
            [],
            ["less", "equal", "greater"].map(|name| (name, None)),
        );
        self.seed_enum(
            EncodeError,
            "EncodeError",
            [],
            [
                ("failed", text()),
                ("ambiguousNull", None),
                ("unsupportedName", text()),
            ],
        );
        self.seed_enum(
            DecodeError,
            "DecodeError",
            [],
            ["missingKey", "unknownKey", "duplicateKey", "invalidValue"].map(|name| (name, text())),
        );
        self.seed_enum(
            JsonError,
            "JsonError",
            [],
            [
                ("invalidSyntax", text()),
                ("missingKey", text()),
                ("unknownKey", text()),
                ("duplicateKey", text()),
                ("invalidValue", text()),
                ("ambiguousNull", None),
            ],
        );
        self.seed_enum(
            IOError,
            "IOError",
            [],
            [
                ("closed", None),
                ("unsupported", None),
                ("notFound", None),
                ("other", text()),
                ("limitExceeded", None),
            ],
        );
        self.seed_enum(
            SendError,
            "SendError",
            [],
            [("closed", None), ("full", None)],
        );
        self.seed_enum(
            ServiceError,
            "ServiceError",
            [],
            ["unavailable", "closed", "outcomeUnknown"].map(|name| (name, None)),
        );
        for (id, name, case, payload, wrapped) in [
            (
                StartupError,
                "StartupError",
                "service",
                Some(plain_enum(ServiceError)),
                "initialization",
            ),
            (TimeoutError, "TimeoutError", "expired", None, "operation"),
            (
                CancellationError,
                "CancellationError",
                "cancelled",
                None,
                "operation",
            ),
        ] {
            let error = self.type_parameter("E", &[]);
            let cases = [(case, payload), (wrapped, Some(error.ty()))];
            self.seed_enum(id, name, [error], cases);
        }
        self.seed_enum(
            PermitAttempt,
            "PermitAttempt",
            [],
            [("granted", None), ("busy", None)],
        );
    }

    fn seed_opaques(&mut self) {
        use Sharing::*;
        use WellKnown::*;
        let (prelude, tasks) = (ModuleId::PRELUDE, ModuleId::STD_TASKS);
        let t_only: &[(&str, &[WellKnown])] = &[("T", &[])];
        let t_send: &[(&str, &[WellKnown])] = &[("T", &[Send])];
        let state_only: &[(&str, &[WellKnown])] = &[("State", &[])];
        for (id, module, name, vis, generics, sharing, has_drop) in [
            (Range, prelude, "Range", Vis::Pub, t_only, IfItem, false),
            (
                ClosedRange,
                prelude,
                "ClosedRange",
                Vis::Pub,
                t_only,
                IfItem,
                false,
            ),
            (Utf8View, prelude, "Utf8View", Vis::Pub, &[], Shared, false),
            (
                Utf16View,
                prelude,
                "Utf16View",
                Vis::Pub,
                &[],
                Shared,
                false,
            ),
            (
                Utf32View,
                prelude,
                "Utf32View",
                Vis::Pub,
                &[],
                Shared,
                false,
            ),
            (
                ScalarView,
                prelude,
                "ScalarView",
                Vis::Pub,
                &[],
                Shared,
                false,
            ),
            (
                UnicodeScalar,
                prelude,
                "UnicodeScalar",
                Vis::Pub,
                &[],
                Shared,
                false,
            ),
            (Hasher, prelude, "Hasher", Vis::Pub, &[], TaskLocal, false),
            (Scope, prelude, "Scope", Vis::Pub, &[], TaskLocal, false),
            (Atomic, prelude, "Atomic", Vis::Pub, t_only, Shared, false),
            (Mutex, prelude, "Mutex", Vis::Pub, t_send, IfItem, false),
            (
                Semaphore,
                prelude,
                "Semaphore",
                Vis::Pub,
                &[],
                Shared,
                false,
            ),
            // A service keeps its state on the owner task, so any state will do.
            (
                Service,
                prelude,
                "Service",
                Vis::Pub,
                state_only,
                Shared,
                false,
            ),
            (
                Channel,
                prelude,
                "Channel",
                Vis::Private,
                t_only,
                Shared,
                false,
            ),
            (
                Cancellation,
                prelude,
                "Cancellation",
                Vis::Pub,
                &[],
                Shared,
                false,
            ),
            (Socket, prelude, "Socket", Vis::Pub, &[], Shared, true),
            (Listener, prelude, "Listener", Vis::Pub, &[], Shared, true),
            (Stream, prelude, "Stream", Vis::Pub, t_only, IfItem, false),
            (Pool, tasks, "Pool", Vis::Pub, &[], Shared, false),
            (
                Feeder,
                ModuleId::STD_STREAMS,
                "Feeder",
                Vis::Pub,
                t_send,
                IfItem,
                false,
            ),
            (File, prelude, "File", Vis::Pub, &[], TaskLocal, true),
            (Reader, prelude, "Reader", Vis::Pub, &[], TaskLocal, true),
        ] {
            self.seed_opaque(id, module, name, vis, generics, sharing, has_drop);
        }
        self.register_def(
            PoolCtor.def_id(),
            tasks,
            PackageId::STD,
            "Pool",
            Vis::Pub,
            DefKind::FreeFunc,
            Span::DUMMY,
        );
        self.exit_summaries
            .insert(PoolCtor.def_id(), ExitEffectSummary::default());
    }

    /// The five functions that need no import.
    fn seed_prelude_functions(&mut self) {
        let shown = self.type_parameter("T", &[WellKnown::Display]);
        let result = self.type_parameter("T", &[]);
        let resource = self.type_parameter("R", &[]);
        let used = self.type_parameter("T", &[]);
        let scoped = self.type_parameter("T", &[]);
        let on_exit = |params: Vec<Ty>, trace: &str| {
            named("onExit", Ty::func(params, Ty::Void)).usage(ParamSummary {
                max_invocations: MaxInvocations::ZeroOrOne,
                forwards_scoped_exit_arg: true,
                trace: vec![trace.to_string()],
                ..ParamSummary::default()
            })
        };
        declare! { self, Owner::Free(ModuleId::PRELUDE);
            Print "print"(arg("value", shown.ty())) -> Ty::Void,
                generic([shown]), parks("print", "`print(_:)` can park on output I/O");
            Assert "assert"(arg("condition", Ty::Bool)) -> Ty::Void, exit_safe();
            Precondition "precondition"(arg("condition", Ty::Bool)) -> Ty::Void, exit_safe();
            Scoped "scoped"(
                arg("body", func([], result.ty())).at_most_once(),
                on_exit(vec![], "prelude `scoped(_:onExit:)` exit action"),
            ) -> result.ty(), generic([result]);
            ScopedAcquire "scoped"(
                named("acquire", func([], resource.ty())).at_most_once(),
                arg("body", func([resource.ty()], used.ty())).at_most_once(),
                on_exit(vec![resource.ty()], "prelude `scoped(acquire:_:onExit:)` exit action"),
            ) -> used.ty(), generic([resource, used]);
            WithScope "withScope"(arg("body", func([scope()], scoped.ty())).at_most_once())
                -> scoped.ty(),
                stays([scoped.ty()], "the body runs on the calling task"),
                generic([scoped]),
                spawns("withScope", "`withScope(_:)` creates a child task scope");
        }
    }

    fn expose_type(&mut self, module: ModuleId, name: &str, id: DefId) {
        if let Some(module) = self.modules.get_mut(&module) {
            module.types.insert(name.to_string(), id);
        }
    }

    fn seed_trait(
        &mut self,
        wk: WellKnown,
        name: &str,
        assocs: &[(&str, &[WellKnown])],
        supertraits: &[WellKnown],
    ) {
        let ids = |bounds: &[WellKnown]| bounds.iter().map(|bound| bound.def_id()).collect();
        let def_id = wk.def_id();
        self.register_def(
            def_id,
            ModuleId::PRELUDE,
            PackageId::STD,
            name,
            Vis::Pub,
            DefKind::Trait,
            Span::DUMMY,
        );
        let mut assoc_types = Vec::new();
        for (aname, bounds) in assocs {
            let aid = self.def_gen.next_id();
            self.register_def(
                aid,
                ModuleId::PRELUDE,
                PackageId::STD,
                *aname,
                Vis::Pub,
                DefKind::AssocType,
                Span::DUMMY,
            );
            assoc_types.push(AssocTypeInfo {
                def_id: aid,
                name: (*aname).to_string(),
                bounds: ids(bounds),
                span: Span::DUMMY,
            });
        }
        self.traits.insert(
            def_id,
            TraitInfo {
                def_id,
                module_id: ModuleId::PRELUDE,
                package_id: PackageId::STD,
                name: name.to_string(),
                vis: Vis::Pub,
                generics: vec![],
                supertraits: ids(supertraits),
                assoc_types,
                methods: vec![],
                span: Span::DUMMY,
            },
        );
        self.expose_type(ModuleId::PRELUDE, name, def_id);
    }

    /// A case has at most one payload.
    fn seed_enum<const G: usize, const C: usize>(
        &mut self,
        wk: WellKnown,
        name: &str,
        generics: [HirGenericParam; G],
        cases: [(&str, Option<Ty>); C],
    ) {
        let def_id = wk.def_id();
        self.register_def(
            def_id,
            ModuleId::PRELUDE,
            PackageId::STD,
            name,
            Vis::Pub,
            DefKind::Enum,
            Span::DUMMY,
        );
        let cases = (0..)
            .zip(cases)
            .map(|(tag, (name, payload))| EnumCaseInfo {
                tag,
                name: name.to_string(),
                labels: payload.iter().map(|_| None).collect(),
                data_record: None,
                defaults: Vec::new(),
                payload: payload.into_iter().collect(),
                span: Span::DUMMY,
            })
            .collect();
        self.enums.insert(
            def_id,
            EnumInfo {
                def_id,
                module_id: ModuleId::PRELUDE,
                package_id: PackageId::STD,
                name: name.to_string(),
                vis: Vis::Pub,
                generics: generics.into(),
                where_predicates: vec![],
                cases,
                synthesized_trait_paths: vec![],
                span: Span::DUMMY,
            },
        );
        self.type_facts
            .insert(def_id, type_facts(true, (0..G).collect()));
        self.expose_type(ModuleId::PRELUDE, name, def_id);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn seed_opaque(
        &mut self,
        wk: WellKnown,
        module_id: ModuleId,
        name: &str,
        vis: Vis,
        generics: &[(&str, &[WellKnown])],
        sharing: Sharing,
        has_drop: bool,
    ) {
        let def_id = wk.def_id();
        self.register_def(
            def_id,
            module_id,
            PackageId::STD,
            name,
            vis,
            DefKind::Opaque,
            Span::DUMMY,
        );
        let generics = generics
            .iter()
            .map(|&(param_name, bounds)| self.type_parameter(param_name, bounds))
            .collect();
        let is_send = sharing != Sharing::TaskLocal;
        let conditions = if sharing == Sharing::IfItem {
            vec![0]
        } else {
            vec![]
        };
        let facts = TypeFacts {
            has_drop,
            non_send_reason: (!is_send).then(|| format!("`{name}` is task-local and not `Send`")),
            ..type_facts(is_send, conditions)
        };
        self.opaques.insert(
            def_id,
            OpaqueInfo {
                def_id,
                module_id,
                package_id: PackageId::STD,
                name: name.to_string(),
                vis,
                generics,
                facts: facts.clone(),
                span: Span::DUMMY,
            },
        );
        self.type_facts.insert(def_id, facts);
        self.expose_type(module_id, name, def_id);
    }
}

fn type_facts(is_send: bool, send_conditional_params: Vec<usize>) -> TypeFacts {
    TypeFacts {
        is_actor: false,
        can_transfer: is_send,
        is_send,
        send_conditional_params,
        can_cycle: false,
        reaches_cycle: false,
        has_drop: false,
        non_send_reason: None,
        cycle_path: vec![],
    }
}
