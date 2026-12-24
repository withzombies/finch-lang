# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

## Memory for objects that several tasks use

**58. May the runtime use its own memory allocator, mimalloc?** The system places small
objects of different tasks next to each other, on one cache line. The cores then take this line
from each other all the time. So 8 tasks that share nothing were 7 to 16 times slower than one
in a small test on macOS, and about 12 times on Linux in most runs. With mimalloc it was 1.6 to
1.7 times on macOS. It gives each thread memory pages of its own.

The study is done. A rule in the compiler cures the same fault without a new dependency: an object
that a new task captures itself gets 128 bytes of its own. Eight tasks against one on Linux, median
and worst of 10 runs:

| | today | rule in the compiler | mimalloc |
|---|---|---|---|
| Objects | 8.3 (21) | 1.2 (1.4) | 1.1 (1.5) |
| Closures | 1.1 (2.5) | 1.4 (1.7) | 1.3 (1.6) |
| Closures, with the faster locks that wait for this | 16.5 (28) | 1.3 (1.6) | not measured |

With the rule one task stays within 2%, except for a test of closures alone (2 to 4%). A million small objects
behind an actor or a mutex take no more memory. mimalloc makes one task 20 to 35% faster where much is
allocated, but a video call with 50 people needs 421 MB instead of 245, and Miri and ASan cannot check
a program that uses it. x64 was not measured.

Recommendation: no mimalloc. The rule is being built on `wip/shared-lines`. The speed of one
task can be a question of its own later.

## Files

**59. Should several tasks be able to share a file that is open for reading?** An `io.File` stays on
one task, because `read` moves one position that all its users share. So a web server that sends
the same film to 100 people opens it 100 times, and a handler cannot keep one open file.
`Answer.file` works that way today, and it is correct, but not what our rule about handles asks for.

Since `file.reader(at:)` reads by position, the runtime could already share the descriptor. The new part
is a type without a position, for example `io.SharedFile.open(path)` with `reader(at:)` and `size()`.
It would be `Send`, and `Answer.file` would take it too. Each reader has its own position and stays on one task.

Recommendation: yes, as a small step of its own. `io.File` stays as it is.

## The HTTP server

**60. May a request cost about 4 microseconds more, so that a waiting server needs a third of the memory?**
`http.Server` starts a task for every client it may ever serve, before the first one comes. A new version
keeps 16 tasks waiting and starts more when clients come. Medians of 9 rounds on a Mac mini M4 with other
work on it, for a handler that does almost nothing:

| | today | 16 waiting |
|---|---|---|
| Memory of a waiting server | 27.7 MB | 8.8 MB |
| CPU per request, 1 client | 39.4 us | 2.4% less |
| 16 clients | 40.5 us | 11.9% more |
| 256 clients | 41.0 us | 8.9% more |
| Most of 50 clients on one thread | 8 to 11 | 6 to 7 |

With `maxInFlight: 10_000` a waiting server takes 187 MB today. The goal was at most 5% more CPU, and two rounds of work
did not reach it. Each accepted client wakes the next waiting task, and with few of them that one is more
often on a sleeping thread. With 64 waiting tasks the cost is lower (4 to 6%), but clients gather on
one thread again. Linux and the full tests are still to do.

Recommendation: yes. A handler that does real work hardly notices 4 microseconds, and every server
gains the memory and the even spread. The new version is on `wip/http-places`.

The next free number is 61.
