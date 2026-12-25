# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

Those of a paused RFC stay in the RFC.

## [Exact decimals of a fixed size, and money that knows its currency](open/decimal-and-money.md)

- **104.** **`Decimal` is now a type of the library behind `import decimal`. Do the literals of stage 3 go?** `let rate: Decimal = 0.0725` and `price * 3` would make the compiler know one type of the library again, which the explicit import ended. Without them a program writes `Decimal.parse("0.0725")?`, `Decimal.of(units: 725, scale: 4)` and `price * Decimal(3)`. The format codes `{x:.2f}` and `{x:,}` would stay as stage 3. How an f-string could hand a code to a type of the library was not looked at. *Recommendation:* yes, leave the literals out and keep the format codes.

The next free number is 105.
