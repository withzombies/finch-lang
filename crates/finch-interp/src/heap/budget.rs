//! Resource limits for the checked interpreter. A request can be wider than
//! the headroom left in a counter. Refuse it before changing either counter.
use super::{MAX_BYTES, MAX_VALUES};

/// Return the new charge exactly when the mathematical sum fits. A wide sum
/// in the specification also covers machine-word overflow and invalid input
/// counters without assuming the budget already holds.
#[cfg_attr(kani, kani::ensures(|next| {
    let sum = used as u128 + extra as u128;
    match *next {
        Some(total) => total <= limit && total as u128 == sum,
        None => sum > limit as u128,
    }
}))]
pub(crate) fn charged(used: usize, extra: usize, limit: usize) -> Option<usize> {
    used.checked_add(extra).filter(|&total| total <= limit)
}

/// Every live allocation costs a slot for its identity, even empty text.
/// Return both totals together so a refused byte charge cannot consume slots.
pub(super) fn allocation(
    values: usize,
    bytes: usize,
    payload: usize,
    text: usize,
) -> Option<(usize, usize)> {
    let slots = payload.checked_add(1)?;
    Some((
        charged(values, slots, MAX_VALUES)?,
        charged(bytes, text, MAX_BYTES)?,
    ))
}

#[cfg(any(kani, test))]
mod proofs {
    use super::{MAX_BYTES, MAX_VALUES, allocation, charged};

    fn check_charge(used: usize, extra: usize, limit: usize) {
        let next = charged(used, extra, limit);
        let fits = used <= limit && extra <= limit - used;
        assert_eq!(
            next.is_some(),
            fits,
            "accept exactly the remaining capacity"
        );
        if let Some(total) = next {
            assert_eq!(
                total.checked_sub(used),
                Some(extra),
                "account for the entire request"
            );
        }
        #[cfg(kani)]
        {
            kani::cover!(
                used == limit && extra == 0 && next == Some(limit),
                "empty request at the limit"
            );
            kani::cover!(
                used != 0 && extra != 0 && next == Some(limit),
                "use the last unit"
            );
            kani::cover!(
                used == limit && limit < usize::MAX && extra == 1 && next.is_none(),
                "one unit too many"
            );
            kani::cover!(
                used == 1 && extra == usize::MAX && next.is_none(),
                "machine-word overflow"
            );
            kani::cover!(
                used > limit && extra == 0 && next.is_none(),
                "reject inconsistent prior usage"
            );
        }
    }

    #[cfg_attr(kani, kani::proof_for_contract(crate::heap::budget::charged))]
    #[cfg_attr(not(kani), test)]
    fn proof_interp_charge_contract() {
        #[cfg(kani)]
        check_charge(kani::any(), kani::any(), kani::any());
        #[cfg(not(kani))]
        for limit in [0, 1, MAX_VALUES, MAX_BYTES, usize::MAX] {
            for used in [0, 1, limit.saturating_sub(1), limit, usize::MAX] {
                for extra in [0, 1, limit, usize::MAX] {
                    check_charge(used, extra, limit);
                }
            }
        }
    }

    fn check_allocation(values: usize, bytes: usize, payload: usize, text: usize) {
        let next = allocation(values, bytes, payload, text);
        let slots = values as u128 + 1 + payload as u128;
        let total = bytes as u128 + text as u128;
        let room = slots <= MAX_VALUES as u128 && total <= MAX_BYTES as u128;
        assert_eq!(
            next,
            room.then_some((slots as usize, total as usize)),
            "charge one object slot and its entire payload within both budgets"
        );
        #[cfg(kani)]
        {
            kani::cover!(
                payload == 0 && text == 0 && next == Some((1, 0)),
                "empty object still costs a slot"
            );
            kani::cover!(
                next == Some((MAX_VALUES, MAX_BYTES)),
                "both dimensions exactly full"
            );
            kani::cover!(
                values == MAX_VALUES && payload == 0 && total == 0 && next.is_none(),
                "no room for the identity"
            );
            kani::cover!(
                slots == 1 && bytes == MAX_BYTES && text == 1 && next.is_none(),
                "the second charge fails"
            );
            kani::cover!(
                payload == usize::MAX && next.is_none(),
                "the object slot would wrap"
            );
        }
    }

    #[cfg_attr(kani, kani::proof)]
    #[cfg_attr(kani, kani::stub_verified(crate::heap::budget::charged))]
    #[cfg_attr(not(kani), test)]
    fn proof_interp_heap_reservation() {
        #[cfg(kani)]
        check_allocation(kani::any(), kani::any(), kani::any(), kani::any());
        #[cfg(not(kani))]
        for values in [0, MAX_VALUES - 1, MAX_VALUES, usize::MAX] {
            for bytes in [0, MAX_BYTES, usize::MAX] {
                for payload in [0, MAX_VALUES - 1, usize::MAX] {
                    for text in [0, 1, MAX_BYTES, usize::MAX] {
                        check_allocation(values, bytes, payload, text);
                    }
                }
            }
        }
    }
}
