//! Prelude traits, standard types and the five unqualified functions.

use super::{
    AssocTypeInfo, DefId, DefKind, EnumCaseInfo, EnumInfo, ExitEffectSummary, ExitViolationKind,
    ExitViolationReason, HirGenericParam, MaxInvocations, ModuleId, ModuleScope, OpaqueInfo, Owner,
    PackageId, ParamSummary, SemaContext, Span, TraitInfo, Ty, TypeAliasInfo, TypeFacts, Vis,
    WellKnown, arg, labeled, named, signature,
};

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
        // ---- Built-in traits ----
        self.seed_trait(WellKnown::Send, "Send", &[], &[]);
        self.seed_trait(WellKnown::Drop, "Drop", &[], &[]);
        self.seed_trait(
            WellKnown::Cursor,
            "Cursor",
            &[("Item", &[])],
            &[WellKnown::Sequence.def_id()],
        );
        self.seed_trait(
            WellKnown::Sequence,
            "Sequence",
            &[("Iter", &[WellKnown::Cursor.def_id()])],
            &[WellKnown::Iterable.def_id()],
        );
        self.seed_trait(
            WellKnown::Iterable,
            "Iterable",
            &[("Iter", &[WellKnown::Cursor.def_id()])],
            &[],
        );
        self.seed_trait(WellKnown::Encode, "Encode", &[], &[]);
        self.seed_trait(WellKnown::Encoder, "Encoder", &[], &[]);
        self.seed_trait(WellKnown::Decode, "Decode", &[], &[]);
        self.seed_trait(WellKnown::RecordDecoder, "RecordDecoder", &[], &[]);
        self.seed_trait(
            WellKnown::Decoder,
            "Decoder",
            &[("Record", &[WellKnown::RecordDecoder.def_id()])],
            &[],
        );
        self.seed_trait(WellKnown::Debug, "Debug", &[], &[]);
        self.seed_trait(WellKnown::Display, "Display", &[], &[]);
        self.seed_trait(WellKnown::Equatable, "Equatable", &[], &[]);
        self.seed_trait(
            WellKnown::Hashable,
            "Hashable",
            &[],
            &[WellKnown::Equatable.def_id()],
        );
        self.seed_trait(
            WellKnown::Comparable,
            "Comparable",
            &[],
            &[WellKnown::Equatable.def_id()],
        );
        self.seed_trait(WellKnown::DefaultTrait, "Default", &[], &[]);

        // ---- Trait methods ----
        // Drop.drop()
        self.register_builtin(
            Owner::Requirement(WellKnown::Drop),
            signature(WellKnown::DropMethod, "drop", vec![], Ty::Void),
        );
        // Cursor.next() -> Item?
        let cursor_item = Ty::AssocProj {
            base: Box::new(Ty::SelfTy),
            trait_def: WellKnown::Cursor.def_id(),
            assoc_name: "Item".to_string(),
        };
        self.register_builtin(
            Owner::Requirement(WellKnown::Cursor),
            signature(
                WellKnown::CursorNextMethod,
                "next",
                vec![],
                Ty::optional(cursor_item),
            ),
        );
        // A Sequence names the cursor type returned by its scope-free factory.
        self.register_builtin(
            Owner::Requirement(WellKnown::Sequence),
            signature(
                WellKnown::SequenceIterMethod,
                "iter",
                vec![],
                Ty::AssocProj {
                    base: Box::new(Ty::SelfTy),
                    trait_def: WellKnown::Sequence.def_id(),
                    assoc_name: "Iter".to_string(),
                },
            ),
        );
        // Iterable.cursor(in scope: Scope) -> Iter
        let iter_proj = Ty::AssocProj {
            base: Box::new(Ty::SelfTy),
            trait_def: WellKnown::Iterable.def_id(),
            assoc_name: "Iter".to_string(),
        };
        self.register_builtin(
            Owner::Requirement(WellKnown::Iterable),
            signature(
                WellKnown::IterableCursorMethod,
                "cursor",
                vec![labeled(
                    "in",
                    "scope",
                    Ty::well_known_opaque(WellKnown::Scope, vec![]),
                )],
                iter_proj.clone(),
            ),
        );
        let result = self.alloc_type_param();
        let result_ty = Ty::Param {
            id: result,
            name: "R".to_string(),
        };
        self.register_builtin(
            Owner::DefaultMethod(WellKnown::Iterable),
            signature(
                WellKnown::IterableWithCursorMethod,
                "withCursor",
                vec![arg("body", Ty::func(vec![iter_proj], result_ty.clone()))],
                result_ty,
            )
            .generic(vec![HirGenericParam {
                id: result,
                name: "R".to_owned(),
                bounds: vec![],
            }]),
        );
        self.callback_summaries.insert(
            WellKnown::IterableWithCursorMethod.def_id(),
            vec![ParamSummary {
                max_invocations: MaxInvocations::ZeroOrOne,
                ..ParamSummary::default()
            }],
        );
        self.exit_summaries.insert(
            WellKnown::IterableWithCursorMethod.def_id(),
            ExitEffectSummary {
                can_spawn: true,
                can_park: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::Parks,
                    detail: "`withCursor` may wait while draining producers".to_string(),
                    call_chain: vec!["withCursor".to_string()],
                }],
                ..ExitEffectSummary::default()
            },
        );
        // Encode.encode<E: Encoder>(to encoder: E) -> Result<Void, EncodeError>
        let (tp_enc, tp_enc_ty) = self.type_parameter("E", vec![WellKnown::Encoder.def_id()]);
        self.register_builtin(
            Owner::Requirement(WellKnown::Encode),
            signature(
                WellKnown::EncodeMethod,
                "encode",
                vec![labeled("to", "encoder", tp_enc_ty)],
                Ty::result(
                    Ty::Void,
                    Ty::well_known_enum(WellKnown::EncodeError, vec![]),
                ),
            )
            .generic(vec![tp_enc]),
        );
        // Encoder methods: beginRecord(_:), field(_:value:), endRecord()
        self.register_builtin(
            Owner::Requirement(WellKnown::Encoder),
            signature(
                WellKnown::EncoderBeginRecordMethod,
                "beginRecord",
                vec![arg("name", Ty::String)],
                Ty::result(
                    Ty::Void,
                    Ty::well_known_enum(WellKnown::EncodeError, vec![]),
                ),
            ),
        );
        let (tp_fv, tp_fv_ty) = self.type_parameter("T", vec![WellKnown::Encode.def_id()]);
        self.register_builtin(
            Owner::Requirement(WellKnown::Encoder),
            signature(
                WellKnown::EncoderFieldMethod,
                "field",
                vec![arg("name", Ty::String), named("value", tp_fv_ty)],
                Ty::result(
                    Ty::Void,
                    Ty::well_known_enum(WellKnown::EncodeError, vec![]),
                ),
            )
            .generic(vec![tp_fv]),
        );
        self.register_builtin(
            Owner::Requirement(WellKnown::Encoder),
            signature(
                WellKnown::EncoderEndRecordMethod,
                "endRecord",
                vec![],
                Ty::result(
                    Ty::Void,
                    Ty::well_known_enum(WellKnown::EncodeError, vec![]),
                ),
            ),
        );
        self.register_builtin(
            Owner::Requirement(WellKnown::Encoder),
            signature(
                WellKnown::EncoderIntegerMethod,
                "integer",
                vec![arg("value", Ty::int())],
                Ty::result(
                    Ty::Void,
                    Ty::well_known_enum(WellKnown::EncodeError, vec![]),
                ),
            ),
        );
        self.register_builtin(
            Owner::DefaultMethod(WellKnown::Encoder),
            signature(
                WellKnown::EncoderStringMethod,
                "string",
                vec![arg("value", Ty::String)],
                Ty::result(
                    Ty::Void,
                    Ty::well_known_enum(WellKnown::EncodeError, vec![]),
                ),
            ),
        );
        self.register_builtin(
            Owner::DefaultMethod(WellKnown::Encoder),
            signature(
                WellKnown::EncoderBooleanMethod,
                "boolean",
                vec![arg("value", Ty::Bool)],
                Ty::result(
                    Ty::Void,
                    Ty::well_known_enum(WellKnown::EncodeError, vec![]),
                ),
            ),
        );
        self.register_builtin(
            Owner::DefaultMethod(WellKnown::Encoder),
            signature(
                WellKnown::EncoderFloatMethod,
                "float",
                vec![arg("value", Ty::Float64)],
                Ty::result(
                    Ty::Void,
                    Ty::well_known_enum(WellKnown::EncodeError, vec![]),
                ),
            ),
        );
        self.register_builtin(
            Owner::DefaultMethod(WellKnown::Encoder),
            signature(
                WellKnown::EncoderNullMethod,
                "null",
                vec![],
                Ty::result(
                    Ty::Void,
                    Ty::well_known_enum(WellKnown::EncodeError, vec![]),
                ),
            ),
        );
        // Decoder methods: record(_:), integer(), string(), boolean() (default), optional<T: Decode>()
        let decoder_record_proj = Ty::AssocProj {
            base: Box::new(Ty::SelfTy),
            trait_def: WellKnown::Decoder.def_id(),
            assoc_name: "Record".to_string(),
        };
        self.register_builtin(
            Owner::Requirement(WellKnown::Decoder),
            signature(
                WellKnown::DecoderRecordMethod,
                "record",
                vec![arg("name", Ty::String)],
                Ty::result(
                    decoder_record_proj,
                    Ty::well_known_enum(WellKnown::DecodeError, vec![]),
                ),
            ),
        );
        self.register_builtin(
            Owner::Requirement(WellKnown::Decoder),
            signature(
                WellKnown::DecoderIntegerMethod,
                "integer",
                vec![],
                Ty::result(
                    Ty::int(),
                    Ty::well_known_enum(WellKnown::DecodeError, vec![]),
                ),
            ),
        );
        self.register_builtin(
            Owner::Requirement(WellKnown::Decoder),
            signature(
                WellKnown::DecoderStringMethod,
                "string",
                vec![],
                Ty::result(
                    Ty::String,
                    Ty::well_known_enum(WellKnown::DecodeError, vec![]),
                ),
            ),
        );
        self.register_builtin(
            Owner::DefaultMethod(WellKnown::Decoder),
            signature(
                WellKnown::DecoderFloatMethod,
                "float",
                vec![],
                Ty::result(
                    Ty::Float64,
                    Ty::well_known_enum(WellKnown::DecodeError, vec![]),
                ),
            ),
        );
        self.register_builtin(
            Owner::DefaultMethod(WellKnown::Decoder),
            signature(
                WellKnown::DecoderBooleanMethod,
                "boolean",
                vec![],
                Ty::result(
                    Ty::Bool,
                    Ty::well_known_enum(WellKnown::DecodeError, vec![]),
                ),
            ),
        );
        let (tp_dec_opt, tp_dec_opt_ty) =
            self.type_parameter("T", vec![WellKnown::Decode.def_id()]);
        self.register_builtin(
            Owner::Requirement(WellKnown::Decoder),
            signature(
                WellKnown::DecoderOptionalMethod,
                "optional",
                vec![],
                Ty::result(
                    Ty::optional(tp_dec_opt_ty),
                    Ty::well_known_enum(WellKnown::DecodeError, vec![]),
                ),
            )
            .generic(vec![tp_dec_opt]),
        );
        // RecordDecoder methods: field<T: Decode>(_:), required<T: Decode>(_:) (default)
        let (tp_rd_field, tp_rd_field_ty) =
            self.type_parameter("T", vec![WellKnown::Decode.def_id()]);
        self.register_builtin(
            Owner::Requirement(WellKnown::RecordDecoder),
            signature(
                WellKnown::RecordDecoderFieldMethod,
                "field",
                vec![arg("name", Ty::String)],
                Ty::result(
                    Ty::well_known_enum(WellKnown::Field, vec![tp_rd_field_ty]),
                    Ty::well_known_enum(WellKnown::DecodeError, vec![]),
                ),
            )
            .generic(vec![tp_rd_field]),
        );
        let (tp_rd_req, tp_rd_req_ty) = self.type_parameter("T", vec![WellKnown::Decode.def_id()]);
        self.register_builtin(
            Owner::DefaultMethod(WellKnown::RecordDecoder),
            signature(
                WellKnown::RecordDecoderRequiredMethod,
                "required",
                vec![arg("name", Ty::String)],
                Ty::result(
                    tp_rd_req_ty,
                    Ty::well_known_enum(WellKnown::DecodeError, vec![]),
                ),
            )
            .generic(vec![tp_rd_req]),
        );
        // Decode: static func decode<D: Decoder>(from decoder: D) -> Result<Self, DecodeError>
        let (tp_dec, tp_dec_ty) = self.type_parameter("D", vec![WellKnown::Decoder.def_id()]);
        self.register_builtin(
            Owner::StaticRequirement(WellKnown::Decode),
            signature(
                WellKnown::DecodeMethod,
                "decode",
                vec![labeled("from", "decoder", tp_dec_ty)],
                Ty::result(
                    Ty::SelfTy,
                    Ty::well_known_enum(WellKnown::DecodeError, vec![]),
                ),
            )
            .generic(vec![tp_dec]),
        );
        // Debug.debugDescription() -> String
        self.register_builtin(
            Owner::Requirement(WellKnown::Debug),
            signature(
                WellKnown::DebugDescriptionMethod,
                "debugDescription",
                vec![],
                Ty::String,
            ),
        );
        // Display.description() -> String
        self.register_builtin(
            Owner::Requirement(WellKnown::Display),
            signature(
                WellKnown::DisplayDescriptionMethod,
                "description",
                vec![],
                Ty::String,
            ),
        );
        // Equatable.equals(_ other: Self) -> Bool
        self.register_builtin(
            Owner::Requirement(WellKnown::Equatable),
            signature(
                WellKnown::EquatableEqualsMethod,
                "equals",
                vec![arg("other", Ty::SelfTy)],
                Ty::Bool,
            ),
        );
        // Hashable.hash(into hasher: Hasher) -> Void
        self.register_builtin(
            Owner::Requirement(WellKnown::Hashable),
            signature(
                WellKnown::HashableHashMethod,
                "hash",
                vec![labeled(
                    "into",
                    "hasher",
                    Ty::well_known_opaque(WellKnown::Hasher, vec![]),
                )],
                Ty::Void,
            ),
        );
        // Comparable.compare(to other: Self) -> Ordering
        self.register_builtin(
            Owner::Requirement(WellKnown::Comparable),
            signature(
                WellKnown::ComparableCompareMethod,
                "compare",
                vec![labeled("to", "other", Ty::SelfTy)],
                Ty::well_known_enum(WellKnown::Ordering, vec![]),
            ),
        );
        // Default: static func defaultValue() -> Self
        self.register_builtin(
            Owner::StaticRequirement(WellKnown::DefaultTrait),
            signature(
                WellKnown::DefaultValueMethod,
                "defaultValue",
                vec![],
                Ty::SelfTy,
            ),
        );
    }

    fn seed_language_types(&mut self) {
        // ---- Prelude typealias: `pub typealias Map<K, V> = Dictionary<K, V>` ----
        {
            let (mk, mk_ty) = self.type_parameter("K", vec![]);
            let (mv, mv_ty) = self.type_parameter("V", vec![]);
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
                    generics: vec![mk, mv],
                    target: Ty::dict(mk_ty, mv_ty),
                    span: Span::DUMMY,
                },
            );
            if let Some(m) = self.modules.get_mut(&ModuleId::PRELUDE) {
                m.types.insert("Map".to_string(), map_def);
            }
        }

        // ---- Built-in enums ----
        // Never {}
        self.seed_enum(
            WellKnown::Never,
            ModuleId::PRELUDE,
            "Never",
            vec![],
            vec![],
            true,
        );
        // Optional<T> { case none; case some(T) }
        let (opt_t, opt_t_ty) = self.type_parameter("T", vec![]);
        self.seed_enum(
            WellKnown::Optional,
            ModuleId::PRELUDE,
            "Optional",
            vec![opt_t],
            vec![("none", vec![]), ("some", vec![opt_t_ty])],
            true,
        );
        // Result<T, E> { case ok(T); case err(E) }
        let (res_t, res_t_ty) = self.type_parameter("T", vec![]);
        let (res_e, res_e_ty) = self.type_parameter("E", vec![]);
        self.seed_enum(
            WellKnown::Result,
            ModuleId::PRELUDE,
            "Result",
            vec![res_t, res_e],
            vec![("ok", vec![res_t_ty]), ("err", vec![res_e_ty])],
            true,
        );
        // Field<T> { case missing; case present(T) }
        let (field_t, field_t_ty) = self.type_parameter("T", vec![]);
        self.seed_enum(
            WellKnown::Field,
            ModuleId::PRELUDE,
            "Field",
            vec![field_t],
            vec![("missing", vec![]), ("present", vec![field_t_ty])],
            true,
        );
        // NormalizationForm
        self.seed_enum(
            WellKnown::NormalizationForm,
            ModuleId::PRELUDE,
            "NormalizationForm",
            vec![],
            vec![
                ("nfc", vec![]),
                ("nfd", vec![]),
                ("nfkc", vec![]),
                ("nfkd", vec![]),
            ],
            true,
        );
        // Ordering
        self.seed_enum(
            WellKnown::Ordering,
            ModuleId::PRELUDE,
            "Ordering",
            vec![],
            vec![("less", vec![]), ("equal", vec![]), ("greater", vec![])],
            true,
        );
        // EncodeError / DecodeError / JsonError / IOError / SendError / ServiceError / PermitAttempt
        self.seed_enum(
            WellKnown::EncodeError,
            ModuleId::PRELUDE,
            "EncodeError",
            vec![],
            vec![
                ("failed", vec![Ty::String]),
                ("ambiguousNull", vec![]),
                ("unsupportedName", vec![Ty::String]),
            ],
            true,
        );
        self.seed_enum(
            WellKnown::DecodeError,
            ModuleId::PRELUDE,
            "DecodeError",
            vec![],
            vec![
                ("missingKey", vec![Ty::String]),
                ("unknownKey", vec![Ty::String]),
                ("duplicateKey", vec![Ty::String]),
                ("invalidValue", vec![Ty::String]),
            ],
            true,
        );
        self.seed_enum(
            WellKnown::JsonError,
            ModuleId::PRELUDE,
            "JsonError",
            vec![],
            vec![
                ("invalidSyntax", vec![Ty::String]),
                ("missingKey", vec![Ty::String]),
                ("unknownKey", vec![Ty::String]),
                ("duplicateKey", vec![Ty::String]),
                ("invalidValue", vec![Ty::String]),
                ("ambiguousNull", vec![]),
            ],
            true,
        );
        self.seed_enum(
            WellKnown::IOError,
            ModuleId::PRELUDE,
            "IOError",
            vec![],
            vec![
                ("closed", vec![]),
                ("unsupported", vec![]),
                ("notFound", vec![]),
                ("other", vec![Ty::String]),
                ("limitExceeded", vec![]),
            ],
            true,
        );
        self.seed_enum(
            WellKnown::SendError,
            ModuleId::PRELUDE,
            "SendError",
            vec![],
            vec![("closed", vec![]), ("full", vec![])],
            true,
        );
        self.seed_enum(
            WellKnown::ServiceError,
            ModuleId::PRELUDE,
            "ServiceError",
            vec![],
            vec![
                ("unavailable", vec![]),
                ("closed", vec![]),
                ("outcomeUnknown", vec![]),
            ],
            true,
        );
        let (se_e, se_e_ty) = self.type_parameter("E", vec![]);
        self.seed_enum(
            WellKnown::StartupError,
            ModuleId::PRELUDE,
            "StartupError",
            vec![se_e],
            vec![
                (
                    "service",
                    vec![Ty::well_known_enum(WellKnown::ServiceError, vec![])],
                ),
                ("initialization", vec![se_e_ty]),
            ],
            true,
        );
        let (te_e, te_e_ty) = self.type_parameter("E", vec![]);
        self.seed_enum(
            WellKnown::TimeoutError,
            ModuleId::PRELUDE,
            "TimeoutError",
            vec![te_e],
            vec![("expired", vec![]), ("operation", vec![te_e_ty])],
            true,
        );
        let (ce_e, ce_e_ty) = self.type_parameter("E", vec![]);
        self.seed_enum(
            WellKnown::CancellationError,
            ModuleId::PRELUDE,
            "CancellationError",
            vec![ce_e],
            vec![("cancelled", vec![]), ("operation", vec![ce_e_ty])],
            true,
        );
        self.seed_enum(
            WellKnown::PermitAttempt,
            ModuleId::PRELUDE,
            "PermitAttempt",
            vec![],
            vec![("granted", vec![]), ("busy", vec![])],
            true,
        );

        // ---- Built-in opaque / runtime handles ----
        self.seed_opaque(
            WellKnown::Range,
            ModuleId::PRELUDE,
            "Range",
            1,
            true,
            vec![0],
            false,
        );
        self.seed_opaque(
            WellKnown::ClosedRange,
            ModuleId::PRELUDE,
            "ClosedRange",
            1,
            true,
            vec![0],
            false,
        );
        self.seed_opaque(
            WellKnown::Utf8View,
            ModuleId::PRELUDE,
            "Utf8View",
            0,
            true,
            vec![],
            false,
        );
        for (view, name) in [
            (WellKnown::Utf16View, "Utf16View"),
            (WellKnown::Utf32View, "Utf32View"),
        ] {
            self.seed_opaque(view, ModuleId::PRELUDE, name, 0, true, vec![], false);
        }
        self.seed_opaque(
            WellKnown::ScalarView,
            ModuleId::PRELUDE,
            "ScalarView",
            0,
            true,
            vec![],
            false,
        );
        self.seed_opaque(
            WellKnown::UnicodeScalar,
            ModuleId::PRELUDE,
            "UnicodeScalar",
            0,
            true,
            vec![],
            false,
        );
        self.seed_opaque(
            WellKnown::Hasher,
            ModuleId::PRELUDE,
            "Hasher",
            0,
            false,
            vec![],
            false,
        );
        self.seed_opaque(
            WellKnown::Scope,
            ModuleId::PRELUDE,
            "Scope",
            0,
            false,
            vec![],
            false,
        );
        self.seed_opaque(
            WellKnown::Atomic,
            ModuleId::PRELUDE,
            "Atomic",
            1,
            true,
            vec![],
            false,
        );
        self.seed_opaque(
            WellKnown::Mutex,
            ModuleId::PRELUDE,
            "Mutex",
            1,
            true,
            vec![0],
            false,
        );
        self.seed_opaque(
            WellKnown::Semaphore,
            ModuleId::PRELUDE,
            "Semaphore",
            0,
            true,
            vec![],
            false,
        );
        // Service<State> is ALWAYS Send even when State is a task-local class (`guide/src/isolation-and-sending.md#value-sharing-with-send`)!
        self.seed_opaque(
            WellKnown::Service,
            ModuleId::PRELUDE,
            "Service",
            1,
            true,
            vec![],
            false,
        );
        self.seed_opaque(
            WellKnown::Channel,
            ModuleId::PRELUDE,
            "Channel",
            1,
            true,
            vec![],
            false,
        );
        self.seed_opaque(
            WellKnown::Cancellation,
            ModuleId::PRELUDE,
            "Cancellation",
            0,
            true,
            vec![],
            false,
        );
        // Socket & Listener are trusted Send handles (`guide/src/files-and-networking.md#connecting-a-client-and-full-duplex-socket-sharing`)!
        self.seed_opaque(
            WellKnown::Socket,
            ModuleId::PRELUDE,
            "Socket",
            0,
            true,
            vec![],
            true,
        );
        self.seed_opaque(
            WellKnown::Listener,
            ModuleId::PRELUDE,
            "Listener",
            0,
            true,
            vec![],
            true,
        );
        // Stream<T> is a lazy Iterable handle, Send when T: Send (`guide/src/actors-locks-and-cleanup.md#pull-based-and-concurrent-streams`, `guide/src/stdlib/streams.md#streamsmerge-2-way--collection-fan-in`).
        self.seed_opaque(
            WellKnown::Stream,
            ModuleId::PRELUDE,
            "Stream",
            1,
            true,
            vec![0],
            false,
        );
        // tasks.Pool is an opaque Send handle bounding ambient concurrency.
        self.seed_opaque(
            WellKnown::Pool,
            ModuleId::STD_TASKS,
            "Pool",
            0,
            true,
            vec![],
            false,
        );
        self.register_def(
            WellKnown::PoolCtor.def_id(),
            ModuleId::STD_TASKS,
            PackageId::STD,
            "Pool",
            Vis::Pub,
            DefKind::FreeFunc,
            Span::DUMMY,
        );
        self.exit_summaries
            .insert(WellKnown::PoolCtor.def_id(), ExitEffectSummary::default());
        // streams.Feeder<T> is an opaque worklist feeder handle, Send when T: Send.
        self.seed_opaque(
            WellKnown::Feeder,
            ModuleId::STD_STREAMS,
            "Feeder",
            1,
            true,
            vec![0],
            false,
        );
        // File & Reader are task-local resource classes (`guide/src/structs-and-classes.md#classes-identity-and-mutable-state`)!
        self.seed_opaque(
            WellKnown::File,
            ModuleId::PRELUDE,
            "File",
            0,
            false,
            vec![],
            true,
        );
        self.seed_opaque(
            WellKnown::Reader,
            ModuleId::PRELUDE,
            "Reader",
            0,
            false,
            vec![],
            true,
        );

        // Expose stdlib types under their respective stdlib modules as well as prelude
        // (e.g. `tasks.Cancellation()`, `io.Listener.bind(...)`, `sync.Mutex(...)`).
        for (mid, pairs) in [
            (
                ModuleId::STD_TASKS,
                vec![
                    ("Cancellation", WellKnown::Cancellation.def_id()),
                    ("CancellationError", WellKnown::CancellationError.def_id()),
                    ("TimeoutError", WellKnown::TimeoutError.def_id()),
                ],
            ),
            (
                ModuleId::STD_SYNC,
                vec![
                    ("Atomic", WellKnown::Atomic.def_id()),
                    ("Mutex", WellKnown::Mutex.def_id()),
                    ("Semaphore", WellKnown::Semaphore.def_id()),
                    ("Service", WellKnown::Service.def_id()),
                    ("ServiceError", WellKnown::ServiceError.def_id()),
                    ("StartupError", WellKnown::StartupError.def_id()),
                    ("PermitAttempt", WellKnown::PermitAttempt.def_id()),
                ],
            ),
            (
                ModuleId::STD_STREAMS,
                vec![("Stream", WellKnown::Stream.def_id())],
            ),
            (
                ModuleId::STD_IO,
                vec![
                    ("Socket", WellKnown::Socket.def_id()),
                    ("Listener", WellKnown::Listener.def_id()),
                    ("File", WellKnown::File.def_id()),
                    ("Reader", WellKnown::Reader.def_id()),
                    ("IOError", WellKnown::IOError.def_id()),
                ],
            ),
            (
                ModuleId::STD_JSON,
                vec![("JsonError", WellKnown::JsonError.def_id())],
            ),
        ] {
            if let Some(m) = self.modules.get_mut(&mid) {
                for (tname, tid) in pairs {
                    m.types.insert(tname.to_string(), tid);
                }
            }
        }
    }

    fn seed_prelude_functions(&mut self) {
        // ---- Prelude functions (`guide/src/stdlib/prelude.md`) ----
        // pub func print<T: Display>(_ value: T)
        let (tp_print, tp_print_ty) = self.type_parameter("T", vec![WellKnown::Display.def_id()]);
        self.register_builtin(
            Owner::Free(ModuleId::PRELUDE),
            signature(
                WellKnown::Print,
                "print",
                vec![arg("value", tp_print_ty)],
                Ty::Void,
            )
            .generic(vec![tp_print])
            .effects(ExitEffectSummary {
                can_park: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::Parks,
                    detail: "`print(_:)` can park on output I/O".to_string(),
                    call_chain: vec!["print".to_string()],
                }],
                ..ExitEffectSummary::default()
            }),
        );
        // pub func assert(_ condition: Bool)
        self.register_builtin(
            Owner::Free(ModuleId::PRELUDE),
            signature(
                WellKnown::Assert,
                "assert",
                vec![arg("condition", Ty::Bool)],
                Ty::Void,
            )
            .effects(ExitEffectSummary {
                audited_safe: true,
                ..ExitEffectSummary::default()
            }),
        );
        // pub func precondition(_ condition: Bool)
        self.register_builtin(
            Owner::Free(ModuleId::PRELUDE),
            signature(
                WellKnown::Precondition,
                "precondition",
                vec![arg("condition", Ty::Bool)],
                Ty::Void,
            )
            .effects(ExitEffectSummary {
                audited_safe: true,
                ..ExitEffectSummary::default()
            }),
        );
        // pub func scoped<T>(_ body: () -> T, onExit: () -> Void) -> T
        let (tp_st, st_ty) = self.type_parameter("T", vec![]);

        self.register_builtin(
            Owner::Free(ModuleId::PRELUDE),
            signature(
                WellKnown::Scoped,
                "scoped",
                vec![
                    arg("body", Ty::func(vec![], st_ty.clone())).at_most_once(),
                    named("onExit", Ty::func(vec![], Ty::Void)).usage(ParamSummary {
                        escapes: false,
                        crosses_task: false,
                        max_invocations: MaxInvocations::ZeroOrOne,
                        forwards_scoped_exit_arg: true,
                        trace: vec!["prelude `scoped(_:onExit:)` exit action".to_string()],
                        ..ParamSummary::default()
                    }),
                ],
                st_ty,
            )
            .generic(vec![tp_st]),
        );
        // pub func scoped<R, T>(acquire: () -> R, _ body: (R) -> T, onExit: (R) -> Void) -> T
        let (tp_sr, sr_ty) = self.type_parameter("R", vec![]);
        let (tp_st2, st2_ty) = self.type_parameter("T", vec![]);

        self.register_builtin(
            Owner::Free(ModuleId::PRELUDE),
            signature(
                WellKnown::ScopedAcquire,
                "scoped",
                vec![
                    named("acquire", Ty::func(vec![], sr_ty.clone())).at_most_once(),
                    arg("body", Ty::func(vec![sr_ty.clone()], st2_ty.clone())).at_most_once(),
                    named("onExit", Ty::func(vec![sr_ty], Ty::Void)).usage(ParamSummary {
                        escapes: false,
                        crosses_task: false,
                        max_invocations: MaxInvocations::ZeroOrOne,
                        forwards_scoped_exit_arg: true,
                        trace: vec!["prelude `scoped(acquire:_:onExit:)` exit action".to_string()],
                        ..ParamSummary::default()
                    }),
                ],
                st2_ty,
            )
            .generic(vec![tp_sr, tp_st2]),
        );
        // pub func withScope<T>(_ body: (Scope) -> T) -> T
        let (tp_ws, ws_ty) = self.type_parameter("T", vec![]);

        self.register_builtin(
            Owner::Free(ModuleId::PRELUDE),
            signature(
                WellKnown::WithScope,
                "withScope",
                vec![
                    arg(
                        "body",
                        Ty::func(
                            vec![Ty::well_known_opaque(WellKnown::Scope, vec![])],
                            ws_ty.clone(),
                        ),
                    )
                    .at_most_once(),
                ],
                ws_ty,
            )
            .generic(vec![tp_ws])
            .effects(ExitEffectSummary {
                can_spawn: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::SpawnsChild,
                    detail: "`withScope(_:)` creates a child task scope".to_string(),
                    call_chain: vec!["withScope".to_string()],
                }],
                ..ExitEffectSummary::default()
            }),
        );
    }

    fn seed_trait(
        &mut self,
        wk: WellKnown,
        name: &str,
        assocs: &[(&str, &[DefId])],
        supertraits: &[DefId],
    ) {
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
                bounds: bounds.to_vec(),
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
                supertraits: supertraits.to_vec(),
                assoc_types,
                methods: vec![],
                span: Span::DUMMY,
            },
        );
        if let Some(m) = self.modules.get_mut(&ModuleId::PRELUDE) {
            m.types.insert(name.to_string(), def_id);
        }
    }

    fn seed_enum(
        &mut self,
        wk: WellKnown,
        module_id: ModuleId,
        name: &str,
        generics: Vec<HirGenericParam>,
        cases: Vec<(&str, Vec<Ty>)>,
        is_send: bool,
    ) {
        let def_id = wk.def_id();
        self.register_def(
            def_id,
            module_id,
            PackageId::STD,
            name,
            Vis::Pub,
            DefKind::Enum,
            Span::DUMMY,
        );
        let case_infos: Vec<EnumCaseInfo> = cases
            .into_iter()
            .enumerate()
            .map(|(idx, (cname, payload))| EnumCaseInfo {
                tag: idx as u32,
                name: cname.to_string(),
                labels: vec![None; payload.len()],
                data_record: None,
                payload,
                span: Span::DUMMY,
            })
            .collect();
        let cond_params: Vec<usize> = (0..generics.len()).collect();
        self.enums.insert(
            def_id,
            EnumInfo {
                def_id,
                module_id,
                package_id: PackageId::STD,
                name: name.to_string(),
                vis: Vis::Pub,
                generics,
                cases: case_infos,
                synthesized_trait_paths: vec![],
                span: Span::DUMMY,
            },
        );
        self.type_facts.insert(
            def_id,
            TypeFacts {
                is_actor: false,
                can_transfer: is_send,
                is_send,
                send_conditional_params: cond_params,
                can_cycle: false,
                reaches_cycle: false,
                has_drop: false,
                non_send_reason: None,
                cycle_path: vec![],
            },
        );
        if let Some(m) = self.modules.get_mut(&module_id) {
            m.types.insert(name.to_string(), def_id);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn seed_opaque(
        &mut self,
        wk: WellKnown,
        module_id: ModuleId,
        name: &str,
        num_generics: usize,
        is_send: bool,
        send_conditional_params: Vec<usize>,
        has_drop: bool,
    ) {
        let def_id = wk.def_id();
        self.register_def(
            def_id,
            module_id,
            PackageId::STD,
            name,
            Vis::Pub,
            DefKind::Opaque,
            Span::DUMMY,
        );
        let mut generics = Vec::with_capacity(num_generics);
        for i in 0..num_generics {
            let tp = self.alloc_type_param();
            generics.push(HirGenericParam {
                id: tp,
                name: format!("T{i}"),
                bounds: vec![],
            });
        }
        let facts = TypeFacts {
            is_actor: false,
            can_transfer: is_send,
            is_send,
            send_conditional_params,
            can_cycle: false,
            reaches_cycle: false,
            has_drop,
            non_send_reason: (!is_send).then(|| format!("`{name}` is task-local and not `Send`")),
            cycle_path: vec![],
        };
        self.opaques.insert(
            def_id,
            OpaqueInfo {
                def_id,
                module_id,
                package_id: PackageId::STD,
                name: name.to_string(),
                vis: Vis::Pub,
                generics,
                facts: facts.clone(),
                span: Span::DUMMY,
            },
        );
        self.type_facts.insert(def_id, facts);
        if let Some(m) = self.modules.get_mut(&module_id) {
            m.types.insert(name.to_string(), def_id);
        }
    }
}
