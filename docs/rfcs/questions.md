# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

Those of a paused RFC stay in the RFC. The next free number is 104.

## [Arithmetic operators for number types of the library](open/operators-for-library-types.md)

- **101.** **No mixed forms at first, so `wait.scaled(by: 3)` and not `wait * 3`, and no `end - start` that gives a duration?** *Recommendation:* yes. If they are missed, two closed traits can follow: one for a type times its one kind of factor, one for a point and its distance. Every other language with operators allows these, so this is the rule most likely to be regretted.
