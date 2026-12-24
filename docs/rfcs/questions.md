# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

## Defaults and constants

From [Defaults and constants that hold whole values](open/declaration-values.md).

**61. Should every default outside a class be a constant, and should constants grow to lists, dictionaries,
structs and enum cases?** Then `let sizes: [Int] = [180, 360]` and `let limit: Limit = Limit()` work. The
alternative is any expression, run for each new value, as Swift does. Then `Settings()` could read a
file, wait or trap where the caller sees nothing.

Recommendation: yes, constants. More can be allowed later without breaking a program.

**62. Should fields of classes and actors keep defaults that run for each new object?** They do today, although
the guide says otherwise. 214 places use it, most of them so that each object has a lock of its own.

Recommendation: yes, and correct the guide.

**63. Should values of enum cases have defaults, while patterns still name every value?** Then
`case hello(name: String, isMuted: Bool = false)` works, and a decoder uses the default for a missing key. A new
value breaks no place that builds the case, but the compiler still shows each place that reads it.

Recommendation: yes. The evidence in existing code is thin. The gain is in messages that grow.

**64. Should `static let` in an `impl` hold constants, and only constants?** `Bird.heaviest` works. Nothing is made at
first use, and atomics stay at module level. The columns of `wisp_orm` are made by a call, so they need
a change in that library first.

Recommendation: yes.

The next free number is 71.
