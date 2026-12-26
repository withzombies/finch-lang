# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

Those of a paused RFC stay in the RFC.

## RFC 0044: Collections with a purpose, beside small native ones

The [proposal](0044-collections.md) adds types with named operations and removes four that nobody uses.

- **129. Should `collections` get `DefaultDict`, `Deque` and `PriorityQueue`, with named operations?** I recommend yes, in that order.
- **130. Should `Queue`, `Stack`, `Counter`, `MultiMap` and `mem.RingBuffer` go?** I recommend yes.
- **131. Should `DefaultDict` stay without `[]`?** I recommend yes. `value(for:)` reads and `updating` changes.
- **132. Should an `OrderedDict` wait until a program needs it?** I recommend yes.
- **133. Should the array functions that `iter` and `collections` both have stay only in `collections`?** I recommend yes.
- **134. Should sets get `filter`, and arrays `min()` and `max()`?** I recommend yes.

## Answered lately

Questions 123 to 128 of [RFC 0043](0043-array-operators.md#unresolved-questions) were answered on 26 December 2026.

Questions 113 to 122 of [RFC 0042](0042-published-libraries.md#unresolved-questions) were all answered on 26 December 2026. Ryan confirmed the reading of answer 120 and the design for archives.

Questions 105 to 112 are in the paused [RFC 0039](0039-locale-formats.md#unresolved-questions), all answered on 26 December 2026.

The next free number is 135.
