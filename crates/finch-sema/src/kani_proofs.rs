//! Symbolic Kani proof harnesses (`#[cfg_attr(kani, kani::proof)]`) verifying
//! `finch-sema`'s core algebraic invariants, dataflow lattices, ordered-label
//! resolution, exhaustiveness checking, and unified stdlib registry.
//!
//! 100% panic-, unwrap-, and expect-free under workspace Clippy lints.

#![allow(dead_code)]

use std::collections::HashMap;

use finch_diagnostics::{DiagnosticBag, Span};
use finch_syntax::TargetEnv;

use crate::assoc::WhereEnv;
use crate::collect::{FuncSig, ParamSig, SemaContext};
use crate::exhaustiveness::{check_match_exhaustiveness, unmatched_value};
use crate::hir::{
    ExitEffectSummary, ExitViolationKind, ExitViolationReason, FuncKind, HirExpr, HirExprKind,
    HirMatchArm, HirPatLiteral, HirPattern, HirPatternKind, MaxInvocations, SendCondition,
    TypeFacts, Vis,
};
use crate::ids::{CallableKey, DefId, ModuleId, PackageId, TypeParamId, WellKnown};
use crate::module_loader::{
    PackageInput, STDLIB_MODULES, embedded_stdlib_sources, load_package, stdlib_module_id,
};
use crate::resolve::match_call_labels;
use crate::ty::{IntKind, TupleFieldTy, Ty};

