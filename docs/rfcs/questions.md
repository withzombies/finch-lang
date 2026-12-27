# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

Those of a paused RFC stay in the RFC.

None is open.

## Answered lately

Ryan answered these on 26 December 2026.

- **154 to 159** in [RFC 0046](0046-library-updates-in-place.md) and **160 to 168** in [RFC 0047](0047-test-support.md): all yes.
- **169.** Yes: a negative number in a factory of `Duration`, or as a factor, stops the program. A program that wants at least zero writes `max(0, n)`.
- **170.** Yes: `strings.parseInt` and `strings.parseFloat64` go. `Int.parse` and `Float64.parse` stay.
- **171.** Yes: `sql.exec(db, ...)` goes. `db.execute(...)` stays.
- **172.** Yes: a `where` on a struct, class or enum is checked.
- **173.** Yes: a trait that repeats a method name of its supertrait is refused.
- **174.** Yes: a trait requires a property with `var count: Int`, without `{ get }`.
- **175.** No: `query` on an ordinary PostgreSQL or MySQL pool does not refuse to write. A read pool does.
- **176.** No short form of `sorted(byKey:)` for the largest first.
- **177.** Yes: `a - b` of two durations names the line of the program when it goes below zero. Not built yet.
- **178.** Yes: `strings.parseInt(_:radix:)` becomes `Int.parse(_:radix:)`. Not built yet.
- **179.** `Duration.zero()` keeps its parentheses.
- **180.** No `sum()` for an array of texts. `join` stays the way to put them together.
- **181.** Yes: a method that changes a value under a lock and never waits finishes before a cancellation takes effect.
- **182.** Yes: `finch lint --fix` also turns `case .err(_) => #expect(false)` into `#require`. Not built yet.
- **183.** Yes: the tests of the library are converted with that fix, in one commit of their own.

Questions 144 to 153 of [RFC 0045](0045-smaller-traits.md#unresolved-questions) were answered on 26 December 2026.
Questions 136 to 143 of [RFC 0044](0044-collections.md#unresolved-questions) were answered on 26 December 2026.
Question 139 of [RFC 0041](0041-operators-for-library-types.md#assignments-for-every-operator) was answered on 26 December 2026: every operator gets its assignment, except `??`, `&&` and `||`, which can skip their right side.
Questions 129 to 135 of [RFC 0044](0044-collections.md#unresolved-questions) and 123 to 128 of [RFC 0043](0043-array-operators.md#unresolved-questions) were answered on 26 December 2026.

Questions 113 to 122 of [RFC 0042](0042-published-libraries.md#unresolved-questions) were all answered on 26 December 2026. Ryan confirmed the reading of answer 120 and the design for archives.

Questions 105 to 112 are in the paused [RFC 0039](0039-locale-formats.md#unresolved-questions), all answered on 26 December 2026.

The next free number is 184.
