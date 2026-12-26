# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

Those of a paused RFC stay in the RFC.

## RFC 0044: Collections with a purpose, beside small native ones

- **143. May an `impl` block also hold the methods of the supertraits?** I recommend yes. It makes splitting a trait free for the types that have both halves.
- **141. Should the traits `Lookup`, `Keyed`, `Indexed`, `KeyedLiteral`, `ListLiteral` and `Addable` open `[]`, literals and `+` to every type, with fixed meanings?** I recommend yes. [The section](0044-collections.md#a-variant-replaces-its-native-type-without-other-changes) has the table.
- **142. Should updates in place for methods of library types come first, with an RFC of their own?** I recommend yes.
- **140. Should `DefaultDict` get `[]` after all, as an optional like every dictionary, with `value(for:)` for the default?** I recommend yes. It would change answer 131.
- **136. Should all containers share one trait, `Container`, with `count()` to implement and the common methods as defaults, and no traits for changing or looking up?** I recommend yes. [The section](0044-collections.md#one-trait-for-all-of-them) has a program that runs today.

## RFC 0041: Arithmetic operators for number types of the library

- **139. Should integers get `&=`, `|=`, `^=`, `<<=`, `>>=`, `&+=`, `&-=` and `&*=`?** I recommend yes. The standard library writes the long form in 60 places. Only integers get them, no other type.

## Answered lately

Questions 129 to 135 of [RFC 0044](0044-collections.md#unresolved-questions) and 123 to 128 of [RFC 0043](0043-array-operators.md#unresolved-questions) were answered on 26 December 2026.

Questions 113 to 122 of [RFC 0042](0042-published-libraries.md#unresolved-questions) were all answered on 26 December 2026. Ryan confirmed the reading of answer 120 and the design for archives.

Questions 105 to 112 are in the paused [RFC 0039](0039-locale-formats.md#unresolved-questions), all answered on 26 December 2026.

The next free number is 144.
