# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

Those of a paused RFC stay in the RFC.

## RFC 0043: Join arrays with `+` and grow them with `+=`

The [proposal](0043-array-operators.md) makes `a + b` a new array and `a += b` the short form of `a = a + b`.

- **123. Should arrays have `+` and `+=`, for two arrays of the same type only?** I recommend yes. One element is `items += [item]`, and it must cost no more than `appending(item)`.
- **124. Should `appending(contentsOf:)` go when they are there?** I recommend yes, so that there is one spelling. `appending(item)` stays.
- **125. Should the guide teach `items += [item]` to grow a variable by one element?** I recommend yes. The existing places can wait for other work on those files.
- **127. Should `d[key, default: value]` read and update an entry, and replace `get(key, default:)`?** I recommend yes. `counts[word, default: 0] += 1` then names the entry once.
- **128. Should `merging` take a closure that decides for keys in both?** I recommend yes, beside the form without one.

## Answered lately

Questions 113 to 122 of [RFC 0042](0042-published-libraries.md#unresolved-questions) were all answered on 26 December 2026. Ryan confirmed the reading of answer 120 and the design for archives.

Questions 105 to 112 are in the paused [RFC 0039](0039-locale-formats.md#unresolved-questions), all answered on 26 December 2026.

The next free number is 129.
