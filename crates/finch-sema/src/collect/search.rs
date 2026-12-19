//! Search uses the same labels and bounds on arrays and raw UTF-8 bytes.
//! Positions stay in the receiver's original units, even on a bounded scan.

use super::{
    ConstValue, HirGenericParam, IntKind, Owner, SemaContext, TupleFieldTy, Ty, WellKnown, arg,
    labeled, named, signature,
};

impl SemaContext {
    pub(super) fn seed_search_methods(&mut self, element: &Ty) {
        use WellKnown::*;
        let range = Ty::well_known_opaque(Range, vec![Ty::int()]);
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
                        ("where", "predicate", Ty::func(vec![item], Ty::Bool))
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
                        Owner::Primitive("Array")
                    };
                    self.register_builtin(
                        owner,
                        signature(key, name, params, Ty::optional(Ty::int())),
                    );
                }
            }
        }
        for (bucket, key, name, ty) in [
            ("Array", ArrayFirstWhereMethod, "first", element.clone()),
            ("Array", ArrayLastWhereMethod, "last", element.clone()),
            ("String", StringFirstWhereMethod, "first", Ty::String),
            ("String", StringLastWhereMethod, "last", Ty::String),
        ] {
            self.register_builtin(
                Owner::Primitive(bucket),
                signature(
                    key,
                    name,
                    vec![labeled(
                        "where",
                        "predicate",
                        Ty::func(vec![ty.clone()], Ty::Bool),
                    )],
                    Ty::optional(ty),
                ),
            );
        }

        let array = Ty::array(element.clone());
        for (key, name, default_one) in [
            (ArrayPrefixMethod, "prefix", false),
            (ArraySuffixMethod, "suffix", false),
            (ArrayDropFirstMethod, "dropFirst", true),
            (ArrayDropLastMethod, "dropLast", true),
        ] {
            let default = default_one.then_some(ConstValue::Int {
                kind: IntKind::Int,
                value: 1,
            });
            self.register_builtin(
                Owner::Primitive("Array"),
                signature(
                    key,
                    name,
                    vec![arg("count", Ty::int()).default(default)],
                    array.clone(),
                ),
            );
        }
        for (key, name) in [
            (ArrayHasPrefixMethod, "hasPrefix"),
            (ArrayHasSuffixMethod, "hasSuffix"),
        ] {
            self.register_builtin(
                Owner::Primitive("Array"),
                signature(key, name, vec![arg("other", array.clone())], Ty::Bool),
            );
        }
        for (key, name) in [
            (ArraySplitOnceMethod, "splitOnce"),
            (ArraySplitLastMethod, "splitLast"),
        ] {
            let pair = Ty::Tuple(vec![
                TupleFieldTy {
                    label: None,
                    ty: array.clone()
                };
                2
            ]);
            self.register_builtin(
                Owner::Primitive("Array"),
                signature(
                    key,
                    name,
                    vec![named("separator", element.clone())],
                    Ty::optional(pair),
                ),
            );
        }

        for (key, name, bounded) in [
            (StringByteOffsetOfInMethod, "byteOffset", true),
            (StringLastByteOffsetOfMethod, "lastByteOffset", false),
            (StringLastByteOffsetOfInMethod, "lastByteOffset", true),
        ] {
            let mut params = vec![labeled("of", "substring", Ty::String)];
            if bounded {
                params.push(labeled("in", "range", range.clone()));
            }
            self.register_builtin(
                Owner::Primitive("String"),
                signature(key, name, params, Ty::optional(Ty::int())),
            );
        }
        self.register_builtin(
            Owner::Primitive("String"),
            signature(
                StringFilterMethod,
                "filter",
                vec![arg("predicate", Ty::func(vec![Ty::String], Ty::Bool))],
                Ty::String,
            ),
        );
        let id = self.alloc_type_param();
        let item = Ty::Param {
            id,
            name: "U".into(),
        };
        self.register_builtin(
            Owner::Primitive("String"),
            signature(
                StringMapMethod,
                "map",
                vec![arg("transform", Ty::func(vec![Ty::String], item.clone()))],
                Ty::array(item),
            )
            .generic(vec![HirGenericParam {
                id,
                name: "U".into(),
                bounds: vec![],
            }]),
        );
        self.register_builtin(
            Owner::Primitive("String"),
            signature(StringSortedMethod, "sorted", vec![], Ty::array(Ty::String)),
        );
        self.register_builtin(
            Owner::Primitive("String"),
            signature(
                StringSortedByMethod,
                "sorted",
                vec![labeled(
                    "by",
                    "areInIncreasingOrder",
                    Ty::func(vec![Ty::String, Ty::String], Ty::Bool),
                )],
                Ty::array(Ty::String),
            ),
        );
    }
}
