# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

Those of a paused RFC stay in the RFC.

## RFC 0045: Smaller traits that compose

- **144. Should generic code use the total order, so that `nan == nan` and `1.0 < nan` are true there, and no `PartialOrd` exists?** I recommend yes.
- **145. Should the number traits be the seven above, with `*`, `/` and `%` independent, and `sum()` for every `Zero`?** I recommend yes.
- **146. Should tuples, `Bool`, optionals and arrays have an order, with `false` and `nil` first, and `sorted(byKey:)`?** I recommend yes.
- **147. Should `Clock` lose its time zone?** I recommend yes.
- **148. Should streams and files be split as shown, without `flush`?** I recommend yes.
- **149. Should `SqlReader` be split off, with `executeReturning`?** I recommend yes.
- **150. May a trait ask for a property, so that `count` is written the same everywhere?** I recommend yes, before `Container` is built.
- **151. Should `Default` go too?** Its only generic function is used by nothing but tests. I recommend yes. `Zero` covers numbers.
- **152. Should the six unused traits and the `...With` functions go, the five others merge, and `FromText` come?** I recommend yes.

## Answered lately

Questions 136 to 143 of [RFC 0044](0044-collections.md#unresolved-questions) were answered on 26 December 2026.
Question 139 of [RFC 0041](0041-operators-for-library-types.md#assignments-for-every-operator) was answered on 26 December 2026: every operator gets its assignment.
Questions 129 to 135 of [RFC 0044](0044-collections.md#unresolved-questions) and 123 to 128 of [RFC 0043](0043-array-operators.md#unresolved-questions) were answered on 26 December 2026.

Questions 113 to 122 of [RFC 0042](0042-published-libraries.md#unresolved-questions) were all answered on 26 December 2026. Ryan confirmed the reading of answer 120 and the design for archives.

Questions 105 to 112 are in the paused [RFC 0039](0039-locale-formats.md#unresolved-questions), all answered on 26 December 2026.

The next free number is 153.
