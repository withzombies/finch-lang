# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

## [Numbers, dates and money in the format of the reader](open/locale-formats.md)

- **90.** **Does `money` refuse a `Float64`?** *Recommendation:* yes: it takes a `money.Money` of [the RFC below](open/decimal-and-money.md), and waits for that one.

## [Exact decimals of a fixed size, and money that knows its currency](open/decimal-and-money.md)

- **92.** **96 bits and 28 digits, and not 64 bits and 18?** *Recommendation:* yes. It costs 1.7 ns for an addition, and a price times a rate fits.
- **93.** **Is `Decimal` a type without an import, like `Int`, with `Money` and `Currency` in a module `money`?** *Recommendation:* yes.
- **94.** **Is adding two currencies a `Result`, and not a trap?** *Recommendation:* yes. The currency of a row is data.
- **95.** **Does a `Decimal` that does not fit stop the program, as an `Int` does, with `checkedAdd` beside it?** *Recommendation:* yes.
- **96.** **Later, a literal and operators for `Decimal` in the compiler?** *Recommendation:* yes, but decided again when the library is in use.
- **97.** **JSON as a text, `"19.99"`?** *Recommendation:* yes.

Those of a paused RFC stay in the RFC.

The next free number is 98.
