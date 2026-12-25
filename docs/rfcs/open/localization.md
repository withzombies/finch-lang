# RFC — Dates, numbers and texts in the language of the reader

**Status** — Paused on 25 December 2026. Ryan has put the subject aside for now, so nobody works on it, and nothing else waits for it. The same day he asked for a smaller pass with numbers, dates and money only: that is [a proposal of its own](locale-formats.md), which replaces `whole`, `number`, `date` and `time` of stage 1 here and takes questions 78 and 85 with it. Only stage 0, the linker, is implemented. The rest is proposed, and its [questions](#unresolved-questions) stay here. *Today* describes the compiler at `925013a7` (December 2026). With the installed `6ca47d3d` the program under *Motivation* prints the same, and `print("hi")` takes 11.5 MB. Code marked `ignore` shows the proposal. A prototype of stages 1 to 3 was run, see [What was checked](#what-was-checked). The proposal comes from the authors of `wisp`, a web framework written in Finch.

**Decided by Ryan on 24 December 2026**, in the session that works on `wisp`, while the rest stays proposed:

- **Nothing that Finch has today changes with a locale.** f-strings, `fmt`, `sorted()`, `uppercased()` and the names of months do the same on every machine, whatever its language is.
- **The default is `en-US`.** Another language is only used where a program asks for it.
- **Sorting by the rules of a language belongs in `intl`**, not in `sorted()`.
- **The linker part, stage 0, is built** without waiting for the rest.

## Summary

Finch can print one kind of date and one kind of number: English ones. This proposes a module `intl` and a command `finch texts`.

1. **`intl.Locale` is a value.** It writes dates, numbers and lists, and knows plurals. There is no current locale, and the default is `en-US`. It wraps ICU4X, the Rust library of the Unicode project.
2. **Texts live in files, one for each language.** `finch texts` checks them and writes Finch functions with typed arguments. A missing or wrong translation stops the build.
3. **f-strings do not change.** `{}` never depends on a language.

```finch,ignore
let german = intl.Locale.of("de")?
german.date(day, .long)              // 24. Dezember 2026
german.whole(12345)                  // 12.345

let words = texts.De.new()
words.seen(birds: 1, day: day)       // Ein Vogel am 24. Dezember 2026
```

**One thing had to come first, and is done: the linker drops unused code.** Before that, any use of ICU4X adds 8.2 MB to a program. With it, plurals add 0.2 MB, and `print("hi")` shrinks from 11.3 to 1.1 MB.

## Motivation

```finch
import datetime
import fmt

func main() {
    let day = datetime.CivilDate.of(year: 2026, month: 12, day: 24).ok()!
    print(f"{day.day} {day.monthOfYear()} {day.year}")     // 24 December 2026
    print(fmt.intWithCommas(1234567))                      // 1,234,567
    print(f"{["Zorn", "Ärger", "Arm"].sorted()!r}")        // ["Arm", "Zorn", "Ärger"]
    print("istanbul".uppercased())                         // ISTANBUL
}
```

A German reader expects `1.234.567`, and Ä before Z. A Turkish reader expects `İSTANBUL`. Nothing in the library can do this. These are sensible defaults for programs, and earlier RFCs chose them on purpose: [`.` is always the decimal point](../closed/f-strings.md), [strings are sorted by bytes](../closed/string-and-array-search.md), and [nothing has a default that depends on a locale](../closed/string-conversions.md). The first two leave output for people to a later change. This is that change.

**Plurals are the part that people get wrong.** `if n == 1` is right for English and German. Russian needs three forms, and 21 takes the same one as 1. Whoever does not know that finds no hint.

Who needs it: a command line tool that prints a date, a server with visitors from two countries, a letter, an exported table. Does it belong in the standard library? Programs of every kind want it, Unicode fixes the right answer, and a package could do it, but not two packages that must agree on what a locale is.

## Guide-level explanation

### A locale is an argument

```finch,ignore
import intl
import process

func main() -> Result<Void, intl.LocaleError> {
    print(intl.Locale.standard().whole(1234567))                         // en-US, on every machine
    let user = intl.Locale.ofUser { name in process.envVar(name) }?      // only because the program asks
    print(user.whole(1234567))
    return .ok(())
}
```

`ofUser` reads `LC_ALL`, `LC_MESSAGES` and `LANG`, in this order. It answers `en-US` if none is set, and for `C` and `POSIX`. A language that it does not have is an error, so that a program does not switch to English without a word. **Nothing calls `ofUser` by itself.** (`standard` and this answer came with the decision above, and were not in the prototype.)

`Locale.of("de_DE")` is `.malformed("de_DE")`, and `tlh` is `.noData("tlh")`. Language and region are separate wishes. `en-SE` writes English words and Swedish numbers: `24 December 2026`, `12 345,5`.

### Formats

A locale also has `time`, `dateTime`, `plural` and `isRightToLeft`. Real output of the prototype:

| | `date(.long)` | `date(.short)` | `number(1234567.5, digits: 2)` | `list` |
| --- | --- | --- | --- | --- |
| `en` | December 24, 2026 | 12/24/26 | 1,234,567.50 | A, B, and C |
| `sv` | 24 december 2026 | 2026-12-24 | 1 234 567,50 | A, B och C |
| `ru` | 24 декабря 2026 г. | 24.12.2026 | 1 234 567,50 | A, B и C |
| `hi` | 24 दिसंबर, 2026 | 24/12/26 | 12,34,567.50 | A, B और C |

**There are lengths and no patterns.** `"dd.MM.yyyy"` is a guess about somebody else's language. For a file or a protocol, use `formatIso`.

### Texts

The first language is written by the programmer, in `texts/en.toml`:

```toml
[seen]
comment = "Above the list of birds. The number is how many were seen that day."
text = """
.input {$birds :integer}
.input {$day :date length=long}
.match $birds
0   {{No birds on {$day}}}
one {{{$birds} bird on {$day}}}
*   {{{$birds} birds on {$day}}}"""
```

This is [MessageFormat 2](https://github.com/unicode-org/message-format-wg), the Unicode standard for this. A short one is just `text = "Welcome, {$name}!"`. A translator writes `texts/de.toml`, without comments and types:

```toml
[seen]
text = """
.match $birds
0   {{Keine Vögel am {$day}}}
one {{Ein Vogel am {$day}}}
*   {{{$birds} Vögel am {$day}}}"""
```

`finch texts` writes `src/texts/texts.finch`. This is what the prototype wrote, shortened:

```finch,ignore
pub trait Texts: Send {
    /// {$birds} birds on {$day}
    ///
    /// Above the list of birds. The number is how many were seen that day.
    func seen(birds: Int, day: datetime.CivilDate) -> String
}

impl Texts for De {
    pub func seen(birds: Int, day: datetime.CivilDate) -> String {
        if birds == 0 { return f"Keine Vögel am {self.formats.date(day, .long)}" }
        return match self.formats.plural(birds) {
            case .one => f"Ein Vogel am {self.formats.date(day, .long)}"
            case _ => f"{self.formats.whole(birds)} Vögel am {self.formats.date(day, .long)}"
        }
    }
}
```

So the compiler checks each call. The editor shows the English sentence and the comment. A removed sentence is an error where it was used.

**Mistakes of a translation are found before the program runs.** These messages are real:

```text
error: texts/de.toml: `welcome`: `*` uses {$nam}, which the source does not have. It has name
error: texts/de.toml: `seen` is not translated
error: texts/ru.toml: `seen`: `one` stands for 1, 21, 31, 41, and does not show {$birds}
error: texts/ru.toml: `seen`: `few` is missing, for 2, 3, 4, 22
error: texts/ru.toml: `seen`: `two` never happens in ru
```

The third is a mistake that a native speaker makes too: "одна птица" (one bird), shown for 21. The way out is a line for the number itself, `1 {{…}}`.

### A server

A server has no current user, so it chooses once for each request and passes one value on:

```finch,ignore
let words = texts.best(for: intl.Locale.wishes(header)) ?? texts.En.new()     // header: "de-AT,de;q=0.8"
```

**Can this travel without an argument?** `tasks.Scoped` holds a value for a task and its children. But a key cannot stand at module level (`E0405`, tried), so it has to be passed around itself. Then one can as well pass the texts. A program that keeps such a key anyway should give it the type `(any Texts & Send)?` with the default `nil`, so that a forgotten step is seen. `intl` never reads one. In `wisp`, the closure that registers a page already has the words (RFC 0007 of `wisp`, in `crates/wisp/rfcs/0007-languages.md` of `finch-wisps`).

## Reference-level explanation

### `intl`

```finch,ignore
pub enum LocaleError: Equatable, Debug, Display { case malformed(String)  case noData(String) }
impl Locale {
    pub static func of(_ tag: String) -> Result<Locale, LocaleError>
    pub static func standard() -> Locale                                     // en-US
    pub static func ofUser(_ variable: (String) -> String?) -> Result<Locale, LocaleError>
    pub static func wishes(_ header: String) -> [Locale]                     // RFC 9110, best first
    pub func best(among those: [Locale]) -> Locale?                          // nil if none fits
}
```

- **A value.** Any number of tasks can use one at once, without a lock. Nothing waits, and memory is bounded by the text that is returned. Only making a `Locale` can fail.
- **No cache.** Building the formatter for each call took 0.3 to 0.4 µs for a whole number, 0.3 to 1.1 for a plural, 0.9 to 1.6 for a date (100,000 calls, three rounds, on a machine that was also doing other work). A cache would be shared state for little gain.
- **`best`** compares full tags, so `zh-TW` finds `zh-Hant` and `pt` finds `pt-BR`. ICU4X has the table. RFC 0007 left it out for its size, but in a Rust program it adds 0.1 MB.
- **`noData` must look at what ICU4X has, not at CLDR's list.** The prototype used the list. For `gsw` (Swiss German) it then printed `2026 M12 24`, because ICU4X falls back without a word.
- **Methods are on `Locale`**, not on `CivilDate` as in Swift. `day.formatted(.long)` invites the question "in which language?", and Swift answers it with a global.
- **macOS** keeps the language of the user in its settings as well, which `LANG` need not follow. `ofUser` reads only the environment and says so.

### What it costs

Release builds on macOS arm64. Each program calls one function of the prototype:

| Uses | Today | Linker drops unused code |
| --- | ---: | ---: |
| Nothing, `print("hi")` | 11.27 MB | 1.15 MB |
| Plurals | 19.44 | 1.33 |
| Whole numbers, lists, or direction | 19.44 | 1.27 to 1.37 |
| Dates, three lengths | 19.46 | 2.26 |
| Sorting | 19.44 | 2.52 |
| All of these | 19.51 | 3.84 |

[`link.rs`](../../../crates/finch-codegen/src/link.rs) passed no `-dead_strip` on macOS and no `--gc-sections` on Linux. So "hi" carried 1,916 symbols of rustls, and the flag removed all of them. **What does `intl` add to a program that does not use it?** With the flag it should be nothing. Without it, expect up to 8.2 MB, since the runtime links other unused parts in the same way. `intl` inside the runtime was not tried.

**All languages of ICU4X are in these numbers.** So stages 1 to 3 need no way to choose languages. The rest of CLDR is different:

| | German alone | All 657 locales |
| --- | ---: | ---: |
| Dates | 3.2 KB | 2.0 MB |
| Relative times | 3.6 KB | 2.1 MB |
| Names of languages and countries | 11.2 KB | 7.1 MB |
| Names of currencies | 13.4 KB | 7.8 MB |
| Units | 19.1 KB | 10.7 MB |

These are estimates from CLDR 49.1: each different text of a locale once, and two bytes for each place that uses it. Nobody should carry 28 MB for one word, so the parts below the first row wait for a way to choose (stage 5).

**Updates and licence.** ICU4X 2.4 has CLDR 49. New data comes with a new Finch, never by itself. The output can then change, and the release notes say so. The licence, [Unicode-3.0](https://www.unicode.org/license.txt), allows all use and wants its notice kept. The notice belongs in the documentation of Finch, and programs that ship need it too.

### `finch texts`

```toml
[texts]
source = "en"
languages = ["de", "ru"]     # must be complete
unfinished = ["fr"]          # gaps show the source, and each run counts them
```

| Finding | In `languages` | In `unfinished` |
| --- | --- | --- |
| Not translated | Error | Counted. The sentence of the source is used, whole, with its own formats |
| Unknown or missing argument, wrong form, name that the source lacks | Error | Error |
| The source changed since | Counted | Counted |

- **No fallback by surprise.** A gap is an error, or it was allowed by name and is counted.
- **"The source changed"** needs a memory. The tool writes the sentence that was translated beside the translation, as `of = "…"`, and compares. A reviewer sees both in the diff.
- **Types** come from the source: `:integer` is `Int`, `:number` is `Float64`, `:date` is `CivilDate`, and nothing is `String`. Only `:string`, `:integer` and `:number`, `.input`, `.match` with several subjects, and the draft `:date` and `:time` are read. Everything else of the standard is refused with its name. The [date functions are still a draft](https://github.com/unicode-org/message-format-wg/blob/main/spec/functions/datetime.md).
- **Other choices** use `.match` on a `:string`, for example the wish `they`, `she`, `he`. `*` is required, so each sentence has a form for people who gave no answer. Write around gender where you can, as Apple advises.
- **`de-AT.toml`** needs only what differs from `de.toml`.
- **A region of its own:** `texts.De.new(region: "AT")`. Giving it any locale would be wrong. English texts with the formats of `sv` gave "birds on 24 december 2026".
- **Right to left:** a name in the other direction can throw a sentence into disorder. The generated function puts U+2068 and U+2069 around a `String`, but only if it holds letters of the other direction. The standard does it more often. Users of Fluent [reported the invisible characters as a bug](https://github.com/projectfluent/fluent-rs/issues/172).

**Neither files in a program nor `static let` is needed.** The texts become ordinary code. Packing files into a program (part B of `crates/wisp_cli/rfcs/0001-packages-and-shipping.md` in `finch-wisps`, now [implemented](../closed/packages-and-shipping.md)) is needed only for stage 5. The written file is committed, so `finch build` works without the tool, and `finch texts --check` tells CI if somebody forgot to run it.

**Extraction.** There is none, and so nothing to miss. The sentence starts in the file, and the function follows.

**How translators work.** They edit the TOML file, or get a PO file, which most tools open: `finch texts export de` and `finch texts import de.po`. Each form is an entry with its comment, the source and numbers that it stands for, so nobody has to read `.match`. PO is only for the exchange. No translation tool but one is known to read MessageFormat 2 ([a survey by that vendor](https://www.locize.com/blog/messageformat-2-i18next)).

### Together with texts written by hand

RFC 0007 of `wisp` is built. It has a trait with one function for each sentence, written by hand. `finch texts` writes the same trait, so a handler that calls `words.seen(birds: 3)` cannot tell the difference. Moving is easy if the hand-written trait has labels from the start, `seen(birds:)` and not `seen(_:)`. Paths, and texts with links in them, stay in a trait of the program: `trait Words: texts.Texts { func path() -> String }`. One language may stay by hand too, as `impl texts.Texts for Dutch`. If it lacks a sentence, the compiler says ``missing required method `welcome(name:)` in `impl Texts for Dutch` ``. All this was compiled and run.

A site in two languages, written by people who know Finch, can stay with the trait.

### In or out

| | |
| --- | --- |
| **Sorting** | In, stage 3: `locale.isBefore(a, b)`. `sorted()` stays by bytes. German gives Ärger, Arm, Zorn, and Swedish Arm, Zorn, Ärger. No program can write this itself. It took about 1 µs for each comparison |
| **Upper and lower case** | In, stage 3: `locale.uppercased(text)`. It matters for few languages, such as Turkish. `uppercased()` stays |
| **Direction** | In, stage 1. A page needs it for `dir`. Mirroring a layout is the work of the interface |
| **Percent, currency, relative times, units, names of languages** | Later, stage 5. ICU4X keeps them in a crate that ["will usually undergo a major SemVer bump"](https://docs.rs/icu_experimental) with each release |
| **Reading dates and numbers back** | Out. `03/04/2026` is two dates, and output changes with the data: Java 20 [could not read what Java 19 wrote](https://bugs.openjdk.org/browse/JDK-8304925), because a space before "PM" had changed. Ask for a date in parts, or in ISO form |
| **Inflection of words** | Out. It needs a dictionary for each language |
| **Other calendars, names of time zones, patterns, spelled-out numbers, translation while the program runs** | Out, until somebody shows a need |

## Drawbacks

- The sentence is not where it is used. `words.seen(birds: 3)` says less, until one looks at the documentation in the editor.
- **Generated code is large.** 1,000 sentences in five languages gave 5.9 MB more than a program that only uses plurals (7.26 against 1.33, with the flag), about 1.2 KB for each. The tool took 0.8 s and the build 1.5 s. A table of pieces would be smaller. It can replace the bodies later without changing a caller.
- A generated file is in the repository, and can be out of date without `--check`.
- ICU4X is many crates, and it decides what CLDR data we have. MessageFormat 2 is one more small language, with braces that are hard to read.

## Rationale and alternatives

- **Do nothing.** Each program writes `if n == 1`. RFC 0007 shows that this carries two or three languages. It does not carry twelve.
- **A package instead.** Possible today: the prototype is one. But then `wisp`, a mail package and a program each need the same one, and the fix in the linker is Finch's in any case.
- **Tables in Finch instead of ICU4X.** Plural conditions are small, and Swift does this now. But dates in 657 locales are 2 MB of data with rules for inheritance, and sorting is an algorithm. Finch already wraps Rust crates where the data is large.
- **`String(localized: "…")` as in Swift**, with the sentence as the key. It reads best. It needs a new kind of f-string that keeps its parts, a compiler that extracts, and a key that changes with each corrected comma. Swift itself now also generates functions from the file.
- **Functions by hand only.** Right for a small site. Translators cannot work with it.
- **PO as the only format.** Every tool opens it. It has one plural for each sentence, no types and no other choices. **Fluent** can do more, but the Unicode standard is where that work went on *(from memory)*.
- **A global or task-wide locale.** Shorter calls. See Swift below.

## Prior art

| System | What it does, and what its users say | What it teaches |
| --- | --- | --- |
| **Apple, Human Interface Guidelines** | People choose ["a language for text and a region for formatting values"](https://developer.apple.com/design/human-interface-guidelines/inclusion). Avoid needless gender, and offer more than two answers. [Digits keep their order](https://developer.apple.com/design/human-interface-guidelines/right-to-left) in right to left text, and Arabic uses two kinds of digits, by region | `en-SE` is a sensible wish. `*` is required. Digits belong to the locale |
| **Swift, String Catalogs** | [One file](https://developer.apple.com/documentation/xcode/localizing-and-varying-text-with-a-string-catalog) that the build fills from the code, with plural forms, states and comments. [A gap shows the `defaultValue`, or else the key](https://developer.apple.com/forums/thread/831732), and not the source language. People copy English into the gaps and mark it for review | Forms prepared for each language, comments and states are right. A gap must be decided on, not discovered |
| **Swift, `String(localized:)` and `LocalizedStringResource`** | [`comment` tells the translator](https://developer.apple.com/documentation/xcode/preparing-your-apps-text-for-translation) where the text stands, and `defaultValue` lets the key be a name. A resource is [looked up later](https://developer.apple.com/documentation/foundation/localizedstringresource), in the language of whoever shows it. It is [still missing outside Apple's systems](https://github.com/swiftlang/swift-foundation/issues/2280) | Our entries have a name, a sentence and a comment. A letter in a queue stores its arguments and the tag, and calls the function when it is sent |
| **Swift, `FormatStyle`** | [`.formatted(date:time:)`](https://developer.apple.com/documentation/foundation/formatstyle) with lengths and parts. Uses the current locale if none is given *(from memory)* | Lengths are right, the default is not. On Linux it [was `en_001`, whatever the user had set](https://github.com/swiftlang/swift-foundation/issues/717). And a fixed `HH:mm:ss` [changed with the user's settings](https://github.com/swiftlang/swift-foundation/issues/1187) |
| **Swift, `inflect: true`** | [Words agree in number and gender](https://developer.apple.com/videos/play/wwdc2023/10153). It began with Spanish and reached German two years later. The words must be marked by hand | Fine for a company with linguists. Out |
| **FoundationInternationalization** | Split off so that servers need not carry ICU. A package that shrinks the data gives [29.3 MB for all and 1.5 MB for the least](https://github.com/GoodNotes/swift-icudata-slim). Swift now [rewrites formatting without ICU](https://github.com/swiftlang/swift-foundation/pull/2330), so that ["the data can be limited to the locales an app needs"](https://github.com/swiftlang/swift-foundation/pull/2340) | Decide about size at the start |
| **Rust, ICU4X** | [Data is code](https://github.com/unicode-org/icu4x/blob/main/tutorials/data-management.md), so the compiler drops what is not used. Languages can be chosen when it is built | The reason for this proposal. The choice by language does not reach us, since our runtime is built before the program |
| **Go, `x/text`** | Outside the standard library. `gotext` collects sentences from `Printf`. An untranslated one [showed a different sentence](https://github.com/golang/go/issues/35587) (fixed), [`{` cannot be written](https://github.com/golang/go/issues/27849), and the [catalogue lacks documentation](https://github.com/golang/go/issues/26767) since 2018 | Half a library is worse than none. Each stage here has to be complete |
| **Android** | Its checker finds a [form that hides the number](https://googlesamples.github.io/android-custom-lint-rules/checks/ImpliedQuantity.md.html) although it stands for several | Taken over |
| **Kotlin, Compose** | [A property for each text](https://kotlinlang.org/docs/multiplatform/compose-multiplatform-resources-usage.html), but arguments of any type and in any number | Names alone are half of the check |
| **Java** | `ResourceBundle` and `Locale.getDefault()` *(from memory)*. The broken space above | No default, no parsing |
| **gettext** | The sentence is the key, and [`n == 1` is explained as a trap](https://www.gnu.org/software/gettext/manual/html_node/Plural-forms.html). A changed source makes a translation [fuzzy](https://www.gnu.org/software/gettext/manual/html_node/Fuzzy-Entries.html) | "The source changed" |
| **MessageFormat 2** | [Written because](https://github.com/unicode-org/message-format-wg/blob/main/docs/why_mf_next.md) the old one let people choose inside a sentence and made translators edit patterns | Whole sentences for each form, and lengths instead of patterns |

## Verification

- Every sample of CLDR's `plurals.json` gets its form, in every language.
- Every locale that `of` accepts writes a date without `M12` in it. **If ICU4X cannot tell us what it lacks, stage 1 waits.**
- 100,000 dates from eight tasks give the same text as from one, and take no longer for each task.
- The whole test suite of Finch passes with the linker flag, on all three platforms. **If it does not, `intl` is not put into the runtime.**
- Random messages, also with `{`, `"` and `\`: what `finch texts` writes compiles, or it reports an error. PO out and in again changes nothing.

## Plan

| Stage | Work | Useful alone because |
| --- | --- | --- |
| **0. The linker** (done) | `-dead_strip` and `--gc-sections` in both profiles | Every program gets smaller, "hi" by a factor of ten |
| **1. `intl`** | `Locale`, `ofUser`, `wishes`, `best`, `plural`, `whole`, `number`, `date`, `time`, `list`, direction | A tool can print for its user, and a hand-written trait gets its plurals |
| **2. `finch texts`** | The files, the checks, the written functions, `--check` | Translations without Finch |
| **3. Sorting and case** | `isBefore`, `uppercased`, `lowercased` | A list of names. Can come before 2 |
| **4. Translators** | PO out and in | When somebody hires one |
| **5. The rest of CLDR** | Percent, currency, relative times, units, names, with data only for the languages in `[texts]` | Waits for ICU4X to call them stable, and for files in a program |

The smallest useful first stage is `Locale`, `plural`, `whole` and `date`. The prototype has them, in 66 lines of Finch and 23 of Rust.

**The flag could not be used alone.** With `-dead_strip` a trap no longer said in which line it happened, because nothing refers to that table. It now has the section attribute `S_ATTR_LIVE_SUPPORT`, so it stays as long as the functions do. On Linux `--gc-sections` keeps the table already. There `print("hi")` went from 17.7 to 6.0 MB. About 4.8 MB of the rest is debug information of Rust's own library, which is not loaded when the program runs. Linking got faster, for "hi" from 314 to 166 ms on Linux and from 48 to 38 ms on macOS, so debug builds do it too.

## Unresolved questions

- **77.** **Does the linker drop unused code in release builds?** **Answered** on 24 December 2026: yes, without waiting for the rest. Debug builds do it too, because they link faster that way.
- **78.** **ICU4X, or tables of our own?** Moved to [the proposal for numbers, dates and money](locale-formats.md#unresolved-questions).
- **79.** **Is there no current locale at all, also not for a command line program?** **Answered** on 24 December 2026: there is none. The default is `en-US`, and `ofUser` is one line in `main`.
- **80.** **Texts in files with generated functions, or sentences in the code as in Swift?** *Recommendation:* files. The language does not have to change.
- **81.** **MessageFormat 2, although translation tools do not read it yet?** *Recommendation:* yes, with PO for the exchange.
- **82.** **Is a missing translation an error unless the language is listed as unfinished?** *Recommendation:* yes.
- **83.** **Is the written file committed, or made by `finch build`?** *Recommendation:* committed at first. `finch build` can do it later without changing a program.
- **84.** **Invisible direction marks only where the letters differ, against the default of the standard?** *Recommendation:* yes. Otherwise a test that compares texts fails for a reason nobody can see.
- **85.** **Is the module called `intl`?** Moved to [the same proposal](locale-formats.md#unresolved-questions).

## Future possibilities

Tables instead of code for large catalogues. A text with links that gives `html.Html`, from the markup that MessageFormat 2 has. A command that writes a language with longer words and accents, to find layouts that break. Catalogues read while the program runs.

## What was checked

- **Run, macOS arm64, Apple M5 Max:** the program under *Motivation*, line by line. `intl` as a package around ICU4X 2.4.0, with all outputs, errors and refused tags shown. `time`, `dateTime`, `wishes` and `best` were not written. The table for `zh-TW` was tried in Rust alone.
- **Run, `finch texts`** as a program of 194 lines in Finch: English, German and Russian from files to output, the messages, and 5,000 sentences. It prints instead of writing a file, takes any locale instead of a region, and reads one `.match` subject. Its reader is not a real parser of MessageFormat 2. Also run: a hand-written language beside generated ones, and `tasks.Scoped` at module level.
- **Measured:** program sizes, one build each. For the last column, a wrapper around `cc` added `-dead_strip`; "hi" and the prototype's programs ran, Finch's own tests were not run. Times are from a busy machine. CLDR 49.1 is from npm, and the sizes by feature are estimates.
- **Read directly:** the files of Finch, Apple's guidelines and the pages on String Catalogs, `LocalizedStringResource` and `FormatStyle`, the issues of Swift and Go, ICU4X's tutorial, MessageFormat 2, Android's check, and the license.
- **Read through a tool that summarises:** Apple's forum and the session on inflection, Locize, Kotlin, and the Java bug, which was seen only as a search result. Of gettext, only the beginning of both pages.
- **From memory:** what is marked, and that PO is what most translation tools open.
- **Not tried:** Linux, `--gc-sections`, ICU4X inside Finch's runtime, PO, `of`, `unfinished`, `region:`, direction marks, several subjects, stage 5, and any translator using these files.

## References

The linked pages under *Prior art*, and in `finch-wisps`: `crates/wisp/rfcs/0007-languages.md` and
`crates/wisp_cli/rfcs/0001-packages-and-shipping.md`.
