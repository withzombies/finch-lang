//! Native IEEE-754 libm operations for `stdlib/core/math.finch`.
//! Each entry point has precisely the arguments of its Finch declaration.

#[builtin("math", Pure)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_math_sqrt(x: f64) -> f64 {
    x.sqrt()
}

#[builtin("math", Pure)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_math_sin(x: f64) -> f64 {
    x.sin()
}

#[builtin("math", Pure)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_math_cos(x: f64) -> f64 {
    x.cos()
}

#[builtin("math", Pure)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_math_tan(x: f64) -> f64 {
    x.tan()
}

#[builtin("math", Pure)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_math_exp(x: f64) -> f64 {
    x.exp()
}

#[builtin("math", Pure)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_math_ln(x: f64) -> f64 {
    x.ln()
}

#[builtin("math", Pure)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_math_log2(x: f64) -> f64 {
    x.log2()
}

#[builtin("math", Pure)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_math_log10(x: f64) -> f64 {
    x.log10()
}

#[builtin("math", Pure)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_math_floor(x: f64) -> f64 {
    x.floor()
}

#[builtin("math", Pure)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_math_ceil(x: f64) -> f64 {
    x.ceil()
}

#[builtin("math", Pure)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_math_round(x: f64) -> f64 {
    x.round()
}

#[builtin("math", Pure)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_math_pow(x: f64, y: f64) -> f64 {
    x.powf(y)
}

#[builtin("math", Pure)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_math_atan2(x: f64, y: f64) -> f64 {
    x.atan2(y)
}
