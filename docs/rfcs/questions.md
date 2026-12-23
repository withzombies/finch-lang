# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

## Reading SQL rows one at a time

[RFC](open/streaming-queries.md#unresolved-questions).

7. **May a task from an outer scope get `.busy`, although it only had to wait?** This was
   written before each transaction got its own connection, which may make it unnecessary.
   *Recommended: do not answer yet. I will check it against the new rules first.*

## Tasks that move between threads

[RFC](open/task-migration.md#unresolved-questions). The test mode can be built and run
without these answers. They matter before moving becomes the default.

13. **Which slowdown is acceptable for a contended lock?** *Recommended: 10%.*
14. **May the default use a time threshold such as 100 µs?** Only a policy with one has
    kept up on a contended lock so far.
15. **Is a written rule enough for Rust libraries with hidden thread-local state?** The
    alternative is a key in `finch.toml` that makes such a binding stay on its thread.
16. **Should `finch check` mention a handle that keeps its task on one thread?**
17. **May a future that is `Send` move during a call?**
18. **May `finch-rt` use loom for tests?**
19. **Which computers may run the 72 hour tests?**

## HTTP bodies in pieces

[RFC](open/http-bodies.md#unresolved-questions). Asked for by Wisps. *Recommended: yes* to all.

38. **One method `begin` that is asked when the headers are there,** instead of the two methods that
    Wisps proposed? A wrapper that forgets to pass it on then fails visibly.
39. **A new type `Answer` for a reply in pieces,** instead of a stream inside `Response`? Middleware
    that reads a body then has to say what it does with a stream.
40. **May the server read and drop a refused body for up to 30 seconds, by default?** Otherwise
    Firefox shows its own error page, and may send the request twice.
41. **May the server cut off a client that takes less than 500 bytes a second of a reply?** Today such
    a client keeps its place without a limit.
42. **Should `MultipartReader` be in the standard library?**

## A cache that loads each value once

[RFC](open/sync-cache.md#unresolved-questions). Asked for by Wisps. *Recommended: yes* to all.

48. **Is a bound by number enough for now?** Weights could follow.
49. **Does the time of a value start when its load starts?** Wisps proposed the end of the load.
50. **If loading anew fails while an old value is still served, does that caller get the error?**
51. **Shall the program stop if a load asks for its own key?** Otherwise it would wait forever.
52. **May a test pass its own clock,** with a new `time.elapsed`?
