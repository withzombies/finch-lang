// Hindsight belongs outside the historical message. Check the old wording
// and the later evidence in the actual exchanges before adding a link.
import assert from "node:assert/strict";
const name = n => typeof n==="number" ? "a-"+n : n;
export function connectChanges(story,lookup) {
  const contents = entry => [entry.prompt,entry.artifact,...entry.replies.map(r=>r.text)].join("\n");
  const locate = record => story.find(s=>s.record===record||s.lead===record);
  function link(label,from,original,to,evidence,note) {
    const next=locate(name(to));
    assert.ok(next,"Destination "+to);
    assert.match(contents(lookup.get(name(to))),evidence,"Later evidence in "+to);
    for(const key of [from].flat()) {
      const start=locate(name(key));
      assert.ok(start && story.indexOf(start)<story.indexOf(next),key+" → "+to);
      assert.match(contents(lookup.get(name(key))),original,"Earlier evidence in "+key);
      (start.changes??=[]).push({label,note,to:next.record});
    }
  }
  const draft=(...args)=>link("The sketch changed",...args);
  const changed=(...args)=>link("Changed later",...args);
  const refined=(...args)=>link("Refined later",...args);
  const build=(...args)=>link("Built differently",...args);
  const web=(...numbers)=>numbers.map(n=>"web-"+n);

  draft("web-2",/await/,"web-25",/par let/,"`await` gave way to `par let`. Starting work is explicit. Reading its value waits for it.");
  build(web(12,13,44,45,63),/movable|relocat|growing/i,"launch",/guarded stacks/i,"The first runtime used fixed stacks with guard pages. Moving them safely would also mean fixing up compiler-generated pointers.");
  draft(web(17,18,19),/go \{/,"decisions",/detached/,"The handoff survived. Finch keeps child tasks inside a scope, so this loose `go` block disappeared.");
  draft(web(20,23,28,29,49),/channel/i,"channels",/internal/i,"Channels moved inside the standard library. Callers use scoped work, iteration and typed service calls.");
  draft("web-21",/yield-while-locked/,82,/suspension.*allowed/i,"Waiting inside a mutex became legal. The runtime can diagnose slow locks and deadlocks.");
  changed("web-61",/\.fnch/,"extension",/\.finch/,"The name stayed. The file extension gained its missing vowel, from `.fnch` to `.finch`.");
  draft(web(24,25,26,46,61,65),/throws|\btry\b/,"throw",/Errors are values/,"The early `try` and `throws` examples became `Result<T, E>` with postfix `?`.");
  draft("web-28",/withConnection/,49,/pool\.checkout/,"A checkout later became a reference-counted value. The pool gets it back when the last owner lets go.");
  draft("web-29",/actors/i,65,/closure-based/,"An actor became a library type, `Service<State>`. A closure tells its one owner what to do.");
  draft("web-43",/newtype/,"newtype",/ordinary structs/i,"A one-field struct and explicit forwarding replaced the proposed `newtype` and automatic delegation.");
  draft(web(46,61),/some [JT]/,"decisions",/some SpecificTrait/,"Ryan picked a single spelling for generic parameters and dropped `some Trait`.");
  build(web(47,48,54),/4.word|3.word|four.word/i,"gap-audit",/2-word boxed/,"The four-word `any Trait` experiment became two words in v1, a boxed payload pointer and a witness table pointer.");
  draft("web-48",/mutating/,"copy",/immutable struct/,"Struct methods lost implicit writeback. A caller assigns the replacement, often with `copy`.");
  build(web(53,55),/\bC\b|rt\.c|Phase 1/i,"web-62",/rust/i,"The runtime sketches were in C. The implementation moved to Rust and kept a C ABI.");
  draft("web-59",/defer/,39,/onExit/,"`scoped` pairs the operation with `onExit`. The compiler still guarantees cleanup when a task is cancelled.");
  draft("web-60",/newtype/,"newtype",/Removed/,"The handoff still includes `newtype`. Ordinary structs took its place.");
  draft("web-60",/defer/,"decisions",/defer/,"The first design pass removed `defer` and the `some` shorthand.");
  build("web-64",/epoll/,"linux",/io_uring/,"The Linux sketch used `epoll`. The ARM64 port went with `io_uring`.");
  changed("start",/protocols/,"decisions",/Traits everywhere/,"The opening brief called them protocols. The design book settled on traits.");
  changed("book",/design book/i,"guide",/deprecate/i,"The planning book became a historical record. A new guide would teach Finch to users.");
  refined("decisions",/try. and .catch/,"throw",/eliminate try and catch/,"The open error-handling question closed with `Result<T, E>`, `match` and postfix `?`.");
  refined("decisions",/Acyclic/,13,/keep Acyclic internal/,"Both properties became inferred. Only `Send` appeared in public bounds.");
  draft(12,/Require .mutating/,"copy",/immutable struct/,"Astra first suggested `mutating`. Struct methods ended up returning replacements.");
  refined(13,/reserve .weak/,34,/stored class properties/,"Ryan came back to `weak` for stored class properties. Closure capture lists stayed out.");
  refined(["copy","channels"],/copy.*visibility|visibility.*copy/i,106,/public/,"Construction and `copy` stayed paired. Public visibility became automatic when all hidden fields have defaults and there’s no explicit initializer.");
  draft(17,/snapshot/,25,/task-local environment/,"An escaping closure can share the original mutable binding within one task.");
  changed(18,/compile.time reflection/i,21,/without exposing compile-time reflection/,"The aim was serialization and debugging. Synthesized traits met it without a public reflection API.");
  refined(19,/cursor\(\)/,86,/cursor\(in:/,"A direct `cursor()` call gained a scope argument. A `for` loop supplies the scope for you.");
  draft([21,22,109,110],/@derive/,112,/struct Point: Encode, Debug/,"The `@derive` marker disappeared. Listing the traits on the type requests synthesis.");
  draft([25,26],/unique resource|noncopyable/i,"ownership",/without move-only/,"Files and other resources became reference-counted classes. Passing a handle can share its lifetime.");
  draft(32,/closure capture lists/,34,/stored class properties/,"Only stored properties got `weak`. Astra’s proposed weak closure captures were left out.");
  refined([39,47],/checkout|withConnection/,49,/pool\.checkout/,"A pool lease became an ordinary `checkout()`. An escaping reference keeps it checked out.");
  draft(45,/@escaping/,46,/inferred escape analysis/,"The compiler infers whether a closure escapes. Callers use an ordinary closure type.");
  changed(56,/type Item/,59,/associatedtype Item/,"`type Item` felt unfinished. The fourth alternative, `associatedtype Item`, kept the declaration explicit.");
  refined(59,/func cursor\(\)/,86,/cursor\(in:/,"The item type stayed. Manual iteration gained an explicit scope in `cursor(in:)`.");
  draft(62,/Actor<State>/,65,/Service<State>/,"A second actor type proved unnecessary. `Service<State>` could run typed closures on its owner.");
  changed([65,67],/scope\.serve/,70,/factory must return/,"One startup contract won. Even a factory that can’t fail returns `.ok(value)` with `Never` as its error type.");
  refined(71,/remaining, false/,75,/enum Reservation/,"The tuple stayed. A named enum replaced the unexplained Boolean in the reservation example.");
  draft(76,/Compiler warnings/,82,/No compiler warnings/,"Suspending inside a mutex stayed legal. Runtime diagnostics replaced the proposed compiler warning.");
  changed(79,/both .sync.withLocks/,80,/two-mutex/,"The collection version went on hold. The next draft accepted just two locks.");
  changed([80,81],/two[- ]mutex|two locks/i,82,/2–10/,"Two grew to 2–10 distinct locks through fixed signatures. Acquisition uses a stable order.");
  draft(89,/Option B initially/,91,/Lazy demotion is settled/,"A second look at Gemini’s array changed the recommendation. Demote an eligible buffer only at a proven exclusive write.");
  changed([99,100,101,103],/pub init/,106,/No additional syntax/,"The bare `pub init` marker went away. Finch inferred visibility from the fields.");
  changed(101,/Any private field/,103,/private fields with defaults/,"A hidden field no longer forced a handwritten constructor if it already had a default.");
  draft(114,/Require every field/,115,/Missing fields use declared defaults/,"Strict decoding kept one exception. A declared default can supply a missing field.");
  changed(120,/fetchAdd/,121,/counter.add/,"`fetchAdd` kept returning the old value. Ryan asked for a second operation, `add`, that returns the new one.");
  draft(138,/recommendation — Option B/,140,/first published outcome wins/,"Astra first favored a strict cutoff. The first published outcome won, so a delayed timer can lose to finished work.");

  const review=n=>"review-"+n;
  refined(web(38),/cycle collector/,review(23),/Exchange 38/,"Astra raised the hidden reference problem again. Ryan pointed back here, and the review turned it into a regression case.");
  refined("decisions",/par let/,review(55),/first read/,"A local closure can capture a pending `par let`. Waiting until the first read keeps the fetch running alongside other work.");
  refined("cancel",/sibling cancellation/,review(56),/first recorded failure/,"A parent can fail at the same time as a child. The first recorded failure wins.");
  refined(13,/Send/,review(17),/shareable/i,"The socket design became an explicit example of a shareable handle. An ordinary mutable class stays task-local.");
  refined(19,/cursor/i,review(35),/break/,"A loop releases its own reference on `break`. Ryan wanted another reference to keep working.");
  refined(46,/closure/i,review(17),/execute more than once/,"Inferring escape wasn’t enough. A helper that hands off a capture must also be unable to do it twice.");
  refined(67,/service/i,review(41),/outcomeUnknown/,"A shutdown can leave a caller unsure whether the work happened. The review separated that outcome from a request that never ran.");
  refined(97,/cleanup/,review(57),/scoped/,"Could cleanup checks survive an indirect call? Only when the compiler could still prove the same restrictions.");
  refined(119,/Field</,review(52),/ambiguousNull/,"Nested optionals raised another problem. Two distinct values can turn into the same JSON null.");
  refined("parmap",/completion order/,review(4),/1024/,"The ordering decision stayed. A separate review asked how many jobs could start before any finished.");
  refined(132,/merge/,review(37),/opening|open/i,"An error opening one source should reach the consumer as a value while the other sources keep running.");
  refined(134,/Single Flight/i,review(47),/generation/,"A replacement load needs a fresh generation. Otherwise the old response can repopulate a cache after invalidation.");
  refined(140,/timeout|outcome/,review(39),/caller/,"Timeouts would run on the calling task. Its database connection could stay local.");
  draft(review(1),/monotonic deadline/,review(2),/keep the chosen timeout/,"Astra reconsidered enforcing a hard cutoff. Ryan kept first publication wins.");
  draft(review(6),/least surprising/,review(7),/return signatures/,"The `sending` return in option A was only a proposal. Ryan caught it before it made it into the book.");
  refined([review(8),review(9),review(14)],/socket/i,review(17),/Thread-safe sockets/,"The review separated a shareable socket handle from the general rule for giving away a task-local object.");
  draft([review(53),review(54)],/closure/,review(55),/Local closures wait/,"After working through the compiler’s lowering, Astra switched to C. The wait can happen inside the closure.");

  build("approval",/status: u8/,"gap-audit",/OutcomeHeader/,"The three outcomes survived. The implemented ABI wrote the payload to a buffer and returned a status byte.");
  refined("gap-audit",/finchc/,"project",/cargo/,"Package workflows got a command of their own. `finch` handles projects, tests and formatting.");
  changed("guide",/stdlib-book/,"reader",/unified/,"The separate standard library reference joined the user guide in a single book.");
  changed("batteries",/bignum/,"native",/Cranelift/,"The Finch API stayed. Low-level operations such as floating-point bit conversion moved into compiler or Rust primitives.");
  refined("batteries",/postgres/i,"sql",/mysql/i,"The database plan expanded into a shared SQL API for SQLite, PostgreSQL and MySQL.");
  changed(["archiver","live"],/archiv/i,"whole-site",/assets/,"One page and its assets weren’t a site. The crawler had to follow links inside the original web root.");
  changed("whole-site",/budget/,"no-cap",/unbounded/i,"Small default limits gave way to unbounded fan-out, with a limit available on request.");
  refined("no-cap",/unbounded/,"pool",/shared/i,"A single optional worker budget could cover fetching, processing and writing together.");
  refined(["pipeline","par-style","queue"],/pipeline|par let/i,"report",/streams.worklist/,"The fixed jobs kept `par let`. A self-feeding worklist took over the growing set of URLs.");
  refined("report",/\.parMap/,"walkthrough",/tryParMap/,"The crawler gained `tryParMap` so each stage could propagate an error without unwrapping it by hand.");
}
