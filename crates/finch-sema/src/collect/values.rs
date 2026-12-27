//! Primitive and container methods. Receiver parameters are bound by the checker.

use super::{
    BuiltinOwner, ELEMENT_PARAM, IntKind, Owner, ParamSummary, SemaContext, Ty, VALUE_PARAM,
    WellKnown, arg, declare, func, handle, labeled, named, placeholder, plain_enum, projection,
    scope, signature, stream,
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
        use WellKnown::{Comparable, Send};
        let array = Owner::Primitive(BuiltinOwner::Array);
        let item = placeholder(ELEMENT_PARAM, "Element");
        let items = || Ty::array(item.ty());
        let limit = || named("limit", Ty::int()).default_int(0);

        let mapped = self.type_parameter("U", &[]);
        let par_mapped = self.type_parameter("U", &[Send]);
        let ordered = self.type_parameter("U", &[Send]);
        let total = self.type_parameter("Acc", &[Send]);
        let step = |name: &str, ty: Ty| {
            named(name, ty).on_child_task(
                "`Array.parReduce` runs reduction closure concurrently across worker tasks",
            )
        };
        declare! { self, array;
            ArrayAppendingMethod "appending"(
                arg("value", item.ty()).usage(ParamSummary {
                    escapes: true,
                    retains_env_in_return: true,
                    ..ParamSummary::default()
                }),
            ) -> items();
            ArrayContainsMethod "contains"(arg("value", item.ty())) -> Ty::Bool;
            ArrayContainsWhereMethod "contains"(
                labeled("where", "predicate", func([item.ty()], Ty::Bool)),
            ) -> Ty::Bool;
            ArrayForEachMethod "forEach"(arg("body", func([item.ty()], Ty::Void))) -> Ty::Void;
            ArrayMapMethod "map"(arg("transform", func([item.ty()], mapped.ty())))
                -> Ty::array(mapped.ty()), generic([mapped]);
            ArrayParMapMethod "parMap"(
                limit(),
                arg("transform", func([item.ty()], par_mapped.ty()))
                    .on_child_task("`Array.parMap` runs transform concurrently across worker tasks"),
            ) -> Ty::array(par_mapped.ty()),
                generic([par_mapped]),
                bound(item.ty(), Send),
                spawns("Array.parMap", "`Array.parMap` spawns parallel worker tasks");
            ArrayParMapOrderedMethod "parMapOrdered"(
                limit(),
                arg("transform", func([item.ty()], ordered.ty())).on_child_task(
                    "`Array.parMapOrdered` runs transform concurrently across worker tasks",
                ),
            ) -> Ty::array(ordered.ty()),
                generic([ordered]),
                bound(item.ty(), Send),
                spawns("Array.parMapOrdered", "`Array.parMapOrdered` spawns parallel worker tasks");
            ArrayParReduceMethod "parReduce"(
                limit(),
                step("identity", func([], total.ty())),
                step("fold", func([total.ty(), item.ty()], total.ty())),
                step("merge", func([total.ty(), total.ty()], total.ty())),
            ) -> total.ty(),
                generic([total]),
                bound(item.ty(), Send),
                spawns("Array.parReduce", "`Array.parReduce` spawns parallel worker tasks");
            ArrayParEachMethod "parEach"(
                limit(),
                arg("body", func([item.ty()], Ty::Void))
                    .on_child_task("`Array.parEach` runs body concurrently across worker tasks"),
            ) -> Ty::Void,
                bound(item.ty(), Send),
                spawns("Array.parEach", "`Array.parEach` spawns parallel worker tasks");
        }

        let compact = self.type_parameter("U", &[]);
        let flat = self.type_parameter("U", &[]);
        let total = self.type_parameter("Acc", &[]);
        let key = self.type_parameter("K", &[Comparable]);
        declare! { self, array;
            ArrayFilterMethod "filter"(arg("predicate", func([item.ty()], Ty::Bool))) -> items();
            ArrayGetMethod "get"(arg("index", Ty::int())) -> Ty::optional(item.ty());
            ArraySliceMethod "slice"(arg("range", handle(WellKnown::Range, [Ty::int()]))) -> items();
            ArrayAppendingContentsOfMethod "appending"(labeled("contentsOf", "other", items()))
                -> items();
            ArrayInsertingAtMethod "inserting"(
                arg("value", item.ty()),
                labeled("at", "index", Ty::int()),
            ) -> items();
            ArrayRemovingAtMethod "removing"(labeled("at", "index", Ty::int())) -> items();
            ArrayRemovingFirstMethod "removingFirst"() -> items();
            ArrayRemovingLastMethod "removingLast"() -> items();
            ArrayReplacingAtWithMethod "replacing"(
                labeled("at", "index", Ty::int()),
                labeled("with", "value", item.ty()),
            ) -> items();
            ArrayReversedMethod "reversed"() -> items();
            ArraySortedMethod "sorted"() -> items();
            ArraySortedByMethod "sorted"(
                labeled("by", "areInIncreasingOrder", func([item.ty(), item.ty()], Ty::Bool)),
            ) -> items();
            ArraySortedByKeyMethod "sorted"(
                labeled("byKey", "key", func([item.ty()], key.ty())),
            ) -> items(), generic([key]);
            ArrayMinMethod "min"() -> Ty::optional(item.ty());
            ArrayMaxMethod "max"() -> Ty::optional(item.ty());
            ArraySumMethod "sum"() -> item.ty();
            ArrayCompactMapMethod "compactMap"(
                arg("transform", func([item.ty()], Ty::optional(compact.ty()))),
            ) -> Ty::array(compact.ty()), generic([compact]);
            ArrayFlatMapMethod "flatMap"(
                arg("transform", func([item.ty()], Ty::array(flat.ty()))),
            ) -> Ty::array(flat.ty()), generic([flat]);
            ArrayReduceMethod "reduce"(
                arg("initial", total.ty()),
                arg("combine", func([total.ty(), item.ty()], total.ty())).usage(ParamSummary {
                    feeds_result_back: true,
                    ..ParamSummary::default()
                }),
            ) -> total.ty(), generic([total]);
            ArrayEnumeratedMethod "enumerated"() -> Ty::array(Ty::tuple([Ty::int(), item.ty()]));
        }
        self.seed_search_methods(&item.ty());

        let buffered = "buffered array stream spawns a producer task";
        declare! { self, array;
            ArrayAllSatisfyMethod "allSatisfy"(arg("predicate", func([item.ty()], Ty::Bool)))
                -> Ty::Bool;
            ArrayJoinMethod "join"(arg("separator", Ty::String)) -> Ty::String;
            ArrayCursorInMethod "cursor"(labeled("in", "scope", scope()))
                -> projection(items(), WellKnown::Iterable, "Iter");
            ArrayBufferMethod "buffer"(named("capacity", Ty::int())) -> stream(item.ty()),
                bound(item.ty(), Send), spawns("Array.stream", buffered);
            ArrayLatestMethod "latest"() -> stream(item.ty()),
                bound(item.ty(), Send), spawns("Array.stream", buffered);
            ArrayStreamMethod "stream"() -> stream(item.ty()), exit_safe();
        }
    }

    fn seed_optional_methods(&mut self) {
        let value = self.enums[&WellKnown::Optional.def_id()].generics[0].clone();
        let mapped = self.type_parameter("U", &[]);
        let next = self.type_parameter("U", &[]);
        declare! { self, Owner::Primitive(BuiltinOwner::Optional);
            OptionalMapMethod "map"(
                arg("transform", func([value.ty()], mapped.ty())).at_most_once(),
            ) -> Ty::optional(mapped.ty()), generic([mapped]);
            OptionalAndThenMethod "andThen"(
                arg("next", func([value.ty()], Ty::optional(next.ty()))).at_most_once(),
            ) -> Ty::optional(next.ty()), generic([next]);
            OptionalUnwrapOrMethod "unwrapOr"(arg("fallback", value.ty())) -> value.ty();
        }
    }

    fn seed_result_methods(&mut self) {
        let generics = &self.enums[&WellKnown::Result.def_id()].generics;
        let (value, error) = (generics[0].clone(), generics[1].clone());
        let mapped = self.type_parameter("U", &[]);
        let replaced = self.type_parameter("F", &[]);
        let next = self.type_parameter("U", &[]);
        declare! { self, Owner::Primitive(BuiltinOwner::Result);
            ResultMapMethod "map"(
                arg("transform", func([value.ty()], mapped.ty())).at_most_once(),
            ) -> Ty::result(mapped.ty(), error.ty()), generic([mapped]);
            ResultMapErrorMethod "mapError"(
                arg("transform", func([error.ty()], replaced.ty())).at_most_once(),
            ) -> Ty::result(value.ty(), replaced.ty()), generic([replaced]);
            ResultAndThenMethod "andThen"(
                arg("next", func([value.ty()], Ty::result(next.ty(), error.ty()))).at_most_once(),
            ) -> Ty::result(next.ty(), error.ty()), generic([next]);
            ResultUnwrapOrMethod "unwrapOr"(arg("fallback", value.ty())) -> value.ty();
            ResultOkMethod "ok"() -> Ty::optional(value.ty());
            ResultErrMethod "err"() -> Ty::optional(error.ty());
        }
    }

    fn seed_string_methods(&mut self) {
        let count = || arg("count", Ty::int());
        let bytes = || Ty::array(Ty::u8());
        let scalar = || handle(WellKnown::UnicodeScalar, []);
        declare! { self, Owner::StaticPrimitive(BuiltinOwner::String);
            StringFromUtf8Method "fromUtf8"(arg("bytes", bytes())) -> Ty::optional(Ty::String);
            StringFromUtf8LossyMethod "fromUtf8Lossy"(arg("bytes", bytes())) -> Ty::String;
            StringFromScalarsMethod "fromScalars"(arg("scalars", Ty::array(scalar())))
                -> Ty::String;
        }
        declare! { self, Owner::Primitive(BuiltinOwner::String);
            StringNormalizedMethod "normalized"(
                arg("form", plain_enum(WellKnown::NormalizationForm)),
            ) -> Ty::String;
            StringPrefixMethod "prefix"(count()) -> Ty::String;
            StringSliceUtf8Method "slice"(
                labeled("utf8", "range", handle(WellKnown::Range, [Ty::int()])),
            ) -> Ty::optional(Ty::String);
            StringSuffixMethod "suffix"(count()) -> Ty::String;
            StringDropFirstMethod "dropFirst"(count().default_int(1)) -> Ty::String;
            StringDropLastMethod "dropLast"(count().default_int(1)) -> Ty::String;
            StringHasPrefixMethod "hasPrefix"(arg("prefix", Ty::String)) -> Ty::Bool;
            StringHasSuffixMethod "hasSuffix"(arg("suffix", Ty::String)) -> Ty::Bool;
            StringContainsMethod "contains"(arg("substring", Ty::String)) -> Ty::Bool;
            StringByteOffsetOfMethod "byteOffset"(labeled("of", "substring", Ty::String))
                -> Ty::optional(Ty::int());
            StringTrimmedMethod "trimmed"() -> Ty::String;
            StringLowercasedMethod "lowercased"() -> Ty::String;
            StringUppercasedMethod "uppercased"() -> Ty::String;
            StringReplacingMethod "replacing"(
                arg("target", Ty::String),
                labeled("with", "replacement", Ty::String),
            ) -> Ty::String;
            StringSplitSeparatorMethod "split"(named("separator", Ty::String))
                -> Ty::array(Ty::String);
            StringLinesMethod "lines"() -> Ty::array(Ty::String);
            StringRepeatingMethod "repeating"(count()) -> Ty::String;
        }
    }

    fn seed_dictionary_methods(&mut self) {
        let key = placeholder(ELEMENT_PARAM, "K");
        let value = placeholder(VALUE_PARAM, "V");
        let same = || Ty::dict(key.ty(), value.ty());
        let mapped = self.type_parameter("U", &[]);
        declare! { self, Owner::Primitive(BuiltinOwner::Dict);
            DictRemovingMethod "removing"(arg("key", key.ty())) -> same();
            DictContainsKeyMethod "containsKey"(arg("key", key.ty())) -> Ty::Bool;
            DictGetDefaultMethod "get"(
                arg("key", key.ty()),
                labeled("default", "fallback", value.ty()),
            ) -> value.ty();
            DictInsertingForKeyMethod "inserting"(
                arg("value", value.ty()),
                labeled("forKey", "key", key.ty()),
            ) -> same();
            DictMergingMethod "merging"(arg("other", same())) -> same();
            DictMergingCombineMethod "merging"(
                arg("other", same()),
                arg("combine", func([value.ty(), value.ty()], value.ty())),
            ) -> same();
            DictMapValuesMethod "mapValues"(arg("transform", func([value.ty()], mapped.ty())))
                -> Ty::dict(key.ty(), mapped.ty()), generic([mapped]);
            DictFilterMethod "filter"(arg("predicate", func([key.ty(), value.ty()], Ty::Bool)))
                -> same();
            DictKeysMethod "keys"() -> Ty::array(key.ty());
            DictValuesMethod "values"() -> Ty::array(value.ty());
        }
    }

    fn seed_set_methods(&mut self) {
        let from_item = self.type_parameter("Element", &[]);
        declare! { self, Owner::StaticPrimitive(BuiltinOwner::Set);
            SetFromMethod "from"(arg("values", Ty::array(from_item.ty())))
                -> Ty::set(from_item.ty()), generic([from_item]);
        }
        let item = placeholder(ELEMENT_PARAM, "Element");
        let same = || Ty::set(item.ty());
        declare! { self, Owner::Primitive(BuiltinOwner::Set);
            SetContainsMethod "contains"(arg("value", item.ty())) -> Ty::Bool;
            SetInsertingMethod "inserting"(arg("value", item.ty())) -> same();
            SetRemovingMethod "removing"(arg("value", item.ty())) -> same();
            SetUnionMethod "union"(arg("other", same())) -> same();
            SetIntersectionMethod "intersection"(arg("other", same())) -> same();
            SetSubtractingMethod "subtracting"(arg("other", same())) -> same();
            SetSymmetricDifferenceMethod "symmetricDifference"(arg("other", same())) -> same();
            SetIsSubsetOfMethod "isSubset"(labeled("of", "other", same())) -> Ty::Bool;
            SetIsSupersetOfMethod "isSuperset"(labeled("of", "other", same())) -> Ty::Bool;
            SetIsDisjointWithMethod "isDisjoint"(labeled("with", "other", same())) -> Ty::Bool;
            SetFilterMethod "filter"(arg("predicate", func([item.ty()], Ty::Bool))) -> same();
            SetToArrayMethod "toArray"() -> Ty::array(item.ty());
            SetStreamMethod "stream"() -> stream(item.ty()), exit_safe();
        }
    }

    fn seed_number_methods(&mut self) {
        let other = || arg("other", Ty::SelfTy);
        let checked = || Ty::optional(Ty::SelfTy);
        declare! { self, Owner::Primitive(BuiltinOwner::Int);
            IntCheckedAddMethod "checkedAdd"(other()) -> checked(), exit_safe();
            IntCheckedSubMethod "checkedSubtract"(other()) -> checked(), exit_safe();
            IntCheckedMulMethod "checkedMultiply"(other()) -> checked(), exit_safe();
            IntCheckedDivMethod "checkedDivide"(other()) -> checked(), exit_safe();
            IntSatAddMethod "saturatingAdd"(other()) -> Ty::SelfTy, exit_safe();
            IntSatSubMethod "saturatingSubtract"(other()) -> Ty::SelfTy, exit_safe();
            IntSatMulMethod "saturatingMultiply"(other()) -> Ty::SelfTy, exit_safe();
            IntSatDivMethod "saturatingDivide"(other()) -> Ty::SelfTy, exit_safe();
            IntMinMethod "min"(other()) -> Ty::SelfTy, exit_safe();
            IntMaxMethod "max"(other()) -> Ty::SelfTy, exit_safe();
            IntSatNegMethod "saturatingNegate"() -> Ty::SelfTy, exit_safe();
            IntSatAbsMethod "saturatingAbs"() -> Ty::SelfTy, exit_safe();
            IntSatPowMethod "saturatingPow"(named("exponent", Ty::Int(IntKind::UInt)))
                -> Ty::SelfTy, exit_safe();
            IntAbsMethod "abs"() -> Ty::SelfTy, exit_safe();
            IntClampedToMethod "clamped"(
                labeled("to", "range", handle(WellKnown::ClosedRange, [Ty::SelfTy])),
            ) -> Ty::SelfTy, exit_safe();
        }
        declare! { self, Owner::StaticPrimitive(BuiltinOwner::Float64);
            Float64FromBitsMethod "fromBits"(arg("bits", Ty::Int(IntKind::UInt64))) -> Ty::Float64,
                exit_safe();
        }
        declare! { self, Owner::Primitive(BuiltinOwner::Float64);
            Float64ToBitsMethod "toBits"() -> Ty::Int(IntKind::UInt64), exit_safe();
        }
    }
}
