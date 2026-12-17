//! Native IEEE-754 `f64` libm transcendental math C-ABI intrinsics for Finch
//! (`stdlib/core/math.finch`).
//!
//! Zero external crate dependencies and zero `unsafe` blocks: compiles under
//! both default (`batteries`) and `--no-default-features` builds.

/// Unary `f64` libm operation dispatcher:
/// - `0`: `sqrt`
/// - `1`: `sin`
/// - `2`: `cos`
/// - `3`: `tan`
/// - `4`: `exp`
/// - `5`: `ln`
/// - `6`: `log2`
/// - `7`: `log10`
/// - `8`: `floor`
/// - `9`: `ceil`
/// - `10`: `round`
#[unsafe(no_mangle)]
pub extern "C" fn rt_batt_math_unary(op: i64, x: f64) -> f64 {
    match op {
        0 => x.sqrt(),
        1 => x.sin(),
        2 => x.cos(),
        3 => x.tan(),
        4 => x.exp(),
        5 => x.ln(),
        6 => x.log2(),
        7 => x.log10(),
        8 => x.floor(),
        9 => x.ceil(),
        10 => x.round(),
        _ => f64::NAN,
    }
}

/// Binary `f64` libm operation dispatcher:
/// - `0`: `pow` (`a.powf(b)`)
/// - `1`: `atan2` (`a.atan2(b)`)
#[unsafe(no_mangle)]
pub extern "C" fn rt_batt_math_binary(op: i64, a: f64, b: f64) -> f64 {
    match op {
        0 => a.powf(b),
        1 => a.atan2(b),
        _ => f64::NAN,
    }
}
