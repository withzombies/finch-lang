# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

## [Dates, numbers and texts in the language of the reader](open/localization.md)

- **78.** **ICU4X, or tables of our own?** *Recommendation:* ICU4X, only its stable crates.
- **80.** **Texts in files with generated functions, or sentences in the code as in Swift?** *Recommendation:* files. The language does not have to change.
- **81.** **MessageFormat 2, although translation tools do not read it yet?** *Recommendation:* yes, with PO for the exchange.
- **82.** **Is a missing translation an error unless the language is listed as unfinished?** *Recommendation:* yes.
- **83.** **Is the written file committed, or made by `finch build`?** *Recommendation:* committed at first. `finch build` can do it later without changing a program.
- **84.** **Invisible direction marks only where the letters differ, against the default of the standard?** *Recommendation:* yes. Otherwise a test that compares texts fails for a reason nobody can see.
- **85.** **Is the module called `intl`?** *Recommendation:* yes. `locale` would collide with the most natural name of a variable, and a module cannot be renamed when it is imported.

## [Let a library ask a type for its fields](open/field-lists.md)

- **86.** **A method of `Decode`, and not a trait of its own that each struct has to name?** *Recommendation:* yes. Nothing to write in a struct, and the list cannot differ from what `decode` reads.
- **87.** **Should an enum also tell the names of its cases now?** *Recommendation:* no, later. It needs an answer for cases with values.

The next free number is 88.
