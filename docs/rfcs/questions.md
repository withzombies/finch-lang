# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

Those of a paused RFC stay in the RFC.

## RFC 0046: A method of a library type changes its value in place

The background is in [the RFC](0046-library-updates-in-place.md).

- **154.** May an object that a method removes from its receiver end in the method, and no longer after the assignment? I recommend **yes**. The method owns the value then, and a container of files or tokens would copy at each step otherwise.
- **155.** May cancellation wait until a method on a field of an actor or class has returned, if that method does not wait itself? I recommend **yes**. A change under a lock works like this already. The alternative is a copy at each call.
- **156.** Should `Keyed` ask for `updating(_:_:)` and give `inserting`, and `Indexed` ask for `updating(at:_:)` and give `replacing`? I recommend **yes**. It is the only form that can be in place, and an author who writes `inserting` would not learn that his type copies.
- **157.** Should the compiler promise this, in the words [of the RFC](0046-library-updates-in-place.md#what-is-promised), with tests for each form? I recommend **yes**. Without a promise nobody can build a container on it.
- **158.** Should fields of objects be handed over at all (step 5), although an edit in a helper can end it? I recommend **yes**, after the lint. Most state of a server is in actors.
- **159.** `testing.expectInPlace` as the name and place of the check? I recommend **yes**, only in tests, and no setting for whole programs.

## RFC 0047: Shorter tests that say what went wrong

The background is in [the RFC](0047-test-support.md).

- **160. Should a failed `#expect` go on, and `#require` stop the test with all its cleanup and give back the value?** I recommend yes.
- **161. Should each test run in a process of its own by default, as many at a time as there are cores, and `--serial` go?** I recommend yes. `--jobs 1` stays, and `@Test(alone: true)` marks a test that measures real time.
- **162. Should there be no generated double, and `testing.Answers` for the ones that are written by hand?** I recommend yes. Generating would replace about 35 lines of 21,494.
- **163. Should fixtures stay ordinary functions and values, without `@Fixture` or `setUp`, with `testing.afterwards` for cleanup that has to wait?** I recommend yes.
- **164. Should `testing.skip` report a skipped test with its reason, and `--deny-skips` refuse any?** I recommend yes.
- **165. Should files in `tests/` share helpers through the folder `tests/support/`?** I recommend yes.
- **166. Should a test have a limit of 60 seconds unless it names another one?** I recommend yes.
- **167. Should an unexpected call of the library's doubles end the test, and no longer return an error?** I recommend yes.
- **168. Should `testing.forAll` come with a fixed seed, as the last step?** I recommend yes. Leaving it out costs the least of all.

## Without an RFC

- **169. Should `Duration.milliseconds(-5)` stop the program, and no longer give zero?** I recommend yes, for all factories and for a negative factor. A `Duration` stays nonnegative. Zero hides a mistake: a test of `finch-wisps` moved its clock back by 1,000 seconds, and nothing happened. A program that works out a difference and wants at least zero writes `max(0, n)`. `clock.set(to:)` moves a clock back.

These came up while the accepted RFCs were built.

- **170. Should `strings.parseInt` and `strings.parseFloat64` go, in favour of `Int.parse` and `Float64.parse`?** I recommend yes. They do the same since `FromText` exists. About 64 uses here and 37 in `finch-wisps`.
- **171. Should `sql.exec(db, ...)` go, in favour of `db.execute(...)`?** I recommend yes, for the same reason. About 300 uses here and 60 in `finch-wisps`.
- **172. Should a `where` on a struct, class or enum be checked?** I recommend yes. Today `struct Tag<T> where T: Named` accepts any `T` without a word.
- **173. Should a trait be refused that repeats a method name of its supertrait?** I recommend yes. Nobody can call the second one.
- **174. Is `var count: Int` the right form for a property that a trait requires, without Swift's `{ get }`?** I recommend yes. It reads like a method without a body, and no property can be set through a trait.
- **175. Should `query` on an ordinary PostgreSQL or MySQL pool refuse to write, as it now does on SQLite?** I recommend no. MySQL would need a round trip more for each query. A read pool refuses, and there writing is already an error of the compiler.
- **176. Should there be a short form of `sorted(byKey:)` for the largest first?** I recommend no. `sorted(by: { a, b in (a.stamp, a.id) > (b.stamp, b.id) })` is one line.

## Answered lately

Questions 144 to 153 of [RFC 0045](0045-smaller-traits.md#unresolved-questions) were answered on 26 December 2026.
Questions 136 to 143 of [RFC 0044](0044-collections.md#unresolved-questions) were answered on 26 December 2026.
Question 139 of [RFC 0041](0041-operators-for-library-types.md#assignments-for-every-operator) was answered on 26 December 2026: every operator gets its assignment, except `??`, `&&` and `||`, which can skip their right side.
Questions 129 to 135 of [RFC 0044](0044-collections.md#unresolved-questions) and 123 to 128 of [RFC 0043](0043-array-operators.md#unresolved-questions) were answered on 26 December 2026.

Questions 113 to 122 of [RFC 0042](0042-published-libraries.md#unresolved-questions) were all answered on 26 December 2026. Ryan confirmed the reading of answer 120 and the design for archives.

Questions 105 to 112 are in the paused [RFC 0039](0039-locale-formats.md#unresolved-questions), all answered on 26 December 2026.

The next free number is 154.
