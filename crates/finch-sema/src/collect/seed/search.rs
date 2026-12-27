//! Search uses the same labels and bounds on arrays and raw UTF-8 bytes.
//! Positions stay in the receiver's original units, even on a bounded scan.

use super::builtin::{Owner, arg, declare, func, handle, labeled, named, signature};
use crate::collect::SemaContext;
use crate::hir::Implicit;
use crate::ids::WellKnown;
use crate::ty::{BuiltinOwner, Ty};

impl SemaContext {
    pub(super) fn seed_search_methods(&mut self, element: &Ty) {
        use WellKnown::*;
        let range = handle(Range, [Ty::int()]);
        for (name, of, of_in, predicate, predicate_in) in [
            (
                "firstIndex",
                [ArrayFirstIndexOfMethod, Utf8ViewFirstIndexOfMethod],
                [ArrayFirstIndexOfInMethod, Utf8ViewFirstIndexOfInMethod],
                [ArrayFirstIndexWhereMethod, Utf8ViewFirstIndexWhereMethod],
                [
                    ArrayFirstIndexWhereInMethod,
                    Utf8ViewFirstIndexWhereInMethod,
                ],
            ),
            (
                "lastIndex",
                [ArrayLastIndexOfMethod, Utf8ViewLastIndexOfMethod],
                [ArrayLastIndexOfInMethod, Utf8ViewLastIndexOfInMethod],
                [ArrayLastIndexWhereMethod, Utf8ViewLastIndexWhereMethod],
                [ArrayLastIndexWhereInMethod, Utf8ViewLastIndexWhereInMethod],
            ),
        ] {
            for (keys, by_test, bounded) in [
                (of, false, false),
                (of_in, false, true),
                (predicate, true, false),
                (predicate_in, true, true),
            ] {
                for (key, item, view) in
                    [(keys[0], element.clone(), false), (keys[1], Ty::u8(), true)]
                {
                    let (label, param, ty) = if by_test {
                        ("where", "predicate", func([item], Ty::Bool))
                    } else {
                        ("of", "value", item)
                    };
                    let mut params = vec![labeled(label, param, ty)];
                    if bounded {
                        params.push(labeled("in", "range", range.clone()));
                    }
                    let owner = if view {
                        Owner::Method(Utf8View)
                    } else {
                        Owner::Primitive(BuiltinOwner::Array)
                    };
                    let row = signature(key.def_id(), name, params, Ty::optional(Ty::int()));
                    let row = if by_test {
                        row
                    } else {
                        row.implicit(Implicit::EqualItem)
                    };
                    self.register_builtin(owner, row);
                }
            }
        }
        let test = || labeled("where", "predicate", func([element.clone()], Ty::Bool));
        let text_test = || labeled("where", "predicate", func([Ty::String], Ty::Bool));
        let items = || Ty::array(element.clone());
        let count = || arg("count", Ty::int());
        let halves = || Ty::optional(Ty::tuple([items(), items()]));
        declare! { self, Owner::Primitive(BuiltinOwner::Array);
            ArrayFirstWhereMethod "first"(test()) -> Ty::optional(element.clone());
            ArrayLastWhereMethod "last"(test()) -> Ty::optional(element.clone());
            ArrayPrefixMethod "prefix"(count()) -> items();
            ArraySuffixMethod "suffix"(count()) -> items();
            ArrayDropFirstMethod "dropFirst"(count().default_int(1)) -> items();
            ArrayDropLastMethod "dropLast"(count().default_int(1)) -> items();
            ArrayHasPrefixMethod "hasPrefix"(arg("other", items())) -> Ty::Bool,
                implicit(Implicit::EqualItem);
            ArrayHasSuffixMethod "hasSuffix"(arg("other", items())) -> Ty::Bool,
                implicit(Implicit::EqualItem);
            ArraySplitOnceMethod "splitOnce"(named("separator", element.clone())) -> halves(),
                implicit(Implicit::EqualItem);
            ArraySplitLastMethod "splitLast"(named("separator", element.clone())) -> halves(),
                implicit(Implicit::EqualItem);
        }

        let mapped = self.type_parameter("U", &[]);
        let offset = || Ty::optional(Ty::int());
        let substring = || labeled("of", "substring", Ty::String);
        let within = || labeled("in", "range", range.clone());
        declare! { self, Owner::Primitive(BuiltinOwner::String);
            StringFirstWhereMethod "first"(text_test()) -> Ty::optional(Ty::String);
            StringLastWhereMethod "last"(text_test()) -> Ty::optional(Ty::String);
            StringByteOffsetOfInMethod "byteOffset"(substring(), within()) -> offset();
            StringLastByteOffsetOfMethod "lastByteOffset"(substring()) -> offset();
            StringLastByteOffsetOfInMethod "lastByteOffset"(substring(), within()) -> offset();
            StringFilterMethod "filter"(arg("predicate", func([Ty::String], Ty::Bool)))
                -> Ty::String;
            StringMapMethod "map"(arg("transform", func([Ty::String], mapped.ty())))
                -> Ty::array(mapped.ty()), generic([mapped]);
            StringSortedMethod "sorted"() -> Ty::array(Ty::String);
            StringSortedByMethod "sorted"(
                labeled("by", "areInIncreasingOrder", func([Ty::String, Ty::String], Ty::Bool)),
            ) -> Ty::array(Ty::String);
        }
    }
}
