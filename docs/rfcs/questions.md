# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

## SQL

72. **Should a `Bool` in a row accept only 0 and 1?** SQLite and MySQL store a `Bool` as an
    integer. `row.bool("done")` refuses every integer except 0 and 1. `row.decode()` takes
    any integer except 0 as true, so the same 7 is an error in one and `true` in the other.
    Recommended: 0 and 1 in both. A 7 in such a column is a mistake in the data or in the
    choice of the column. This is a breaking change for programs that store other numbers.

The next free number is 73.
