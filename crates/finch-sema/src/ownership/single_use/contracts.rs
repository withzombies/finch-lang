//! A consuming closure can move a captured value on its first call. A
//! second call would read that value after ownership has left the task.
use super::{MaxInvocations, ParamSummary, argument_limit, limit};
use MaxInvocations::{Many, Zero, ZeroOrOne};

/// Recover the two questions the ownership checker asks. Can the callback
/// run at all, and can it run more than once? Independent storage permits
/// later calls even when the body never invokes the parameter itself.
pub(super) fn valid(usage: Option<&ParamSummary>, bound: MaxInvocations) -> bool {
    let Some(p) = usage else {
        return bound == Many;
    };
    let independent_owner = p.escapes && !p.crosses_task && !p.retains_env_in_return;
    let may_run = independent_owner || p.max_invocations != Zero;
    let may_repeat = independent_owner || p.max_invocations == Many;
    (bound != Zero) == may_run && (bound == Many) == may_repeat
}

fn summary(flags: u8, calls: MaxInvocations) -> Option<ParamSummary> {
    (flags & 1 != 0).then(|| ParamSummary {
        escapes: flags & 2 != 0,
        crosses_task: flags & 4 != 0,
        retains_env_in_return: flags & 8 != 0,
        max_invocations: calls,
        ..ParamSummary::default()
    })
}

fn check_limit(flags: u8, calls: MaxInvocations) {
    let usage = summary(flags, calls);
    let bound = limit(usage.as_ref());
    assert!(
        valid(usage.as_ref(), bound),
        "account for future calls through independently stored callbacks"
    );
    #[cfg(kani)]
    {
        kani::cover!(usage.is_none() && bound == Many, "unknown callee");
        kani::cover!(
            flags == 3 && calls == Zero && bound == Many,
            "stored without a direct call"
        );
        kani::cover!(
            flags == 7 && bound == ZeroOrOne,
            "structured child runs at most once"
        );
        kani::cover!(
            flags == 11 && bound == Zero,
            "returned identity remains available"
        );
        kani::cover!(
            flags == 1 && calls == Many && bound == Many,
            "direct repeated calls"
        );
    }
}

#[cfg(not(kani))]
const COUNTS: [MaxInvocations; 3] = [Zero, ZeroOrOne, Many];

#[cfg_attr(kani, kani::proof_for_contract(crate::ownership::single_use::limit))]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(not(kani), test)]
fn proof_callback_invocation_limit_contract() {
    #[cfg(kani)]
    check_limit(kani::any(), kani::any());
    #[cfg(not(kani))]
    for flags in 0..16 {
        for calls in COUNTS {
            check_limit(flags, calls);
        }
    }
}

/// Two or more calls are equivalent for an obligation to consume at most once.
fn count(bound: MaxInvocations) -> u8 {
    match bound {
        Zero => 0,
        ZeroOrOne => 1,
        Many => 2,
    }
}

fn check_forwarded(
    flags: u8,
    calls: MaxInvocations,
    fields: Option<MaxInvocations>,
    prior: MaxInvocations,
) {
    let usage = summary(flags, calls);
    let direct = limit(usage.as_ref());
    let forwarded = argument_limit(direct, fields);
    let bound = count(direct).max(count(fields.unwrap_or(Zero)));
    assert_eq!(
        count(forwarded),
        bound,
        "preserve the stronger invocation bound without double counting"
    );
    let total = prior.seq(forwarded);
    assert_eq!(
        total == Many,
        count(prior) + bound >= 2,
        "a consumed capture cannot be invoked a second time"
    );
    #[cfg(kani)]
    {
        kani::cover!(
            direct == Zero && fields == Some(Many) && forwarded == Many,
            "only a field repeats the call"
        );
        kani::cover!(
            direct == Many && fields == Some(Zero) && forwarded == Many,
            "only the direct path repeats"
        );
        kani::cover!(
            direct == ZeroOrOne && fields == Some(ZeroOrOne) && total == ZeroOrOne,
            "two summaries describe one use"
        );
        kani::cover!(
            prior == ZeroOrOne && forwarded == ZeroOrOne && total == Many,
            "two successive uses"
        );
        kani::cover!(
            fields.is_none() && total == Zero,
            "the helper never calls its argument"
        );
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::stub_verified(crate::ownership::single_use::limit))]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(not(kani), test)]
fn proof_forwarded_callback_limit() {
    #[cfg(kani)]
    check_forwarded(kani::any(), kani::any(), kani::any(), kani::any());
    #[cfg(not(kani))]
    for flags in 0..16 {
        for calls in COUNTS {
            for fields in [None, Some(Zero), Some(ZeroOrOne), Some(Many)] {
                for prior in COUNTS {
                    check_forwarded(flags, calls, fields, prior);
                }
            }
        }
    }
}
