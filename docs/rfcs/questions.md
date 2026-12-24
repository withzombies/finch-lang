# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

## Optionals and tuples

From [Return a value where an optional is expected](open/optional-values.md). Questions 61 to 66 are
kept for the RFC about values in declarations, which is being written.

**67. May `if let`, `guard let` and `while let` take a tuple of names apart?** Today
`guard let (a, b) = pair()` needs `guard case let .some((a, b)) = pair()`, and 51 of 62 places in the
library and in Wisps avoid that form. It would take names, `_` and nested tuples, nothing else.

Recommendation: yes. It is small and does not depend on the others.

**68. Does a value become `.some(value)` where `T?` is known?** Then `return n` works in a function that
returns `Int?`, and `ring: 41` for a field of type `Int?`. It adds one layer and never wraps a value that
is an optional already, a case with a leading dot, or a value whose type is only known from a neighbor.
No program that compiles today changes its meaning. Against it: `.some` stays necessary in a few places,
so Finch has two forms, and today's error message is already exact.

Recommendation: yes, together with 70. "No" is a reasonable answer here, unlike for 67.

**69. If 68 is yes: does `x == 3` work for `x: Int?`?** For `==` and `!=`, with the optional on the left. `<` stays
refused, since a missing value has no order. Comparisons are a third of every `.some(` that we counted.

Recommendation: yes.

**70. If 68 is yes: does a lint that is on by default remove a `.some` that is not needed?** It has an automatic fix.
Without it Finch keeps two spellings for good.

Recommendation: yes.

The next free number is 71.
