# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

Those of a paused RFC stay in the RFC. The next free number is 104.

## [Arithmetic operators for number types of the library](open/operators-for-library-types.md)

- **98.** **Operators only through standard traits, with one type on both sides and as the result, as comparing works today?** *Recommendation:* yes.
- **99.** **Does `+` come together with `-`, and with nothing more?** *Recommendation:* yes. `Money` then has `+`, and a generic sum is given its start.
- **100.** **`/` and `%` through a trait `Divisible`, which stops for zero as `Int` does, and a lint in place of stricter rules?** *Recommendation:* yes, as Ryan said. `Decimal` and `BigDecimal` keep `div` with a scale and a rounding.
- **101.** **No mixed forms at first, so `wait.scaled(by: 3)` and not `wait * 3`, and no `end - start` that gives a duration?** *Recommendation:* yes. If they are missed, two closed traits can follow: one for a type times its one kind of factor, one for a point and its distance. Every other language with operators allows these, so this is the rule most likely to be regretted.
- **102.** **Only structs, only in the module of the type, and no waiting in the methods?** *Recommendation:* yes.
- **103.** **Do `Int` and `Float64` implement the traits, and does `bignum.NumericRing` go, with `add` renamed to `adding`?** *Recommendation:* yes.
