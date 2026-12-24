# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

## Results of parallel tasks

**71. May an update of a `tasks.Combinable` finish even if its task is cancelled?**
Several tasks collect results in a `Combinable`, for example a list. Each `record` copies
the list so far, because a cancelled update must leave the old one behind. So the work
grows with the square of the number of results: 80,000 records in one part cost 5.76
billion instructions, and 0.59 billion without the copy.

- **Yes (recommended).** The update takes the list out, changes it in place and puts it
  back. A cancellation waits until then, as it does for the `==` of a map key. If the
  closure itself waits, for example for a server, a time limit no longer cuts that short.
  The documentation then says to do such work before `record`.
- **No.** Everything stays as it is. For large lists, use a `Mutex` with `withLock`, which
  already changes a list in place.

The next free number is 72.
