# Searching for Failures

A test with a [`testing.Draw`](testing-formatting-and-editors.md#let-finch-choose-the-values)
tries 1,000 values. `finch fuzz` runs the same test for as long as you allow, and learns
from it: values that reach new code are kept, changed and tried again. Use it for code that
reads what other people send, such as a parser.

This function has a fault that `finch test` does not find:

```finch
@Test import testing

/// The year on the ring of a bird: 2026 in `NL-2026-17`. Old rings end with `*`.
pub func ringYear(_ text: String) -> String? {
    if !text.hasPrefix("NL") { return nil }
    let parts = text.split(separator: "-")
    if text.hasSuffix("*") { return .some(parts[1]) }
    return if parts.count == 3 { .some(parts[1]) } else { nil }
}

@Test
func aYearIsAPartOfTheRing(_ draw: testing.Draw) {
    let text = draw.text(upTo: 12)
    if let year = ringYear(text) { #expect(text.contains(year)) }
}
```

```console
$ finch fuzz --for 20s
     Fuzzing 1 test for 20 seconds with --seed 1
found: aYearIsAPartOfTheRing, after 2082 tries, made smaller in 36 tries. Saved as tests/failures/lib/aYearIsAPartOfTheRing-1.txt
  finch runtime trap: array index 1 out of bounds for length 1 at src/lib.finch:7:43
  drawn:
    src/lib.finch:13: "NL*"
test aYearIsAPartOfTheRing ... FAILED. 42946 tries, 9 places reached
```

Chance would hardly ever write `NL`. Finch found the text in the program, because
`ringYear` compares with it, and saw that it leads to new code.

A trap, a failed check, a try that takes too long and one that takes too much memory all
count as failures. The program is always built with optimizations. The exit code is 1 if a
test failed.

## Keep what was found

The values are now in a file:

```text
finch failure 1
text up to 12: "NL*"
```

**`finch test` runs each saved failure from now on**, as a case of its own. Repair the code
and commit the file with the repair:

```console
$ finch test
test aYearIsAPartOfTheRing (tests/failures/lib/aYearIsAPartOfTheRing-1.txt) ... FAILED
test aYearIsAPartOfTheRing ... ok
```

- While a saved failure still fails, `finch fuzz` does not search its test. It would only
  find the same again.
- **If you change what the test draws, the file may no longer fit.** Then it is skipped, and
  the report has the line of the file. It never runs with other values. `finch test
  --deny-skips` fails instead. Delete the file, or search again.
- For a case that has to stay for years, write an ordinary test with the small values.

## Choose what to search and for how long

```sh
finch fuzz                          # every test with a Draw, one minute together
finch fuzz ring --for 10m           # those with `ring` in their name
finch fuzz --tries 100000 --seed 7  # the same number of tries for each test
finch fuzz --limit 5s --memory 1GiB # what one try may take
```

One try may take one second and 512 MiB. Without `--seed`, each run has other values and
prints its seed. What a run finds depends on the time and the number of cores, but a failure
that it saved is always the same.

`finch test` never searches, writes no file and gives the same answer each time. So have
`finch test` in each build, and `finch fuzz --for 10m` once a night.

Values that led somewhere stay in `target/fuzz/`, at most 64 MiB for a test, and the next run
begins with them. You can delete this folder.

## Help it to get far

- **Say something strong.** "It does not stop the program" finds traps. "What the writer
  writes, the reader reads back" also finds wrong answers.
- **Draw something that is nearly right.** From `draw.text(upTo: 60, of: ["{", "}", ":", ...])` a
  parser gets further than from any text.
- **Keep it fast.** A thousand small tries find more than one large one.
- **Do not use the network or a real server.** Give the values to the code in this process.
- Finch counts the places of your package, of its tests and of the library modules that
  are written in Finch. It sees nothing inside of a dependency or of Rust code.

[`finch mutate`](mutation-tests.md) asks the other question: would your tests notice a
mistake?
