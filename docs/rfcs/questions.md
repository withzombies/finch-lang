# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

## [Numbers, dates and money in the format of the reader](open/locale-formats.md)

- **78.** **ICU4X, or tables of our own?** *Recommendation:* ICU4X.
- **85.** **Is the module called `intl`?** *Recommendation:* yes. `locale` would collide with the most natural name of a variable.
- **88.** **Money in this pass, although ICU4X calls that part experimental and passes 89.9% of Unicode's cases?** *Recommendation:* yes, as the last stage, and only if the amounts of the 30 most used currencies in 20 locales agree with Node.
- **89.** **Options as style values, and not as labelled arguments?** *Recommendation:* yes. A style can be a constant and can be passed on.
- **90.** **Does `money` refuse a `Float64`?** *Recommendation:* yes, with `BigDecimal` and `money(minor:)` as the two ways in.
- **91.** **Do dates follow the calendar of the locale, so that `th` writes 2569?** *Recommendation:* yes. `-u-ca-gregory` in the tag turns it off.

Those of a paused RFC stay in the RFC.

The next free number is 92.
