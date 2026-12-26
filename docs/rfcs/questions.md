# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

Those of a paused RFC stay in the RFC.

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

## Answered lately

Questions 144 to 153 of [RFC 0045](0045-smaller-traits.md#unresolved-questions) were answered on 26 December 2026.
Questions 136 to 143 of [RFC 0044](0044-collections.md#unresolved-questions) were answered on 26 December 2026.
Question 139 of [RFC 0041](0041-operators-for-library-types.md#assignments-for-every-operator) was answered on 26 December 2026: every operator gets its assignment.
Questions 129 to 135 of [RFC 0044](0044-collections.md#unresolved-questions) and 123 to 128 of [RFC 0043](0043-array-operators.md#unresolved-questions) were answered on 26 December 2026.

Questions 113 to 122 of [RFC 0042](0042-published-libraries.md#unresolved-questions) were all answered on 26 December 2026. Ryan confirmed the reading of answer 120 and the design for archives.

Questions 105 to 112 are in the paused [RFC 0039](0039-locale-formats.md#unresolved-questions), all answered on 26 December 2026.

The next free number is 154.
