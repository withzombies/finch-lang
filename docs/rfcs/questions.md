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

The price in the first test: 15% more memory. Most programs with one task got faster, one got 23%
slower. It is written in C and would serve every allocation of a Finch program. The other
ways are an allocator of our own, which means much more unsafe code to prove, or a line of its
own only for objects that are shared.

Recommendation: wait for the study that runs now (`wip/allocator-study`). It checks Linux, x64,
the size of programs, the sanitizers and Miri. Say yes only if one task does not get slower.

The next free number is 59.