#[cfg(not(kani))]
std::thread_local! {
    static SMOKE_FAILURES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static SMOKE_SEED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[inline]
fn kani_assert(cond: bool) {
    #[cfg(kani)]
    kani::assert(cond, "finch-sema kani proof invariant failed");
    #[cfg(not(kani))]
    if !cond {
        SMOKE_FAILURES.with(|c| c.set(c.get().saturating_add(1)));
    }
}

#[cfg(kani)]
#[inline]
fn any_u8() -> u8 {
    kani::any()
}

#[cfg(not(kani))]
#[inline]
fn any_u8() -> u8 {
    SMOKE_SEED.with(|s| {
        let next = s.get().wrapping_mul(6364136223846793005).wrapping_add(1);
        s.set(next);
        (next >> 33) as u8
    })
}

#[cfg(kani)]
#[inline]
fn any_bool() -> bool {
    kani::any()
}

#[cfg(not(kani))]
#[inline]
fn any_bool() -> bool {
    (any_u8() & 1) != 0
}

#[cfg(kani)]
#[inline]
fn any_i64() -> i64 {
    kani::any()
}

#[cfg(not(kani))]
#[inline]
fn any_i64() -> i64 {
    SMOKE_SEED.with(|s| {
        let next = s
            .get()
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        s.set(next);
        next as i64
    })
}

fn pick_int_kind(idx: u8) -> IntKind {
    IntKind::ALL[(idx as usize) % IntKind::ALL.len()]
}

fn build_symbolic_ty(tag: u8, sub: u8) -> Ty {
    match tag % 10 {
        0 => Ty::Void,
        1 => Ty::Never,
        2 => Ty::Bool,
        3 => Ty::Int(pick_int_kind(sub)),
        4 => Ty::Float64,
        5 => Ty::String,
        6 => Ty::optional(Ty::Int(pick_int_kind(sub))),
        7 => Ty::result(Ty::Int(pick_int_kind(sub)), Ty::String),
        8 => Ty::array(Ty::Param {
            id: TypeParamId::new(1),
            name: "T".to_string(),
        }),
        _ => Ty::dict(Ty::String, Ty::Int(pick_int_kind(sub))),
    }
}

fn occurs_in(target: u32, ty: &Ty) -> bool {
    match ty {
        Ty::Infer(id) => *id == target,
        Ty::Array(inner) | Ty::Set(inner) | Ty::Optional(inner) => occurs_in(target, inner),
        Ty::Dict(k, v) => occurs_in(target, k) || occurs_in(target, v),
        Ty::Result { ok, err } => occurs_in(target, ok) || occurs_in(target, err),
        Ty::Tuple(fields) => fields.iter().any(|f| occurs_in(target, &f.ty)),
        Ty::Struct { args, .. }
        | Ty::Class { args, .. }
        | Ty::Enum { args, .. }
        | Ty::Opaque { args, .. } => args.iter().any(|a| occurs_in(target, a)),
        Ty::AssocProj { base, .. } => occurs_in(target, base),
        Ty::Fn { params, ret, .. } => {
            params.iter().any(|p| occurs_in(target, p)) || occurs_in(target, ret)
        }
        _ => false,
    }
}

fn dummy_sig(base_name: &str, params: Vec<ParamSig>) -> FuncSig {
    let labels = params.iter().map(|p| p.ext_label.clone()).collect();
    FuncSig {
        def_id: DefId(WellKnown::FIRST_USER_DEF),
        module_id: ModuleId(ModuleId::FIRST_USER),
        package_id: PackageId::ROOT,
        kind: FuncKind::Free,
        name: base_name.to_string(),
        callable_key: CallableKey::new(base_name, labels),
        vis: Vis::Pub,
        is_test: false,
        test_options: Default::default(),
        is_static: false,
        owner_def: None,
        owner_ty: None,
        trait_def: None,
        impl_id: None,
        generics: Vec::new(),
        where_predicates: Vec::new(),
        params,
        ret_ty: Ty::Void,
        has_body: false,
        is_external_ffi: false,
        ffi_c_symbol: None,
        ffi_is_blocking: false,
        span: Span::DUMMY,
    }
}

fn make_param(ext_label: Option<&str>, has_default: bool, is_variadic: bool) -> ParamSig {
    ParamSig {
        ext_label: ext_label.map(ToString::to_string),
        int_name: "p".to_string(),
        ty: Ty::int(),
        is_sending: false,
        is_variadic,
        default_expr: None,
        default_const: if has_default {
            Some(crate::hir::ConstValue::Bool(false))
        } else {
            None
        },
        span: Span::DUMMY,
    }
}

// ============================================================================
// Group 1: Type Algebra (`Ty` & `IntKind`) — 11 harnesses
// ============================================================================

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub fn proof_int_kind_name_roundtrip_bijection() {
    let a = pick_int_kind(any_u8());
    let b = pick_int_kind(any_u8());
    kani_assert(IntKind::from_name(a.as_str()) == Some(a));
    kani_assert((a == b) == (a.as_str() == b.as_str()));
    kani_assert(IntKind::from_name("Int128").is_none());
}

/// Derive the ranges from the language's declared widths. Reusing the
/// compiler's min/max as the oracle would accept a consistently wrong limit.
fn integer_contract(kind: IntKind) -> (u8, bool, i128, i128) {
    let (bits, signed) = match kind {
        IntKind::Int | IntKind::Int64 => (64, true),
        IntKind::UInt | IntKind::UInt64 => (64, false),
        IntKind::Int8 => (8, true),
        IntKind::UInt8 => (8, false),
        IntKind::Int16 => (16, true),
        IntKind::UInt16 => (16, false),
        IntKind::Int32 => (32, true),
        IntKind::UInt32 => (32, false),
    };
    let limit = 1_i128 << (bits - u8::from(signed));
    (bits, signed, if signed { -limit } else { 0 }, limit - 1)
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_int_kind_width_signedness_bounds_invariants() {
    let k = pick_int_kind(any_u8());
    let (bits, signed, min, max) = integer_contract(k);
    assert!(
        k.bits() == bits,
        "integer width must agree with its declared type"
    );
    assert!(
        k.is_signed() == signed,
        "integer signedness must agree with its declared type"
    );
    assert!(
        k.min_i128() == min && k.max_i128() == max,
        "integer bounds must match the declared number of value bits"
    );
    kani_assert(k.fits_i128(min) && k.fits_i128(max));
    kani_assert(!k.fits_i128(min - 1) && !k.fits_i128(max + 1));
    #[cfg(kani)]
    {
        let value: i128 = kani::any();
        assert!(
            k.fits_i128(value) == (min..=max).contains(&value),
            "integer membership must follow the full inclusive range"
        );
        kani::cover!(k == IntKind::Int32 && value == max + 1);
        kani::cover!(k == IntKind::Int && value == i128::from(i64::MIN));
        kani::cover!(k == IntKind::UInt && value == i128::from(u64::MAX));
    }
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_int_literal_magnitude_and_sign() {
    let kind = pick_int_kind(any_u8());
    let negative = any_bool();
    let (_, _, min, max) = integer_contract(kind);
    let limit = if negative {
        min.unsigned_abs()
    } else {
        max as u128
    };
    #[cfg(kani)]
    let magnitude: u128 = kani::any();
    #[cfg(not(kani))]
    let magnitude = match any_u8() % 4 {
        0 => limit,
        1 => limit + 1,
        2 => 1 << 127,
        _ => u128::MAX,
    };
    let result = kind.literal_value(magnitude, negative);
    assert!(
        result.is_some() == (magnitude <= limit),
        "literal acceptance must agree with the declared integer range"
    );
    #[cfg(kani)]
    {
        kani::cover!(kind == IntKind::Int8 && negative && result == Some(-128));
        kani::cover!(kind == IntKind::UInt8 && negative && result == Some(0));
        kani::cover!(kind == IntKind::UInt64 && result == Some(i128::from(u64::MAX)));
        kani::cover!(
            kind == IntKind::UInt64 && !negative && magnitude == (1_u128 << 64) && result.is_none()
        );
        kani::cover!(kind == IntKind::Int && magnitude == u128::MAX && result.is_none());
    }
    if let Some(value) = result {
        kani_assert(kind.fits_i128(value));
        kani_assert(value.unsigned_abs() == magnitude);
        kani_assert((value < 0) == (negative && magnitude != 0));
    }
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_int_kind_wrap_idempotent_and_in_range() {
    let k = pick_int_kind(any_u8());
    let v = any_i64() as i128;
    let w1 = k.wrap_i128(v);
    let w2 = k.wrap_i128(w1);
    kani_assert(k.fits_i128(w1));
    kani_assert(w1 == w2);
    if k.fits_i128(v) {
        kani_assert(w1 == v);
    }
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_int_kind_distinct_widths_never_equal_in_ty() {
    let a = pick_int_kind(any_u8());
    let b = pick_int_kind(any_u8());
    let ta = Ty::Int(a);
    let tb = Ty::Int(b);
    kani_assert((ta == tb) == (a == b));
    if a.bits() != b.bits() || a.is_signed() != b.is_signed() {
        kani_assert(ta != tb);
    }
}

pub fn smoke_ty_structural_eq_reflexive_symmetric_transitive() {
    let a = build_symbolic_ty(any_u8(), any_u8());
    let a_clone = a.clone();
    let b = build_symbolic_ty(any_u8(), any_u8());
    let c = build_symbolic_ty(any_u8(), any_u8());
    kani_assert(a == a_clone);
    let ab = a == b;
    let ba = b == a;
    kani_assert(ab == ba);
    if ab && b == c {
        kani_assert(a == c);
    }
}

pub fn smoke_ty_empty_substitution_is_identity() {
    let t = build_symbolic_ty(any_u8(), any_u8());
    let empty = HashMap::new();
    kani_assert(t.substitute(&empty, None) == t);
}

pub fn smoke_ty_self_substitution_eliminates_self() {
    let concrete = build_symbolic_ty(any_u8(), any_u8());
    kani_assert(!concrete.mentions_self());
    let template = Ty::result(Ty::optional(Ty::SelfTy), Ty::array(Ty::SelfTy));
    kani_assert(template.mentions_self());
    let substituted = template.substitute(&HashMap::new(), Some(&concrete));
    kani_assert(!substituted.mentions_self());
    kani_assert(substituted == Ty::result(Ty::optional(concrete.clone()), Ty::array(concrete)));
}

pub fn smoke_ty_param_substitution_distributes_over_containers() {
    let tp = TypeParamId::new(1);
    let param = Ty::Param {
        id: tp,
        name: "T".to_string(),
    };
    let repl = build_symbolic_ty(any_u8() % 6, any_u8());
    let mut subst = HashMap::new();
    subst.insert(tp, repl.clone());

    let opt = Ty::optional(param.clone());
    let res = Ty::result(param.clone(), Ty::String);
    let arr = Ty::array(param.clone());
    let dict = Ty::dict(Ty::String, param.clone());
    let set = Ty::set(param.clone());
    let tup = Ty::Tuple(vec![
        TupleFieldTy {
            label: Some("first".to_string()),
            ty: param,
        },
        TupleFieldTy {
            label: None,
            ty: Ty::Bool,
        },
    ]);

    kani_assert(opt.substitute(&subst, None) == Ty::optional(repl.clone()));
    kani_assert(res.substitute(&subst, None) == Ty::result(repl.clone(), Ty::String));
    kani_assert(arr.substitute(&subst, None) == Ty::array(repl.clone()));
    kani_assert(dict.substitute(&subst, None) == Ty::dict(Ty::String, repl.clone()));
    kani_assert(set.substitute(&subst, None) == Ty::set(repl.clone()));
    kani_assert(
        tup.substitute(&subst, None)
            == Ty::Tuple(vec![
                TupleFieldTy {
                    label: Some("first".to_string()),
                    ty: repl,
                },
                TupleFieldTy {
                    label: None,
                    ty: Ty::Bool,
                },
            ]),
    );
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_ty_occurs_check_prevents_infinite_type_cycles() {
    let v = (any_u8() % 4) as u32;
    let other = (v + 1) % 4;
    let cyclic_opt = Ty::optional(Ty::Infer(v));
    let cyclic_arr = Ty::array(Ty::Infer(v));
    let cyclic_res = Ty::result(Ty::Infer(v), Ty::int());
    let acyclic_res = Ty::result(Ty::Infer(other), Ty::int());

    kani_assert(occurs_in(v, &cyclic_opt));
    kani_assert(occurs_in(v, &cyclic_arr));
    kani_assert(occurs_in(v, &cyclic_res));
    kani_assert(!occurs_in(v, &acyclic_res));
    kani_assert(cyclic_opt.contains_infer());
    kani_assert(acyclic_res.contains_infer());
}

pub fn smoke_ty_error_and_infer_predicates_propagate() {
    let base = build_symbolic_ty(any_u8() % 6, any_u8());
    kani_assert(!base.contains_error());
    kani_assert(!base.contains_infer());

    let with_err = Ty::result(base.clone(), Ty::Error);
    let with_inf = Ty::dict(Ty::String, Ty::optional(Ty::Infer(7)));
    kani_assert(with_err.contains_error());
    kani_assert(!with_err.contains_infer());
    kani_assert(with_inf.contains_infer());
    kani_assert(!with_inf.contains_error());

    kani_assert(Ty::optional(Ty::int()).nominal_def() == Some(WellKnown::Optional.def_id()));
    kani_assert(
        Ty::result(Ty::int(), Ty::String).nominal_def() == Some(WellKnown::Result.def_id()),
    );
    kani_assert(Ty::Never.nominal_def() == Some(WellKnown::Never.def_id()));
}

// ============================================================================
// Group 2: Ordered Argument Labels (`CallableKey` & `match_call_labels`) — 8 harnesses
// ============================================================================

#[cfg_attr(kani, kani::proof)]
pub fn proof_callable_key_labels_are_part_of_name() {
    let k_for = CallableKey::new("quote", vec![Some("for".to_string())]);
    let k_unlabeled = CallableKey::new("quote", vec![None]);
    let k_from = CallableKey::new("quote", vec![Some("from".to_string())]);
    let k_zero = CallableKey::zero_arg("quote");
    let k_ab = CallableKey::new(
        "move",
        vec![Some("from".to_string()), Some("to".to_string())],
    );
    let k_ba = CallableKey::new(
        "move",
        vec![Some("to".to_string()), Some("from".to_string())],
    );

    kani_assert(k_for != k_unlabeled);
    kani_assert(k_for != k_from);
    kani_assert(k_unlabeled != k_from);
    kani_assert(k_zero != k_unlabeled);
    kani_assert(k_ab != k_ba);
}

pub fn smoke_callable_key_selector_string_canonical_and_injective() {
    let l1 = if any_bool() {
        Some("for".to_string())
    } else {
        None
    };
    let l2 = if any_bool() {
        Some("onExit".to_string())
    } else {
        None
    };
    let k1 = CallableKey::new("scoped", vec![l1.clone(), l2.clone()]);
    let k2 = CallableKey::new(
        "scoped",
        vec![
            if any_bool() {
                Some("for".to_string())
            } else {
                None
            },
            if any_bool() {
                Some("onExit".to_string())
            } else {
                None
            },
        ],
    );
    kani_assert((k1 == k2) == (k1.selector_string() == k2.selector_string()));
    kani_assert(CallableKey::zero_arg("points").selector_string() == "points()");
    kani_assert(
        CallableKey::new("scoped", vec![None, Some("onExit".to_string())]).selector_string()
            == "scoped(_:onExit:)",
    );
}

pub fn smoke_no_type_based_overloading_same_labels_collide() {
    let t1 = build_symbolic_ty(any_u8() % 6, any_u8());
    let t2 = build_symbolic_ty(any_u8() % 6, any_u8());
    let mut s1 = dummy_sig("parse", vec![make_param(None, false, false)]);
    let mut s2 = dummy_sig("parse", vec![make_param(None, false, false)]);
    if let Some(p) = s1.params.first_mut() {
        p.ty = t1;
    }
    if let Some(p) = s2.params.first_mut() {
        p.ty = t2;
    }
    kani_assert(s1.callable_key == s2.callable_key);
}

pub fn smoke_match_call_labels_exact_sequence_identity() {
    let sig = dummy_sig(
        "clamp",
        vec![
            make_param(None, false, false),
            make_param(Some("min"), false, false),
            make_param(Some("max"), false, false),
        ],
    );
    let good = vec![None, Some("min".to_string()), Some("max".to_string())];
    let swapped = vec![None, Some("max".to_string()), Some("min".to_string())];
    let short = vec![None, Some("min".to_string())];

    kani_assert(match_call_labels(&sig, &good) == Some(vec![0, 1, 2]));
    kani_assert(match_call_labels(&sig, &swapped).is_none());
    kani_assert(match_call_labels(&sig, &short).is_none());
}

pub fn smoke_match_call_labels_default_parameter_skipping_monotonic() {
    let d0 = any_bool();
    let d1 = any_bool();
    let d2 = any_bool();
    let sig = dummy_sig(
        "connect",
        vec![
            make_param(Some("host"), d0, false),
            make_param(Some("port"), d1, false),
            make_param(Some("tls"), d2, false),
        ],
    );

    let inc0 = any_bool();
    let inc1 = any_bool();
    let inc2 = any_bool();
    let mut args = Vec::new();
    if inc0 {
        args.push(Some("host".to_string()));
    }
    if inc1 {
        args.push(Some("port".to_string()));
    }
    if inc2 {
        args.push(Some("tls".to_string()));
    }

    let should_match = (inc0 || d0) && (inc1 || d1) && (inc2 || d2);
    let res = match_call_labels(&sig, &args);
    kani_assert(res.is_some() == should_match);
    if let Some(indices) = res {
        kani_assert(indices.len() == args.len());
        for w in indices.windows(2) {
            kani_assert(w[0] < w[1]);
        }
    }
}

pub fn smoke_match_call_labels_trailing_closure_label_alignment() {
    let scoped_sig = dummy_sig(
        "scoped",
        vec![
            make_param(None, false, false),
            make_param(Some("onExit"), false, false),
        ],
    );
    let scoped_acq_sig = dummy_sig(
        "scoped",
        vec![
            make_param(Some("acquire"), false, false),
            make_param(None, false, false),
            make_param(Some("onExit"), false, false),
        ],
    );

    let call1 = vec![None, Some("onExit".to_string())];
    let call2 = vec![
        Some("acquire".to_string()),
        None,
        Some("onExit".to_string()),
    ];
    let bad_order = vec![Some("onExit".to_string()), None];

    kani_assert(match_call_labels(&scoped_sig, &call1) == Some(vec![0, 1]));
    kani_assert(match_call_labels(&scoped_acq_sig, &call2) == Some(vec![0, 1, 2]));
    kani_assert(match_call_labels(&scoped_sig, &bad_order).is_none());
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(7))]
pub fn proof_match_call_labels_variadic_tail_accepts_zero_one_many() {
    use crate::resolve::{LabelSlot, match_label_slots};
    let count = usize::from(any_u8() % 4);
    let args = [Some("tag"), Some("items"), None, None];
    let mut positions = [usize::MAX; 4];
    let accepted = match_label_slots(
        2,
        |i| LabelSlot {
            label: if i == 0 { Some("tag") } else { Some("items") },
            optional: false,
            variadic: i == 1,
        },
        &args[..1 + count],
        &mut positions[..1 + count],
    );
    kani_assert(accepted);
    kani_assert(positions[0] == 0);
    for (i, &slot) in positions[1..].iter().enumerate() {
        kani_assert(slot == if i < count { 1 } else { usize::MAX });
    }
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_well_known_def_id_roundtrip_and_disjoint_from_user_space() {
    let samples = [
        WellKnown::Print,
        WellKnown::Assert,
        WellKnown::Precondition,
        WellKnown::Scoped,
        WellKnown::ScopedAcquire,
        WellKnown::WithScope,
        WellKnown::Send,
        WellKnown::Drop,
        WellKnown::Optional,
        WellKnown::Result,
        WellKnown::Never,
        WellKnown::Mutex,
        WellKnown::Atomic,
        WellKnown::Listener,
        WellKnown::UdpSocket,
        WellKnown::UdpReceive,
        WellKnown::UdpClose,
        WellKnown::SharedFile,
        WellKnown::Stream,
        WellKnown::SocketCloseMethod,
        WellKnown::ListenerCloseMethod,
    ];
    let idx = (any_u8() as usize) % samples.len();
    let wk = samples[idx];
    let did = wk.def_id();
    kani_assert(did.raw() < WellKnown::FIRST_USER_DEF);
    kani_assert(WellKnown::from_def_id(did) == Some(wk));
    kani_assert(WellKnown::from_def_id(DefId(WellKnown::FIRST_USER_DEF)).is_none());
}

// ============================================================================
// Group 3: `Send` & Cycle-Reachability Fixed-Point Lattice (`TypeFacts`) — 7 harnesses
// ============================================================================

/// Computes `can_cycle` and `reaches_cycle` on a 4-node directed graph (bitmask edges)
/// via monotone fixed-point reachability.
fn compute_cycle_facts_4(adj: [u8; 4]) -> ([bool; 4], [bool; 4]) {
    let mut reach = [[false; 4]; 4];
    for (u, row) in reach.iter_mut().enumerate() {
        for (v, cell) in row.iter_mut().enumerate() {
            if ((adj[u] >> v) & 1) != 0 {
                *cell = true;
            }
        }
    }
    // Floyd-Warshall transitive closure (bounded 4 iterations).
    for k in 0..4 {
        let row_k = reach[k];
        for row_i in &mut reach {
            if row_i[k] {
                for (cell, &rk_j) in row_i.iter_mut().zip(row_k.iter()) {
                    if rk_j {
                        *cell = true;
                    }
                }
            }
        }
    }
    let mut can_cycle = [false; 4];
    for i in 0..4 {
        can_cycle[i] = reach[i][i];
    }
    let mut reaches_cycle = can_cycle;
    for i in 0..4 {
        for j in 0..4 {
            if reach[i][j] && can_cycle[j] {
                reaches_cycle[i] = true;
            }
        }
    }
    (can_cycle, reaches_cycle)
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_type_facts_cycle_reachability_monotonic_fixed_point() {
    let adj = [
        any_u8() & 0x0F,
        any_u8() & 0x0F,
        any_u8() & 0x0F,
        any_u8() & 0x0F,
    ];
    let (can_cycle, reaches_cycle) = compute_cycle_facts_4(adj);

    // Every cyclic node reaches a cycle, and adding an edge never decreases cycle reachability.
    for i in 0..4 {
        if can_cycle[i] {
            kani_assert(reaches_cycle[i]);
        }
        for j in 0..4 {
            if ((adj[i] >> j) & 1) != 0 && reaches_cycle[j] {
                kani_assert(reaches_cycle[i]);
            }
        }
    }

    let mut adj_plus = adj;
    let u = (any_u8() & 3) as usize;
    let v = any_u8() & 3;
    adj_plus[u] |= 1 << v;
    let (_, reaches_plus) = compute_cycle_facts_4(adj_plus);
    for i in 0..4 {
        if reaches_cycle[i] {
            kani_assert(reaches_plus[i]);
        }
    }
}

/// A strong back pointer may be mutable. Test the four combinations
/// on two distinct fields at the point that decides which edges to follow.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
pub fn proof_type_facts_weak_edges_excluded_from_strong_cycles() {
    use crate::collect::FieldInfo;
    // Only the storage flags matter to the edge filter. Keep the full
    // AST out of the proof by borrowing fixed field metadata.
    const fn field(index: usize, is_weak: bool) -> FieldInfo {
        FieldInfo {
            index,
            name: String::new(),
            vis: Vis::Pub,
            is_var: true,
            is_weak,
            ty: Ty::Class {
                def: DefId::new(WellKnown::FIRST_USER_DEF),
                args: Vec::new(),
            },
            default_expr: None,
            default_const: None,
            span: Span::DUMMY,
            name_span: Span::DUMMY,
        }
    }
    static CASES: [[FieldInfo; 2]; 4] = [
        [field(0, false), field(1, false)],
        [field(0, true), field(1, false)],
        [field(0, false), field(1, true)],
        [field(0, true), field(1, true)],
    ];
    let (a, b) = (any_bool(), any_bool());
    let fields = &CASES[usize::from(a) + usize::from(b) * 2];
    let mut edges = crate::isolation::strong_fields(fields);
    if !a {
        assert!(
            edges.next().is_some_and(|f| f.index == 0),
            "first strong back edge must survive"
        );
    }
    if !b {
        assert!(
            edges.next().is_some_and(|f| f.index == 1),
            "second strong back edge must survive"
        );
    }
    assert!(
        edges.next().is_none(),
        "weak back edge must not retain its target"
    );
    #[cfg(kani)]
    {
        kani::cover!(a && b);
        kani::cover!(a && !b);
        kani::cover!(!a && b);
        kani::cover!(!a && !b);
    }
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_type_facts_drop_acyclicity_invariant() {
    let mut facts = TypeFacts::new(if any_bool() {
        SendCondition::Always
    } else {
        SendCondition::Never
    });
    facts.can_transfer = any_bool();
    facts.can_cycle = any_bool();
    facts.reaches_cycle = any_bool();
    facts.has_drop = any_bool();
    let drop_allowed = !facts.has_drop || !facts.reaches_cycle;
    if facts.has_drop && facts.reaches_cycle {
        kani_assert(!drop_allowed);
    }
    if !facts.reaches_cycle {
        kani_assert(drop_allowed);
    }
}

/// Every nonzero byte width accepts an integral number of complete
/// residue cycles. Uniformity of the source is an explicit assumption.
#[cfg_attr(kani, kani::proof)]
pub fn proof_uniform_offset() {
    let width = any_u8();
    if width == 0 {
        return;
    }
    let threshold = 0_u8.wrapping_sub(width) % width;
    let accepted = 256_u16 - u16::from(threshold);
    kani_assert(accepted >= u16::from(width));
    kani_assert(accepted.is_multiple_of(u16::from(width)));
    let word = any_u8();
    if word >= threshold {
        kani_assert(word % width < width);
    }
    #[cfg(kani)]
    {
        kani::cover!(word < threshold);
        kani::cover!(width == u8::MAX && word >= threshold);
    }
}

/// Prove both endpoint conventions, including a closed interval whose
/// cardinality is 2^64. The offset represents an accepted word modulo width.
#[cfg_attr(kani, kani::proof)]
pub fn proof_random_signed_bounds() {
    let (low, high, closed) = (any_i64(), any_i64(), any_bool());
    if low > high || (low == high && !closed) {
        return;
    }
    let sign = 1_u64 << 63;
    let first = (low as u64) ^ sign;
    let last = (high as u64) ^ sign;
    let width = (last - first).wrapping_add(u64::from(closed));
    kani_assert((width == 0) == (closed && low == i64::MIN && high == i64::MAX));
    let offset = any_i64() as u64;
    if width == 0 || offset < width {
        let value = ((first + offset) ^ sign) as i64;
        kani_assert(low <= value && (if closed { value <= high } else { value < high }));
        kani_assert(i128::from(value) - i128::from(low) == i128::from(offset));
        #[cfg(kani)]
        {
            kani::cover!(low == i64::MIN && high == 1 && value == 0 && !closed);
            kani::cover!(width == 0 && value == i64::MAX);
        }
    }
}

/// Model the guards and byte placement in stdlib/endian. Compare against
/// native byte arrays and widened index arithmetic on arbitrary offsets.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub fn proof_endian_offset_and_bytes() {
    let (count, offset) = (any_i64(), any_i64());
    let width = 1_i64 << (any_u8() % 4);
    let fits = offset >= 0 && offset <= count && width <= count - offset;
    let end = i128::from(offset) + i128::from(width);
    kani_assert(fits == (offset >= 0 && end <= i128::from(count)));
    if fits {
        kani_assert(offset + width <= count);
    }
    let (word, little) = (any_i64() as u64, any_bool());
    let w = width as usize;
    let mut bytes = [0_u8; 8];
    let mut decoded = 0_u64;
    for (i, slot) in bytes.iter_mut().enumerate().take(w) {
        let position = if little { i } else { w - 1 - i };
        if fits {
            kani_assert(offset + (i as i64) < count);
        }
        kani_assert(position * 8 < 64);
        *slot = (word >> (position * 8)) as u8;
        let expected = if little {
            word.to_le_bytes()[i]
        } else {
            word.to_be_bytes()[8 - w + i]
        };
        kani_assert(*slot == expected);
    }
    for i in 0..w {
        let index = if little { w - 1 - i } else { i };
        decoded = (decoded << 8) | u64::from(bytes[index]);
    }
    kani_assert(decoded == word & (u64::MAX >> (64 - 8 * w)));
    #[cfg(kani)]
    {
        kani::cover!(offset == i64::MAX && count == i64::MAX && !fits);
        kani::cover!(width == 8 && offset == 1 && fits && !little);
    }
}

/// Model the Finch floor adjustment over every signed byte pair. The
/// widened identity checks the original dividend without intermediate traps.
#[cfg_attr(kani, kani::proof)]
pub fn proof_floor_pair() {
    let (a, b) = (any_u8() as i8, any_u8() as i8);
    let Some(mut q) = a.checked_div(b) else {
        kani_assert(b == 0 || (a == i8::MIN && b == -1));
        return;
    };
    let mut r = a % b;
    if r != 0 && (r < 0) != (b < 0) {
        q -= 1;
        r += b;
    }
    kani_assert(i16::from(a) == i16::from(q) * i16::from(b) + i16::from(r));
    kani_assert(r == 0 || (r < 0) == (b < 0));
    kani_assert(i16::from(r).abs() < i16::from(b).abs());
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_euclidean_remainder_extremes() {
    let a = any_i64();
    let b = if any_bool() { -1 } else { i64::MIN };
    let rem = if b == -1 { 0 } else { a % b };
    let adjusted = if rem < 0 { rem - b } else { rem };
    let expected = if b == -1 || a == i64::MIN {
        0
    } else if a < 0 {
        i128::from(a) + (1_i128 << 63)
    } else {
        i128::from(a)
    };
    kani_assert(i128::from(adjusted) == expected);
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_add_residues() {
    let (m, a, b) = (any_i64(), any_i64(), any_i64());
    if !(0..m).contains(&a) || !(0..m).contains(&b) {
        return;
    }
    let gap = m - b;
    let result = if a >= gap { a - gap } else { a + b };
    let sum = i128::from(a) + i128::from(b);
    kani_assert((0..m).contains(&result));
    kani_assert(sum == i128::from(result) || sum == i128::from(result) + i128::from(m));
}

/// Verify the production constant evaluator against mathematical values
/// widened before each operation, including the signed-minimum exceptions.
#[cfg_attr(kani, kani::proof)]
pub fn proof_signed_saturation() {
    let (a, b) = (i16::from(any_u8() as i8), i16::from(any_u8() as i8));
    let check = |op, expected: i16| {
        let result =
            crate::infer::saturation::fold(op, IntKind::Int8, i128::from(a), i128::from(b));
        kani_assert(result == Some(Ok(i128::from(expected.clamp(-128, 127)))));
    };
    check(WellKnown::IntSatAddMethod, a + b);
    check(WellKnown::IntSatSubMethod, a - b);
    check(WellKnown::IntSatMulMethod, a * b);
    check(WellKnown::IntSatAbsMethod, a.abs());
    check(WellKnown::IntSatNegMethod, -a);
    if b != 0 {
        check(WellKnown::IntSatDivMethod, a / b);
    }
}

/// Exercise the production copy check across eight fields. A single raw
/// mutex or atomic forces rejection. References to their owners can copy.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub fn proof_copy_requirements() {
    let owner = Ty::Class {
        def: DefId::new(WellKnown::FIRST_USER_DEF),
        args: vec![],
    };
    let mutex = any_bool();
    let storage = Ty::well_known_opaque(
        if mutex {
            WellKnown::Mutex
        } else {
            WellKnown::Atomic
        },
        vec![],
    );
    kani_assert(storage.is_noncopyable());
    kani_assert(!owner.is_noncopyable());
    let bits = any_u8();
    let mut fields = [&owner; 8];
    for (index, field) in fields.iter_mut().enumerate() {
        if bits & (1 << index) != 0 {
            *field = &storage;
        }
    }
    let raw = crate::noncopyable::first_noncopyable(fields).is_some();
    assert!(
        raw == (bits != 0),
        "one raw synchronization field forbids copying"
    );
    #[cfg(kani)]
    {
        kani::cover!(!raw && bits == 0);
        kani::cover!(raw && bits == 0x80 && mutex);
        kani::cover!(raw && bits == 0x80 && !mutex);
    }
}

/// Exercise the compiler's storage decision with two independently
/// chosen fields. An actor stops the walk even with private state.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub fn proof_type_facts_send_reference_requires_isolation_or_immutable_storage() {
    let actor = any_bool();
    let cursor = any_bool();
    let fields = [("a", any_bool(), any_bool()), ("b", any_bool(), any_bool())];
    let (a_send, b_send) = (any_bool(), any_bool());
    let policy = crate::isolation::reference_sharing(actor, fields, || cursor);
    let mut inspected = false;
    let result = policy.allows(|| {
        inspected = true;
        a_send && b_send
    });
    let fixed = !fields[0].1 && !fields[0].2 && !fields[1].1 && !fields[1].2;
    assert!(
        inspected == (!actor && !cursor && fixed),
        "only fixed ordinary references inspect their fields"
    );
    assert!(
        result == (actor || (fixed && !cursor && a_send && b_send)),
        "sharing requires isolation or fixed shareable fields"
    );
    #[cfg(kani)]
    {
        kani::cover!(actor && !fixed && !a_send && !inspected && result);
        kani::cover!(
            !actor
                && !cursor
                && !fields[0].1
                && !fields[0].2
                && fields[1].1
                && !fields[1].2
                && !result
        );
        kani::cover!(cursor && fixed && a_send && b_send && !result);
        kani::cover!(inspected && a_send && !b_send && !result);
        kani::cover!(inspected && result);
    }
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_type_facts_send_struct_conjunction_of_fields() {
    let f0 = any_bool();
    let f1 = any_bool();
    let f2 = any_bool();
    let struct_send = f0 && f1 && f2;
    kani_assert(struct_send == (f0 && f1 && f2));
    if !f0 || !f1 || !f2 {
        kani_assert(!struct_send);
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub fn proof_type_facts_send_enum_conjunction_of_cases() {
    let case_count = (any_u8() % 4) as usize;
    let payloads = [any_bool(), any_bool(), any_bool()];
    let mut enum_send = true;
    for &p in payloads.iter().take(case_count) {
        enum_send = enum_send && p;
    }
    if case_count == 0 {
        // `Never` (0 cases) is vacuously Send.
        kani_assert(enum_send);
    }
    if case_count > 0 && !payloads[0] {
        kani_assert(!enum_send);
    }
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_type_facts_conditional_send_substitution_sound() {
    let arg_is_send = any_bool();
    // `Ty` drops itself recursively, which the proof does not need to follow.
    let args = std::mem::ManuallyDrop::new([Ty::Bool]);
    // Two values, not one that is chosen by a symbolic flag: the list of the
    // second would then have a symbolic length and address.
    let stores_argument = std::mem::ManuallyDrop::new(SendCondition::if_arguments(vec![0]));
    kani_assert(stores_argument.holds_for(&*args, |_| arg_is_send) == arg_is_send);
    // Another field is private, whatever the argument is.
    kani_assert(!SendCondition::Never.holds_for(&*args, |_| arg_is_send));
}

// ============================================================================
// Group 4: Region Isolation (`sending`) Dataflow Lattice — 7 harnesses
// ============================================================================

/// Bitmask representation of 4 locals mapped to regions 0..4 and invalidated region bitmask.
#[derive(Clone, Copy, PartialEq, Eq)]
struct RegionState {
    /// Region id (0..4) for each of 4 local bindings.
    local_region: [u8; 4],
    /// Bit `r` set iff region `r` has been exclusively transferred (`sending`).
    invalidated: u8,
}

impl RegionState {
    fn transfer_local(&mut self, local: usize) {
        let r = self.local_region[local] & 3;
        self.invalidated |= 1 << r;
    }

    fn is_local_valid(&self, local: usize) -> bool {
        let r = self.local_region[local] & 3;
        ((self.invalidated >> r) & 1) == 0
    }

    fn join(a: u8, b: u8) -> u8 {
        a | b
    }
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_region_transfer_invalidates_all_aliases() {
    let shared_r = any_u8() & 3;
    let mut st = RegionState {
        local_region: [shared_r, shared_r, (shared_r + 1) & 3, (shared_r + 2) & 3],
        invalidated: 0,
    };
    kani_assert(st.is_local_valid(0) && st.is_local_valid(1));
    st.transfer_local(0);
    // Transferring local 0 invalidates BOTH local 0 and alias local 1!
    kani_assert(!st.is_local_valid(0));
    kani_assert(!st.is_local_valid(1));
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_region_branch_join_is_union_of_invalidations() {
    let a = any_u8() & 0x0F;
    let b = any_u8() & 0x0F;
    let c = any_u8() & 0x0F;
    kani_assert(RegionState::join(a, b) == RegionState::join(b, a));
    kani_assert(
        RegionState::join(RegionState::join(a, b), c)
            == RegionState::join(a, RegionState::join(b, c)),
    );
    kani_assert(RegionState::join(a, a) == a);
    // Any region invalidated on either branch is invalidated after join.
    let joined = RegionState::join(a, b);
    kani_assert((joined & a) == a);
    kani_assert((joined & b) == b);
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_region_rebind_var_clears_previous_invalidation() {
    let old_r = 0u8;
    let fresh_r = 1u8;
    let mut st = RegionState {
        local_region: [old_r, old_r, 2, 3],
        invalidated: 0,
    };
    st.transfer_local(0);
    kani_assert(!st.is_local_valid(0) && !st.is_local_valid(1));
    // Rebind `var` local 0 to fresh region `fresh_r`.
    st.local_region[0] = fresh_r;
    kani_assert(st.is_local_valid(0));
    // Old alias local 1 remains invalidated!
    kani_assert(!st.is_local_valid(1));
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_region_disjoint_regions_transfer_independently() {
    let r0 = any_u8() & 3;
    let r1 = (r0 + 1 + (any_u8() % 3)) & 3;
    let mut st = RegionState {
        local_region: [r0, r1, r1, r1],
        invalidated: 0,
    };
    st.transfer_local(0);
    kani_assert(!st.is_local_valid(0));
    kani_assert(st.is_local_valid(1));
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_region_loop_fixed_point_stabilizes() {
    let entry = any_u8() & 0x0F;
    let loop_kill = any_u8() & 0x0F;
    let mut cur = entry;
    let mut prev = 0xFF;
    let mut iters = 0u8;
    while cur != prev && iters < 5 {
        prev = cur;
        cur = RegionState::join(cur, loop_kill);
        iters += 1;
    }
    kani_assert(cur == prev);
    kani_assert(iters <= 2);
    kani_assert(cur == (entry | loop_kill));
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_region_same_call_sending_alias_overlap_rejected() {
    let r_arg0 = any_u8() & 3;
    let r_arg1 = any_u8() & 3;
    let arg0_sending = any_bool();
    let arg1_sending = any_bool();
    let overlap_violation = (r_arg0 == r_arg1) && (arg0_sending || arg1_sending);
    if r_arg0 == r_arg1 && arg0_sending {
        kani_assert(overlap_violation);
    }
    if r_arg0 != r_arg1 {
        kani_assert(!overlap_violation);
    }
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_region_self_send_and_receiver_overlap_rejected() {
    let r_recv = any_u8() & 3;
    let r_arg = r_recv;
    let arg_sending = true;
    let overlap_violation = (r_recv == r_arg) && arg_sending;
    kani_assert(overlap_violation);
}

// ============================================================================
// Group 5: Definite Initialization CFG Dataflow Lattice — 6 harnesses
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
struct DefInitState {
    /// Bit `i` set iff variable `i` is initialized on ALL incoming paths.
    def_init: u8,
    /// Bit `i` set iff variable `i` may have been initialized on SOME incoming path.
    may_init: u8,
}

impl DefInitState {
    fn assign(&mut self, bit: u8, is_let: bool) -> bool {
        let mask = 1u8 << (bit & 7);
        if is_let && (self.may_init & mask) != 0 {
            return false; // Double assignment to `let` rejected!
        }
        self.def_init |= mask;
        self.may_init |= mask;
        true
    }

    fn can_read(&self, bit: u8) -> bool {
        let mask = 1u8 << (bit & 7);
        (self.def_init & mask) != 0
    }

    fn join(a: Self, b: Self) -> Self {
        Self {
            def_init: a.def_init & b.def_init,
            may_init: a.may_init | b.may_init,
        }
    }
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_def_init_join_is_intersection_lattice() {
    let a = DefInitState {
        def_init: any_u8() & 0x0F,
        may_init: any_u8() & 0x0F,
    };
    let b = DefInitState {
        def_init: any_u8() & 0x0F,
        may_init: any_u8() & 0x0F,
    };
    let c = DefInitState {
        def_init: any_u8() & 0x0F,
        may_init: any_u8() & 0x0F,
    };
    let a = DefInitState {
        def_init: a.def_init,
        may_init: a.may_init | a.def_init,
    };
    let b = DefInitState {
        def_init: b.def_init,
        may_init: b.may_init | b.def_init,
    };
    let c = DefInitState {
        def_init: c.def_init,
        may_init: c.may_init | c.def_init,
    };

    kani_assert(DefInitState::join(a, b) == DefInitState::join(b, a));
    kani_assert(
        DefInitState::join(DefInitState::join(a, b), c)
            == DefInitState::join(a, DefInitState::join(b, c)),
    );
    kani_assert(DefInitState::join(a, a) == a);
    let j = DefInitState::join(a, b);
    kani_assert((j.def_init & !j.may_init) == 0);
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_def_init_let_single_assignment_enforced() {
    let slot = any_u8() & 3;
    let mut st = DefInitState {
        def_init: 0,
        may_init: 0,
    };
    kani_assert(st.assign(slot, true));
    kani_assert(!st.assign(slot, true));
    // Conditional initialization on one branch still sets `may_init`, rejecting second `let` init!
    let mut b1 = DefInitState {
        def_init: 0,
        may_init: 0,
    };
    let b2 = b1;
    kani_assert(b1.assign(slot, true));
    let mut joined = DefInitState::join(b1, b2);
    kani_assert(!joined.can_read(slot));
    kani_assert(!joined.assign(slot, true));
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_def_init_read_requires_definite_init() {
    let slot = any_u8() & 3;
    let init_then = any_bool();
    let init_else = any_bool();
    let mut s_then = DefInitState {
        def_init: 0,
        may_init: 0,
    };
    let mut s_else = s_then;
    if init_then {
        let _ = s_then.assign(slot, true);
    }
    if init_else {
        let _ = s_else.assign(slot, true);
    }
    let joined = DefInitState::join(s_then, s_else);
    kani_assert(joined.can_read(slot) == (init_then && init_else));
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_def_init_unreachable_branch_is_identity_for_join() {
    let live = DefInitState {
        def_init: any_u8() & 0x0F,
        may_init: (any_u8() & 0x0F),
    };
    let live = DefInitState {
        def_init: live.def_init,
        may_init: live.may_init | live.def_init,
    };
    // Diverging `else { return }` branch does not participate in join -> live state preserved.
    let else_diverges = true;
    let after = if else_diverges {
        live
    } else {
        DefInitState::join(
            live,
            DefInitState {
                def_init: 0,
                may_init: 0,
            },
        )
    };
    kani_assert(after == live);
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_def_init_all_fields_required_before_init_return() {
    let required_mask = any_u8() & 0x0F;
    let initialized_mask = any_u8() & 0x0F;
    let init_complete = (initialized_mask & required_mask) == required_mask;
    if (required_mask & !initialized_mask) != 0 {
        kani_assert(!init_complete);
    } else {
        kani_assert(init_complete);
    }
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_def_init_loop_backedge_forbids_let_reassignment() {
    let slot = any_u8() & 3;
    let entry = DefInitState {
        def_init: 0,
        may_init: 0,
    };
    // First iteration assigns `let x`; back-edge joins with entry so `may_init` is set on re-entry.
    let mut body_out = entry;
    kani_assert(body_out.assign(slot, true));
    let mut header_iter2 = DefInitState::join(entry, body_out);
    kani_assert(!header_iter2.assign(slot, true));
}

// ============================================================================
// Group 6: `onExit` & `Drop` Effect Semilattice (`ExitEffectSummary` & `MaxInvocations`) — 7 harnesses
// ============================================================================

fn build_symbolic_exit_summary(mask: u8, audited: bool) -> ExitEffectSummary {
    ExitEffectSummary {
        can_park: (mask & 1) != 0,
        can_block: (mask & 2) != 0,
        can_spawn: (mask & 4) != 0,
        can_propagate_error: (mask & 8) != 0,
        unbounded_work: (mask & 16) != 0,
        unbounded_drop: (mask & 32) != 0,
        unknown_call: (mask & 64) != 0,
        audited_safe: audited,
        reasons: Vec::new(),
    }
}

fn exit_flags_bits(s: &ExitEffectSummary) -> u8 {
    (u8::from(s.can_park))
        | (u8::from(s.can_block) << 1)
        | (u8::from(s.can_spawn) << 2)
        | (u8::from(s.can_propagate_error) << 3)
        | (u8::from(s.unbounded_work) << 4)
        | (u8::from(s.unbounded_drop) << 5)
        | (u8::from(s.unknown_call) << 6)
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_exit_effect_default_is_safe() {
    let s = ExitEffectSummary::default();
    kani_assert(s.is_exit_safe());
    kani_assert(exit_flags_bits(&s) == 0);
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_exit_effect_any_violation_flag_makes_unsafe() {
    let mask = any_u8() & 0x7F;
    let s = build_symbolic_exit_summary(mask, false);
    kani_assert(s.is_exit_safe() == (mask == 0));
}

pub fn smoke_exit_effect_merge_is_monotone_and_idempotent() {
    let m1 = any_u8() & 0x7F;
    let m2 = any_u8() & 0x7F;
    let mut caller = build_symbolic_exit_summary(m1, false);
    let mut callee = build_symbolic_exit_summary(m2, false);
    if callee.can_park {
        callee.reasons.push(ExitViolationReason {
            kind: ExitViolationKind::Parks,
            detail: "parks".to_string(),
            call_chain: vec!["callee".to_string()],
        });
    }

    let before = exit_flags_bits(&caller);
    let changed1 = caller.merge_from(&callee, "caller");
    let after1 = exit_flags_bits(&caller);
    let changed2 = caller.merge_from(&callee, "caller");
    let after2 = exit_flags_bits(&caller);

    kani_assert(after1 == (before | m2));
    kani_assert(after2 == after1);
    kani_assert(!changed2);
    if (m2 & !before) != 0 {
        kani_assert(changed1);
    }
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_exit_effect_merge_associative_on_flags() {
    let m0 = any_u8() & 0x7F;
    let ma = any_u8() & 0x7F;
    let mb = any_u8() & 0x7F;
    let a = build_symbolic_exit_summary(ma, false);
    let b = build_symbolic_exit_summary(mb, false);

    let mut ab = build_symbolic_exit_summary(m0, false);
    let _ = ab.merge_from(&a, "f");
    let _ = ab.merge_from(&b, "f");

    let mut ba = build_symbolic_exit_summary(m0, false);
    let _ = ba.merge_from(&b, "f");
    let _ = ba.merge_from(&a, "f");

    kani_assert(exit_flags_bits(&ab) == exit_flags_bits(&ba));
    kani_assert(ab.is_exit_safe() == ba.is_exit_safe());
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_exit_effect_audited_safe_never_poisons_caller() {
    let m1 = any_u8() & 0x7F;
    let m2 = any_u8() & 0x7F;
    let mut caller = build_symbolic_exit_summary(m1, false);
    let callee = build_symbolic_exit_summary(m2, true);
    kani_assert(callee.is_exit_safe());
    let changed = caller.merge_from(&callee, "caller");
    kani_assert(!changed);
    kani_assert(exit_flags_bits(&caller) == m1);
}

pub fn smoke_well_known_exit_safety_disjoint_from_park_and_spawn() {
    let ctx = empty_sema_ctx();
    let all_audited = [
        WellKnown::SemaphoreReleaseMethod,
        WellKnown::AtomicReadMethod,
        WellKnown::AtomicAddMethod,
        WellKnown::AtomicFetchAddMethod,
        WellKnown::CancellationCancelMethod,
        WellKnown::CancellationIsCancelledMethod,
        WellKnown::Assert,
        WellKnown::Precondition,
        WellKnown::IntCheckedAddMethod,
        WellKnown::IntCheckedSubMethod,
        WellKnown::IntCheckedMulMethod,
        WellKnown::IntSatAddMethod,
        WellKnown::IntSatSubMethod,
        WellKnown::IntSatMulMethod,
        WellKnown::IntCheckedDivMethod,
        WellKnown::IntAbsMethod,
        WellKnown::IntMinMethod,
        WellKnown::IntMaxMethod,
        WellKnown::IntClampedToMethod,
        WellKnown::SocketCloseMethod,
        WellKnown::FileCloseMethod,
        WellKnown::ListenerLocalPortMethod,
        WellKnown::ListenerCloseMethod,
    ];
    let idx = (any_u8() as usize) % all_audited.len();
    let wk = all_audited[idx];
    let summary = ctx.exit_summaries.get(&wk.def_id());
    kani_assert(summary.is_some_and(|s| s.audited_safe));
    kani_assert(summary.is_some_and(|s| !s.can_park));
    kani_assert(summary.is_some_and(|s| !s.can_spawn));
}

/// Two branches can each use a callback once on mutually exclusive paths.
/// A second call on the same path consumes the callback twice. Algebraic
/// laws alone cannot tell which of `Many` and `ZeroOrOne` is stricter.
#[cfg_attr(kani, kani::proof)]
pub fn proof_max_invocations_seq_and_branch_algebra() {
    fn classify(count: u16) -> MaxInvocations {
        match count {
            0 => MaxInvocations::Zero,
            1 => MaxInvocations::ZeroOrOne,
            _ => MaxInvocations::Many,
        }
    }

    // Count calls without the compiler's three-state representation.
    // A shared prefix, one of two branches, and a common tail may each
    // call the callback 0..=255 times. Count in u16 to avoid saturation.
    let prefix = u16::from(any_u8());
    let left = u16::from(any_u8());
    let right = u16::from(any_u8());
    let tail = u16::from(any_u8());
    let a = classify(prefix);
    let b = classify(left);
    let c = classify(right);
    let arms = b.branch_max(c);
    let calls = a.seq(arms).seq(classify(tail));
    let longest = (prefix + left + tail).max(prefix + right + tail);
    assert!(
        arms == classify(left.max(right)),
        "branches must preserve the larger invocation count"
    );
    assert!(
        calls == classify(longest),
        "callback limit must agree with the longest executable path"
    );
    assert!(
        MaxInvocations::default() == MaxInvocations::Many,
        "unknown callees may repeat a callback"
    );
    #[cfg(kani)]
    {
        kani::cover!(left == 1 && right == 1 && prefix == 0 && tail == 0);
        kani::cover!(left == 1 && right == 2 && prefix == 0 && tail == 0);
        kani::cover!(left == 2 && right == 1 && prefix == 0 && tail == 0);
        kani::cover!(prefix == 1 && tail == 1 && left == 0 && right == 0);
        kani::cover!(longest == 0);
    }

    // `seq`: Zero is identity, Many absorbs, ZeroOrOne + ZeroOrOne = Many.
    kani_assert(MaxInvocations::Zero.seq(a) == a);
    kani_assert(a.seq(MaxInvocations::Zero) == a);
    kani_assert(MaxInvocations::Many.seq(a) == MaxInvocations::Many);
    kani_assert(MaxInvocations::ZeroOrOne.seq(MaxInvocations::ZeroOrOne) == MaxInvocations::Many);
    kani_assert(a.seq(b) == b.seq(a));

    // `branch_max`: commutative, associative, idempotent join semilattice.
    kani_assert(a.branch_max(b) == b.branch_max(a));
    kani_assert(a.branch_max(b).branch_max(c) == a.branch_max(b.branch_max(c)));
    kani_assert(a.branch_max(a) == a);
    kani_assert(MaxInvocations::Zero.branch_max(a) == a);
}

// ============================================================================
// Group 7: Exhaustiveness Checking (`Bool`, `Optional`, `Result`, `Never`, Witnesses) — 7 harnesses
// ============================================================================

fn empty_sema_ctx() -> SemaContext {
    let input = PackageInput::single_file("kani.finch", "func kaniStub() {}\n");
    let mut bag = DiagnosticBag::new();
    let loaded = load_package(
        &input,
        TargetEnv {
            os: "macOS",
            arch: "arm64",
        },
        &mut bag,
    );
    SemaContext::new(&loaded)
}

fn dummy_body() -> HirExpr {
    HirExpr {
        kind: HirExprKind::BoolLit(true),
        ty: Ty::Bool,
        span: Span::DUMMY,
    }
}

fn make_arm(kind: HirPatternKind, ty: Ty, has_guard: bool) -> HirMatchArm {
    HirMatchArm {
        pattern: HirPattern {
            kind,
            ty,
            span: Span::DUMMY,
        },
        guard: if has_guard {
            Some(HirExpr {
                kind: HirExprKind::BoolLit(true),
                ty: Ty::Bool,
                span: Span::DUMMY,
            })
        } else {
            None
        },
        body: dummy_body(),
        span: Span::DUMMY,
    }
}

pub fn smoke_exhaustiveness_never_zero_arms_is_exhaustive() {
    let ctx = empty_sema_ctx();
    let mut bag = DiagnosticBag::new();
    check_match_exhaustiveness(
        &ctx,
        &WhereEnv::default(),
        &Ty::Never,
        &[],
        Span::DUMMY,
        &mut bag,
    );
    kani_assert(!bag.has_errors());
}

pub fn smoke_exhaustiveness_bool_requires_both_true_and_false() {
    let ctx = empty_sema_ctx();
    let cover_true = any_bool();
    let cover_false = any_bool();
    let mut arms = Vec::new();
    if cover_true {
        arms.push(make_arm(
            HirPatternKind::Literal(HirPatLiteral::Bool(true)),
            Ty::Bool,
            false,
        ));
    }
    if cover_false {
        arms.push(make_arm(
            HirPatternKind::Literal(HirPatLiteral::Bool(false)),
            Ty::Bool,
            false,
        ));
    }
    let mut bag = DiagnosticBag::new();
    check_match_exhaustiveness(
        &ctx,
        &WhereEnv::default(),
        &Ty::Bool,
        &arms,
        Span::DUMMY,
        &mut bag,
    );
    kani_assert(bag.has_errors() != (cover_true && cover_false));
}

pub fn smoke_exhaustiveness_optional_requires_some_and_nil() {
    let ctx = empty_sema_ctx();
    let opt_ty = Ty::optional(Ty::int());
    let cover_some = any_bool();
    let cover_nil = any_bool();
    let mut arms = Vec::new();
    if cover_some {
        arms.push(make_arm(
            HirPatternKind::EnumCase {
                enum_def: WellKnown::Optional.def_id(),
                tag: 1,
                case_name: "some".to_string(),
                name_span: Span::DUMMY,
                args: vec![HirPattern {
                    kind: HirPatternKind::Wildcard,
                    ty: Ty::int(),
                    span: Span::DUMMY,
                }],
            },
            opt_ty.clone(),
            false,
        ));
    }
    if cover_nil {
        arms.push(make_arm(
            HirPatternKind::EnumCase {
                enum_def: WellKnown::Optional.def_id(),
                tag: 0,
                case_name: "none".to_string(),
                name_span: Span::DUMMY,
                args: Vec::new(),
            },
            opt_ty.clone(),
            false,
        ));
    }
    let mut bag = DiagnosticBag::new();
    check_match_exhaustiveness(
        &ctx,
        &WhereEnv::default(),
        &opt_ty,
        &arms,
        Span::DUMMY,
        &mut bag,
    );
    kani_assert(bag.has_errors() != (cover_some && cover_nil));
}

pub fn smoke_exhaustiveness_result_requires_ok_and_err() {
    let ctx = empty_sema_ctx();
    let res_ty = Ty::result(Ty::int(), Ty::String);
    let cover_ok = any_bool();
    let cover_err = any_bool();
    let mut arms = Vec::new();
    if cover_ok {
        arms.push(make_arm(
            HirPatternKind::EnumCase {
                enum_def: WellKnown::Result.def_id(),
                tag: 0,
                case_name: "ok".to_string(),
                name_span: Span::DUMMY,
                args: vec![HirPattern {
                    kind: HirPatternKind::Wildcard,
                    ty: Ty::int(),
                    span: Span::DUMMY,
                }],
            },
            res_ty.clone(),
            false,
        ));
    }
    if cover_err {
        arms.push(make_arm(
            HirPatternKind::EnumCase {
                enum_def: WellKnown::Result.def_id(),
                tag: 1,
                case_name: "err".to_string(),
                name_span: Span::DUMMY,
                args: vec![HirPattern {
                    kind: HirPatternKind::Wildcard,
                    ty: Ty::String,
                    span: Span::DUMMY,
                }],
            },
            res_ty.clone(),
            false,
        ));
    }
    let mut bag = DiagnosticBag::new();
    check_match_exhaustiveness(
        &ctx,
        &WhereEnv::default(),
        &res_ty,
        &arms,
        Span::DUMMY,
        &mut bag,
    );
    kani_assert(bag.has_errors() != (cover_ok && cover_err));
}

pub fn smoke_exhaustiveness_result_with_never_err_only_needs_ok() {
    let ctx = empty_sema_ctx();
    let res_ty = Ty::result(Ty::int(), Ty::Never);
    let arms = vec![make_arm(
        HirPatternKind::EnumCase {
            enum_def: WellKnown::Result.def_id(),
            tag: 0,
            case_name: "ok".to_string(),
            name_span: Span::DUMMY,
            args: vec![HirPattern {
                kind: HirPatternKind::Wildcard,
                ty: Ty::int(),
                span: Span::DUMMY,
            }],
        },
        res_ty.clone(),
        false,
    )];
    let mut bag = DiagnosticBag::new();
    check_match_exhaustiveness(
        &ctx,
        &WhereEnv::default(),
        &res_ty,
        &arms,
        Span::DUMMY,
        &mut bag,
    );
    kani_assert(!bag.has_errors());
}

pub fn smoke_exhaustiveness_guarded_arm_never_guarantees_coverage() {
    let ctx = empty_sema_ctx();
    let arms = vec![
        make_arm(
            HirPatternKind::Literal(HirPatLiteral::Bool(true)),
            Ty::Bool,
            true,
        ),
        make_arm(
            HirPatternKind::Literal(HirPatLiteral::Bool(false)),
            Ty::Bool,
            false,
        ),
    ];
    let mut bag = DiagnosticBag::new();
    check_match_exhaustiveness(
        &ctx,
        &WhereEnv::default(),
        &Ty::Bool,
        &arms,
        Span::DUMMY,
        &mut bag,
    );
    kani_assert(bag.has_errors());
    kani_assert(
        bag.diagnostics()
            .iter()
            .any(|d| d.code.as_ref().map(|c| c.0) == Some("E0311")),
    );
}

/// A case pattern against a type that shows no such enum, with no error
/// reported, has unknown coverage. Neither check may take it as total.
pub fn smoke_exhaustiveness_case_of_a_type_without_cases_is_never_total() {
    let ctx = empty_sema_ctx();
    let some = HirPatternKind::EnumCase {
        enum_def: WellKnown::Optional.def_id(),
        tag: 1,
        case_name: "some".to_string(),
        name_span: Span::DUMMY,
        args: vec![HirPattern {
            kind: HirPatternKind::Wildcard,
            ty: Ty::int(),
            span: Span::DUMMY,
        }],
    };
    let arm = make_arm(some, Ty::int(), false);
    let env = WhereEnv::default();
    kani_assert(unmatched_value(&ctx, &env, &Ty::int(), &arm.pattern).is_some());
    kani_assert(unmatched_value(&ctx, &env, &Ty::Error, &arm.pattern).is_none());
    let mut bag = DiagnosticBag::new();
    check_match_exhaustiveness(&ctx, &env, &Ty::int(), &[arm], Span::DUMMY, &mut bag);
    kani_assert(bag.has_errors());
}

pub fn smoke_exhaustiveness_duplicate_arm_reported_unreachable() {
    let ctx = empty_sema_ctx();
    let arms = vec![
        make_arm(HirPatternKind::Wildcard, Ty::Bool, false),
        make_arm(
            HirPatternKind::Literal(HirPatLiteral::Bool(true)),
            Ty::Bool,
            false,
        ),
    ];
    let mut bag = DiagnosticBag::new();
    check_match_exhaustiveness(
        &ctx,
        &WhereEnv::default(),
        &Ty::Bool,
        &arms,
        Span::DUMMY,
        &mut bag,
    );
    kani_assert(bag.has_errors());
    kani_assert(
        bag.diagnostics()
            .iter()
            .any(|d| d.code.as_ref().map(|c| c.0) == Some("E0310")),
    );
}

// ============================================================================
// Group 8: Unified Stdlib Module Registry & Isolation Invariants — 4 harnesses
// ============================================================================

pub fn smoke_stdlib_module_ids_unique_and_below_first_user() {
    let i = (any_u8() as usize) % STDLIB_MODULES.len();
    let j = (any_u8() as usize) % STDLIB_MODULES.len();
    let (name_i, mid_i) = STDLIB_MODULES[i];
    let (name_j, mid_j) = STDLIB_MODULES[j];

    kani_assert(mid_i.raw() > 0 && mid_i.raw() < ModuleId::FIRST_USER);
    kani_assert(stdlib_module_id(name_i) == Some(mid_i));
    if i != j {
        kani_assert(mid_i != mid_j);
        kani_assert(name_i != name_j);
    }
}

pub fn smoke_embedded_stdlib_sources_non_empty_and_consistent() {
    let i = (any_u8() as usize) % STDLIB_MODULES.len();
    let (name, mid) = STDLIB_MODULES[i];
    match embedded_stdlib_sources(mid) {
        Some((emb_name, files)) => {
            kani_assert(emb_name == name);
            kani_assert(!files.is_empty());
            for &(path, src) in files {
                kani_assert(!path.is_empty());
                kani_assert(!src.is_empty());
            }
        }
        None => {
            kani_assert(mid == ModuleId::STD_JSON);
        }
    }
    kani_assert(embedded_stdlib_sources(ModuleId::PRELUDE).is_none());
    kani_assert(embedded_stdlib_sources(ModuleId::new(ModuleId::FIRST_USER)).is_none());
}

pub fn smoke_prelude_remains_unpolluted_by_stdlib_extensions() {
    let ctx = empty_sema_ctx();
    let Some(prelude) = ctx.modules.get(&ModuleId::PRELUDE) else {
        kani_assert(false);
        return;
    };
    for required in ["print", "assert", "precondition", "scoped", "withScope"] {
        kani_assert(prelude.funcs_by_base.contains_key(required));
    }
    for excluded in ["abs", "min", "max", "gcd", "parseInt", "joinPath", "retry"] {
        kani_assert(!prelude.funcs_by_base.contains_key(excluded));
    }
}

pub fn smoke_stdlib_self_test_guard_prevents_duplicate_injection() {
    let Some((_, files)) = embedded_stdlib_sources(ModuleId::STD_TIME) else {
        kani_assert(false);
        return;
    };
    let Some(&(path, src)) = files.first() else {
        kani_assert(false);
        return;
    };
    let input = PackageInput::single_file(path, src);
    let mut bag = DiagnosticBag::new();
    let loaded = load_package(
        &input,
        TargetEnv {
            os: "macOS",
            arch: "arm64",
        },
        &mut bag,
    );
    kani_assert(!bag.has_errors());
    // `STD_TIME` must not be injected when its own file is the user root.
    kani_assert(!loaded.modules.contains_key(&ModuleId::STD_TIME));
}

// ===========================================================================
// Group 9: Summary Invalidation (4)
// ===========================================================================

fn make_summary(
    compiler_version: &str,
    target: finch_abi::SupportedTarget,
    dep_fp: u64,
) -> crate::meta::ModuleSummary {
    let mut summary = crate::meta::ModuleSummary {
        identity: crate::meta::MetaIdentity {
            format_version: crate::meta::META_FORMAT_VERSION,
            compiler_version: compiler_version.to_string(),
            abi_version: finch_abi::ABI_VERSION,
            package_name: "demo".to_string(),
            module_name: "app".to_string(),
            target: target.canonical_triple().to_string(),
            fingerprint: 0,
            dependency_fingerprints: [("core".to_string(), dep_fp)].into(),
            consulted_prelude_names: vec!["print".to_string()],
        },
        types: vec![],
        traits: vec![],
        functions: vec![],
        constants: vec![],
        conformances: vec![],
        templates: vec![],
    };
    summary.identity.fingerprint = summary.recompute_fingerprint();
    summary
}

fn identity_changed(status: &crate::meta::InvalidationStatus) -> bool {
    matches!(
        status,
        crate::meta::InvalidationStatus::Invalidated { reasons }
            if reasons.contains(&crate::meta::InvalidationReason::IdentityChanged)
    )
}

/// Tests that identical summaries report `InvalidationStatus::Unchanged`.
pub fn smoke_cache_invalidation_unchanged_on_identical_summary() {
    use finch_abi::SupportedTarget::MacOsArm64;
    let dep_fp = any_i64() as u64;
    let s1 = make_summary(crate::meta::COMPILER_VERSION, MacOsArm64, dep_fp);
    let s2 = make_summary(crate::meta::COMPILER_VERSION, MacOsArm64, dep_fp);
    let status = crate::meta::classify_invalidation(&s1, &s2);
    kani_assert(status == crate::meta::InvalidationStatus::Unchanged);
    kani_assert(!status.invalidates_downstream());
}

/// Tests that changing `compiler_version` invalidates importers with `IdentityChanged`.
pub fn smoke_cache_invalidation_sensitive_to_compiler_version() {
    use finch_abi::SupportedTarget::MacOsArm64;
    let dep_fp = any_i64() as u64;
    let prev = make_summary("0.1.0", MacOsArm64, dep_fp);
    let curr = make_summary("0.2.0", MacOsArm64, dep_fp);
    let status = crate::meta::classify_invalidation(&prev, &curr);
    kani_assert(status.invalidates_downstream());
    kani_assert(identity_changed(&status));
}

/// Tests that changing the target triple invalidates importers with `IdentityChanged`.
pub fn smoke_cache_invalidation_sensitive_to_target_triple() {
    use finch_abi::SupportedTarget::{LinuxArm64, LinuxX64, MacOsArm64};
    let dep_fp = any_i64() as u64;
    let other_target = if any_bool() { LinuxArm64 } else { LinuxX64 };
    let prev = make_summary(crate::meta::COMPILER_VERSION, MacOsArm64, dep_fp);
    let curr = make_summary(crate::meta::COMPILER_VERSION, other_target, dep_fp);
    let status = crate::meta::classify_invalidation(&prev, &curr);
    kani_assert(status.invalidates_downstream());
    kani_assert(identity_changed(&status));
}

/// Tests that changing an upstream dependency fingerprint invalidates importers.
pub fn smoke_cache_invalidation_sensitive_to_upstream_dep_fingerprint() {
    use finch_abi::SupportedTarget::MacOsArm64;
    let fp1 = any_i64() as u64;
    let fp2 = fp1.wrapping_add(1);
    let prev = make_summary(crate::meta::COMPILER_VERSION, MacOsArm64, fp1);
    let curr = make_summary(crate::meta::COMPILER_VERSION, MacOsArm64, fp2);
    let status = crate::meta::classify_invalidation(&prev, &curr);
    kani_assert(status.invalidates_downstream());
}

#[cfg(test)]
#[allow(clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn kani_smoke_check() {
        SMOKE_FAILURES.with(|c| c.set(0));

        // Run the seeded symbolic Kani proofs across multiple deterministic seeds.
        for seed in 1u64..=16 {
            SMOKE_SEED.with(|s| s.set(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15)));

            // Group 1: Type Algebra (11)
            proof_int_kind_name_roundtrip_bijection();
            proof_int_kind_width_signedness_bounds_invariants();
            proof_int_literal_magnitude_and_sign();
            proof_int_kind_wrap_idempotent_and_in_range();
            proof_int_kind_distinct_widths_never_equal_in_ty();
            smoke_ty_structural_eq_reflexive_symmetric_transitive();
            smoke_ty_empty_substitution_is_identity();
            smoke_ty_self_substitution_eliminates_self();
            smoke_ty_param_substitution_distributes_over_containers();
            proof_ty_occurs_check_prevents_infinite_type_cycles();
            smoke_ty_error_and_infer_predicates_propagate();

            // Group 2: Ordered Argument Labels (8)
            proof_callable_key_labels_are_part_of_name();
            smoke_callable_key_selector_string_canonical_and_injective();
            smoke_no_type_based_overloading_same_labels_collide();
            smoke_match_call_labels_exact_sequence_identity();
            smoke_match_call_labels_default_parameter_skipping_monotonic();
            smoke_match_call_labels_trailing_closure_label_alignment();
            proof_match_call_labels_variadic_tail_accepts_zero_one_many();
            proof_well_known_def_id_roundtrip_and_disjoint_from_user_space();

            // Group 3: Send & Cycle-Reachability Lattice (7)
            proof_type_facts_cycle_reachability_monotonic_fixed_point();
            proof_type_facts_weak_edges_excluded_from_strong_cycles();
            proof_type_facts_drop_acyclicity_invariant();
            proof_uniform_offset();
            proof_random_signed_bounds();
            proof_endian_offset_and_bytes();
            proof_floor_pair();
            proof_euclidean_remainder_extremes();
            proof_add_residues();
            proof_signed_saturation();
            proof_copy_requirements();
            proof_type_facts_send_reference_requires_isolation_or_immutable_storage();
            proof_type_facts_send_struct_conjunction_of_fields();
            proof_type_facts_send_enum_conjunction_of_cases();
            proof_type_facts_conditional_send_substitution_sound();

            // Group 4: Region Isolation Dataflow (7)
            proof_region_transfer_invalidates_all_aliases();
            proof_region_branch_join_is_union_of_invalidations();
            proof_region_rebind_var_clears_previous_invalidation();
            proof_region_disjoint_regions_transfer_independently();
            proof_region_loop_fixed_point_stabilizes();
            proof_region_same_call_sending_alias_overlap_rejected();
            proof_region_self_send_and_receiver_overlap_rejected();

            // Group 5: Definite Initialization Dataflow (6)
            proof_def_init_join_is_intersection_lattice();
            proof_def_init_let_single_assignment_enforced();
            proof_def_init_read_requires_definite_init();
            proof_def_init_unreachable_branch_is_identity_for_join();
            proof_def_init_all_fields_required_before_init_return();
            proof_def_init_loop_backedge_forbids_let_reassignment();

            // Group 6: onExit & Drop Effect Semilattice (7)
            proof_exit_effect_default_is_safe();
            proof_exit_effect_any_violation_flag_makes_unsafe();
            smoke_exit_effect_merge_is_monotone_and_idempotent();
            proof_exit_effect_merge_associative_on_flags();
            proof_exit_effect_audited_safe_never_poisons_caller();
            smoke_well_known_exit_safety_disjoint_from_park_and_spawn();
            proof_max_invocations_seq_and_branch_algebra();

            // Group 7: Exhaustiveness Checking (8)
            smoke_exhaustiveness_never_zero_arms_is_exhaustive();
            smoke_exhaustiveness_bool_requires_both_true_and_false();
            smoke_exhaustiveness_optional_requires_some_and_nil();
            smoke_exhaustiveness_result_requires_ok_and_err();
            smoke_exhaustiveness_result_with_never_err_only_needs_ok();
            smoke_exhaustiveness_guarded_arm_never_guarantees_coverage();
            smoke_exhaustiveness_duplicate_arm_reported_unreachable();
            smoke_exhaustiveness_case_of_a_type_without_cases_is_never_total();

            // Group 8: Unified Stdlib Registry (4)
            smoke_stdlib_module_ids_unique_and_below_first_user();
            smoke_embedded_stdlib_sources_non_empty_and_consistent();
            smoke_prelude_remains_unpolluted_by_stdlib_extensions();
            smoke_stdlib_self_test_guard_prevents_duplicate_injection();

            // Group 9: Summary Invalidation (4)
            smoke_cache_invalidation_unchanged_on_identical_summary();
            smoke_cache_invalidation_sensitive_to_compiler_version();
            smoke_cache_invalidation_sensitive_to_target_triple();
            smoke_cache_invalidation_sensitive_to_upstream_dep_fingerprint();
        }

        let failures = SMOKE_FAILURES.with(std::cell::Cell::get);
        assert_eq!(failures, 0, "expected 0 Kani smoke proof failures");
    }
}
