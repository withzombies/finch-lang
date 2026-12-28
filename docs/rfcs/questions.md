# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

Those of a paused RFC stay in the RFC.

- **197.** Should a module constant and a default argument accept every operator that a function body does? [The guide](../../guide/src/basics.md#checked-vs-wrapping-arithmetic) says they "use the same arithmetic as a function body", but the compiler evaluates only part of it there: it refuses `<` and the other comparisons of two computed values, `&`, `|`, `^`, `<<`, `>>`, `~`, `Float64` arithmetic and a truncating conversion. Recommended: yes, evaluate them with the rules of a function body, including its overflow errors, so that the sentence in the guide is true.
- **198.** Should `[T]` and `[K: V]` encode and decode through an `Encoder` or `Decoder` that a program writes? Today an array or a dictionary codes only through the encoder and decoder of the runtime, so a handwritten format cannot carry one. Recommended: yes, by calls on the `Encoder` and `Decoder` traits, with the runtime's own pair kept as the fast path.

- **219.** Should each try of a property test have a memory limit of its own, besides the limit of the test ([RFC 0050](0050-generated-tests.md))? Recommended: no.
- **225.** Should `finch test --coverage` leave out by default that `a ?? b` or `a?.b` always has a value ([RFC 0051](0051-untested-code.md))? In four modules of the library 1 of 13 such entries was worth a test. In 11 modules 2 of 19 were. Wisps has 65 of them, and none of the 4 that were read led to a test. Recommended: yes. One line would count them, `-v` would show them, and `--deny-untested` would not fail because of them.
- **226.** Should `zlibDecompress` and `inflate` refuse more bytes after the end of the data? They ignore these today, as Python's `zlib.decompress` does, while `gunzip` refuses them. Recommended: yes, because data is lost without a word otherwise.
- **227.** Should `http` accept a header value with bytes that are not ASCII? One such byte, for example in a file name, makes the whole message an error today, also when a server answers our client. RFC 9110 section 5.5 says to treat these bytes as opaque data. Recommended: yes for values, in the client and the server. A name stays ASCII.
- **228.** Should `parseRfc3339` accept only what RFC 3339 allows? Today it also reads `,` before a fraction, `+0100` without a colon and a year with a sign. Recommended: yes. It would still refuse second 60 of a leap second, which the RFC allows, because a `DateTime` cannot hold it.

## Answered lately

Ryan answered these on 26 December 2026.

- **154 to 159** in [RFC 0046](0046-library-updates-in-place.md) and **160 to 168** in [RFC 0047](0047-test-support.md): all yes.
- **169.** Yes: a negative number in a factory of `Duration`, or as a factor, stops the program. A program that wants at least zero writes `max(0, n)`.
- **170.** Yes: `strings.parseInt` and `strings.parseFloat64` go. `Int.parse` and `Float64.parse` stay.
- **171.** Yes: `sql.exec(db, ...)` goes. `db.execute(...)` stays.
- **172.** Yes: a `where` on a struct, class or enum is checked.
- **173.** Yes: a trait that repeats a method name of its supertrait is refused.
- **174.** Yes: a trait requires a property with `var count: Int`, without `{ get }`.
- **175.** No: `query` on an ordinary PostgreSQL or MySQL pool does not refuse to write. A read pool does.
- **176.** No short form of `sorted(byKey:)` for the largest first.
- **177.** Yes: `a - b` of two durations names the line of the program when it goes below zero.
- **178.** Yes: `strings.parseInt(_:radix:)` becomes `Int.parse(_:radix:)`.
- **179.** `Duration.zero()` keeps its parentheses.
- **180.** No `sum()` for an array of texts. `join` stays the way to put them together.
- **181.** Yes: a method that changes a value under a lock and never waits finishes before a cancellation takes effect.
- **182.** Yes: `finch lint --fix` also turns `case .err(_) => #expect(false)` into `#require`.
- **183.** Yes: the tests of the library are converted with that fix, in one commit of their own.
- **184.** Yes: the generated initializer of a struct takes the first closure after the parentheses without its label, as a class and a function do. `copy` still names every field.
- **185.** A private method is `E0234` when it is called and when it is used as a value. `E0339` stays for fields and constants. Built: the value is refused at the name of the method and has no further errors.
- **186.** Yes: `Feeder.push`, `Feeder.pushAll` and `Stream.toArray` can wait, so `onExit:` and `drop` refuse them. `tasks.withCancellation` is not part of this. Built.
- **187.** Yes: only the parameters that a generic type stores must be `Send` for its holder to be `Send`, for a local and an imported type alike. Built, whatever the order of the declarations.
- **188.** Yes: a warning of a build is coloured on a terminal, as an error and a warning of `check` are. Built: `finchc build`, `run` and `test` and the build path of `finch` print a warning in the colour of standard error, and as plain text into a pipe or with `NO_COLOR`.
- **189.** Yes: the cache of `finchc` and its `--no-cache` go. The fingerprints of `finch` are the only cache. Built: `finchc` writes no `.finch-cache/meta` and refuses `--no-cache` as an unknown option. The comparison of two module summaries and its tests and proofs are in `finch-sema`.
- **190.** Yes: the built-in `Channel<T>` goes, after its transfer tests move to `scope.spawn` or a service call with `move`. Built: the tests move a value into a `par let` child, and the type, `send`, `recv`, the channel publication of the MIR and the runtime functions are gone. `Channel` is an ordinary name that a program may declare. The prelude enum `SendError`, which only `send` returned, went with it.
- **191.** `node_modules` is an ordinary directory, for the compiler and the editor. Both skip directories that start with a dot, `target` and `bin` at the root. Built: `finch_sema::include_source_dir` is the one rule of `finchc`, `finch`, `finch fmt` and the editor, and the editor's own list with `node_modules` is gone. The `bin` part is the rule of `finch` and the editor: `finchc` knows no other programs of a package and reads `src/bin` as the module `bin`. `finch doctest` reads the Markdown files of a `node_modules` directory too.
- **192.** `E0421` and `E0423` both stay, each with one headline. `E0423` always says "cannot capture non-`Send` variable". Built: every captured variable gives `E0423`, also one from a plain `let`, and a note keeps what is known about a captured closure.
- **193.** Yes: `E0421` explains from the structure of the type why it is not `Send`, as `E0368`, `E0266` and `E0267` do. The reasons of library handles and Rust types stay. Built: a note names the stored value and the help says what to change.
- **194.** The MIR verifier keeps its own walk for functions entered by pointer or through a table. Only `MirModule::lends_unnamed` is shared. Built: the pass and the verifier ask that one method which parameter such a call lends, and a comment at each walk says why there are two.
- **195.** Yes: a pattern that can fail is an error in `let`, `var` and `for`, with a hint to use `guard let` or `match`. Tuples, enums of one case and `Result<T, Never>` stay accepted. It closes a hole in memory safety. Built: the error is `E0312`. MIR has one binder for patterns, which tests the case in these statements too and stops the program if it is another.
- **196.** Yes: the exception to privacy for packed files goes. `fs` gets no `pub` entry point for it: any program could pass one a forged number. Built: the compiler makes the body of the generated `root()` and finds the two private functions of `fs` by their declarations. A program only holds an index into its list of packed files, which the runtime checks, and no address is an `Int`.
- **199.** Yes: `#{1, 2}` is a set and `#{}` an empty one, with the trait `SetLiteral` for other types. `Set` and `OrderedSet` keep `[1, 2]` where a set is expected, because `Set.from` takes an array too. `Array<T>()` and `Dictionary<K, V>()` follow the rule for declared types, and a literal acts like the call of its trait. Built, with the empty set as a constant.

Questions 144 to 153 of [RFC 0045](0045-smaller-traits.md#unresolved-questions) were answered on 26 December 2026.
Questions 136 to 143 of [RFC 0044](0044-collections.md#unresolved-questions) were answered on 26 December 2026.
Question 139 of [RFC 0041](0041-operators-for-library-types.md#assignments-for-every-operator) was answered on 26 December 2026: every operator gets its assignment, except `??`, `&&` and `||`, which can skip their right side.
Questions 129 to 135 of [RFC 0044](0044-collections.md#unresolved-questions) and 123 to 128 of [RFC 0043](0043-array-operators.md#unresolved-questions) were answered on 26 December 2026.

Questions 113 to 122 of [RFC 0042](0042-published-libraries.md#unresolved-questions) were all answered on 26 December 2026. Ryan confirmed the reading of answer 120 and the design for archives.

Questions 105 to 112 are in the paused [RFC 0039](0039-locale-formats.md#unresolved-questions), all answered on 26 December 2026.

Questions 220 to 224 of [RFC 0051](0051-untested-code.md#unresolved-questions) were answered on 27 December 2026: all yes.

Questions 200 to 218 were answered on 27 December 2026, in [RFC 0047](0047-test-support.md), [RFC 0049](0049-bulk-rows.md) and [RFC 0050](0050-generated-tests.md).

The next free number is 229.
