# RFC 0039: Numbers, dates and money in the format of the reader

**Status:** Paused since 25 December 2026. Ryan accepted the design on that day, all three stages, and then put it aside: "We'll revisit locale formats after, i think it needs to bake a bit more". Nothing of `intl` is built, nothing is saved elsewhere and nobody works on it. What stage 3 needs was built on the same day: `Decimal`, with `import decimal`, and `money.Money`, from [RFC 0040 on decimals and money](0040-decimal-and-money.md). This text was brought in line with them afterwards. *Today* describes the installed Finch on 25 December 2026 (`main` at `a480bbb0`). Code marked `ignore` shows the proposal and does not compile. The outputs in the tables are real, but they come from ICU4X 2.4.0 called from Rust, not from Finch. See [What was checked](#what-was-checked).

This is the first, small part of [RFC 0035, dates, numbers and texts in the language of the reader](0035-localization.md). That RFC is paused too. Ryan asked on 25 December 2026 for a pass with numbers, dates and money only, and without translated texts. What he decided there on 24 December holds here: nothing that Finch has today changes with a locale, and the default is `en-US`.

## Summary

Finch prints numbers, dates and money in one way, the English one. This proposes a module `intl` with one value, `intl.Locale`, that writes them the way a reader expects.

```finch,ignore
import intl

let de = intl.Locale.of("de")?
print(f"{de.number(1234567.5)} | {de.date(day)} | {de.money(price)}")
// 1.234.567,5 | 24.12.2026 | 1.234.567,50 €
```

1. **The locale is always written down.** It is the receiver of every call. There is no current locale, in no thread and in no task.
2. **Options are values of their own.** `intl.NumberStyle(digits: .exactly(2))` knows nothing of a language, so it can be a constant of a module. The locale is applied last.
3. **f-strings and `fmt` do not change.** The result is a `String`, and it goes into a `{}` like any other.

It wraps ICU4X, the Rust library of the Unicode project. All of it together adds 1.2 MB to a program that uses it, and nothing to one that does not.

## Motivation

```finch
import datetime
import decimal
import fmt
import money

func main() -> Result<Void, DecimalError> {
    let day = datetime.CivilDate.of(year: 2026, month: 12, day: 24).ok()!
    let price = money.Money(Decimal.parse("1234567.5")?, money.Currency.eur)
    print(f"{day.day} {day.monthOfYear()} {day.year}")     // 24 December 2026
    print(fmt.intWithCommas(1234567))                      // 1,234,567
    print(f"{1234567.5:,.2f}")                             // 1,234,567.50
    print(f"{price}")                                      // 1234567.5 EUR
    print(f"{price.rounded()}")                            // 1234567.50 EUR
    print(fmt.percent(1, 8, decimals: 1))                  // 12.5%
    return .ok(())
}
```

A German reader expects `24.12.2026`, `1.234.567,50` and `1.234.567,50 €`. A reader in India expects `12,34,567.50`. A Japanese invoice has no decimals at all: `￥1,234,568`. A `Money` knows its amount exactly and how many digits its currency has, but it writes them in one way only. Nothing in the library can write the others, and a program cannot do it well by itself, because the rules are data: 657 locales, each with its separators, its order of day and month, and the place of the currency sign.

Who needs it: a shop that shows a price, a server with visitors from two countries, an exported table, a letter. They need it before they need translated sentences. A page in English with `1.234,50 €` is already better for a German reader, and a page in German with `1,234.50` is wrong.

These defaults are right for programs, and earlier RFCs chose them on purpose: [`.` is always the decimal point](0004-f-strings.md), and [nothing has a default that depends on a locale](0016-string-conversions.md). They left output for people to a later change. This is the first part of it.

## Guide-level explanation

### A locale is a value that you hold

```finch,ignore
import intl
import process

func main() -> Result<Void, intl.LocaleError> {
    let english = intl.Locale.standard()                                 // en-US, on every machine
    let user = intl.Locale.ofUser { name in process.envVar(name) }?      // only because the program asks
    print(english.number(1234567.5))                                     // 1,234,567.5
    print(user.number(1234567.5))                                        // 1.234.567,5 with LANG=de_DE.UTF-8
    return .ok(())
}
```

Nothing reads the settings of the machine unless the program calls `ofUser`. A program that never does prints the same everywhere.

`Locale.of("de_DE")` is `.malformed("de_DE")`, and a language without data, such as `tlh`, is `.noData("tlh")`. So a program does not turn to English without a word.

### Numbers, dates and money

Each row is one locale. The outputs are those of ICU4X 2.4.0:

| | `number(1234567.5, twoDigits)` | `percent(0.125)` | `date(day)` | `time(at)` | `money(euros)` | `money(yen)` |
| --- | --- | --- | --- | --- | --- | --- |
| `en-US` | 1,234,567.50 | 12.5% | Dec 24, 2026 | 3:04 PM | €1,234,567.50 | ¥1,234,568 |
| `de` | 1.234.567,50 | 12,5 % | 24.12.2026 | 15:04 | 1.234.567,50 € | 1.234.568 ¥ |
| `fr` | 1 234 567,50 | 12,5 % | 24 déc. 2026 | 15:04 | 1 234 567,50 € | 1 234 568 JP¥ |
| `en-IN` | 12,34,567.50 | 12.5% | 24 Dec 2026 | 3:04 PM | €12,34,567.50 | JP¥12,34,568 |
| `ja` | 1,234,567.50 | 12.5% | 2026/12/24 | 15:04 | €1,234,567.50 | ￥1,234,568 |

The same code gives every row. Only the value `locale` differs:

```finch,ignore
import datetime
import intl
import money

let twoDigits = intl.NumberStyle(digits: .exactly(2))        // a constant of the module

func row(_ locale: intl.Locale, price: money.Money, day: datetime.CivilDate) -> String {
    return f"{locale.number(1234567.5, twoDigits):>14} {locale.date(day):>14} {locale.money(price):>18}"
}
```

**A style says what to show, and a locale says how.** A style has no language in it:

```finch,ignore
intl.NumberStyle(digits: .exactly(2))                        // 1.234.567,50
intl.NumberStyle(grouping: .never)                           // 1234567,5
intl.DateStyle(length: .long)                                // 24. Dezember 2026
intl.DateStyle(length: .long, weekday: true)                 // Donnerstag, 24. Dezember 2026
intl.DateStyle(fields: .monthDay)                            // 24. Dez.
intl.DateStyle(length: .long, fields: .yearMonth)            // Dezember 2026
intl.TimeStyle(precision: .seconds)                          // 15:04:05
intl.MoneyStyle(sign: .code)                                 // -1.234,50 CHF and -USD 1,234.50
```

**There are lengths and no patterns.** `"dd.MM.yyyy"` is a guess about somebody else's language. For a file or a protocol, use `formatIso`.

### Money is exact

An amount is a [`money.Money`](../../guide/src/stdlib/decimal-and-money.md): an exact `Decimal` and its currency. Both exist today. A file that makes a `Decimal` writes `import decimal`, as for every module.

```finch,ignore
import decimal
import intl
import money

let price = money.Money(Decimal.parse("1234.5")?, money.Currency.eur)
de.money(price)                                              // 1.234,50 €
de.money(money.Money.of(minor: 123450, money.Currency.eur))  // the same, from cents in an Int
de.money(money.Money(Decimal.parse("1234.5")?, money.Currency.jpy))   // 1.234 ¥, because yen has no smaller unit
de.number(Decimal.parse("19.99")?)                           // 19,99
```

The currency decides the digits: two for the euro, none for the yen, three for the Kuwaiti dinar. An amount with more digits is rounded half to even, as `price.rounded()` does today. The `Money` itself is not changed.

**Reject** a `Float64` as an amount. `0.1 + 0.2` is not `0.3` there, and an invoice must not show the difference.

```finch,ignore
de.money(1234.5)
```

`money` takes a `money.Money`, so this is the ordinary error for a wrong argument type, at the `1234.5`. A skeleton of the API gave it today:

```text
error[E0371]: type mismatch in argument: expected `Money`, found `Float64`
```

The only way from a `Float64` is `Decimal.nearest(to:scale:)`, which says what it does and gives an optional.

### A server

A server has no current user. It chooses once for each request and passes the value on:

```finch,ignore
let reader = intl.Locale.wishes(header).first ?? intl.Locale.standard()     // header: "de-AT,de;q=0.8"
let body = invoice(for: order, reader)
```

Three tasks can answer a German, an English and a Japanese request at the same moment. Each has its own `reader`, and nothing is shared.

### Three things to know

- **The text is for people.** It changes when Unicode corrects its data, which comes with a new Finch. Do not read it back, and do not store it. A test should compare it only for a locale and a case that it cares about.
- **Some spaces are not the space of the keyboard.** In `1.234,50 €` the space is U+00A0, so that the sign stays on the line. French groups with U+202F, and `3:04 PM` has one too. `==` against a text typed by hand fails, and nobody sees why.
- **Digits and calendars belong to the locale.** `ar-EG` writes `١٬٢٣٤٫٥`, and `th` writes the year 2569. A tag can ask otherwise: `th-u-ca-gregory`, `ar-u-nu-latn`, `de-u-hc-h12`.

## Reference-level explanation

### `intl`

```finch,ignore
pub enum LocaleError: Equatable, Debug, Display { case malformed(String)  case noData(String) }
pub struct Locale: Equatable, Hashable, Debug, Display { /* the tag, hidden */ }

impl Locale {
    pub static func of(_ tag: String) -> Result<Locale, LocaleError>         // BCP 47
    pub static func standard() -> Locale                                     // en-US
    pub static func ofUser(_ variable: (String) -> String?) -> Result<Locale, LocaleError>
    pub static func wishes(_ header: String) -> [Locale]                     // RFC 9110, best first, only those with data

    pub func number<N: Numeric>(_ value: N, _ style: NumberStyle = NumberStyle()) -> String
    pub func percent<N: Numeric>(_ fraction: N, _ style: NumberStyle = NumberStyle()) -> String
    pub func date(_ day: datetime.CivilDate, _ style: DateStyle = DateStyle()) -> String
    pub func time(_ at: datetime.CivilTime, _ style: TimeStyle = TimeStyle()) -> String
    pub func dateTime(_ at: datetime.CivilDateTime, _ date: DateStyle = DateStyle(), _ time: TimeStyle = TimeStyle()) -> String
    pub func money(_ amount: money.Money, _ style: MoneyStyle = MoneyStyle()) -> String
}

pub struct NumberStyle: Equatable, Hashable, Debug {
    pub let digits: Digits = .asGiven          // .asGiven, .exactly(Int), .upTo(Int)
    pub let grouping: Grouping = .standard     // .standard, .never
    pub let sign: Sign = .negative             // .negative, .always
}
pub struct DateStyle: Equatable, Hashable, Debug {
    pub let length: Length = .medium           // .long, .medium, .short
    pub let fields: DateFields = .yearMonthDay // .yearMonthDay, .monthDay, .yearMonth
    pub let weekday: Bool = false
}
pub struct TimeStyle: Equatable, Hashable, Debug {
    pub let precision: TimePrecision = .minutes   // .minutes, .seconds
}
pub struct MoneyStyle: Equatable, Hashable, Debug {
    pub let sign: CurrencySign = .symbol       // .symbol, .narrow, .code
    pub let negative: Negative = .minus        // .minus, .accounting
}
```

`Numeric` is a trait of `intl` for `Int`, `Float64`, `Decimal` and `bignum.BigDecimal`. So this is also how a `Decimal` gets the comma of a language that writes `19,99`, which Ryan asked for when he chose `"19.99"` for JSON. Finch has no overloading by type, and one name for "write this number" is better than three.

`intl` imports `bignum`, `datetime`, `decimal` and `money` for its signatures. That gives a caller nothing: a file that names `Decimal` or `money.Money` imports the module itself. None of the four imports `intl`.

The skeleton of this API compiles and runs today, with the real `Decimal` and `Money`: a generic `number` for the four types, a method `money` beside the module `money`, styles with defaults, a style as a constant of a module, and the result in an f-string with a width.

- **Parallel use.** A `Locale` and every style are immutable values and `Send`. Any number of tasks use one at once, without a lock. There is no cache and no global table that tasks could meet at.
- **Tasks that move.** Nothing is kept for a thread. A call does not wait, block or spawn.
- **Memory.** A call allocates the text that it returns and nothing that stays.
- **Failure.** Only making a `Locale` can fail. Formatting cannot.
- **No default locale in an argument.** The locale is the receiver, so it cannot be left out. Babel, Dart and JavaScript made it an optional argument, and the hidden default came back through it.

### Numbers

`number` first writes the digits that an f-string would, and then dresses them. So `de.number(x, NumberStyle(digits: .exactly(2)))` has the digits of `f"{x:.2f}"`, rounded in the same way, with German separators. `.asGiven` shows a `Float64` as `f"{x}"` does, and a `Decimal` or a `BigDecimal` with its scale, so `19.90` keeps its zero.

A `Decimal` never goes through a `Float64`. `.exactly(n)` is `round(scale: n, mode: .halfEven)`, which exists today. The codes `{x:.2f}` and `{x:,}` for a `Decimal` are [stage 3 of RFC 0040](0040-decimal-and-money.md#plan) and not built. `number` does not need them.

`percent` takes a fraction, as the `%` code of an f-string does, so `0.125` is `12,5 %`. Finch moves the decimal point in the digits. It does not multiply the `Float64`, which would make `7.000000000000001` out of `0.07`. ICU4X does not multiply at all: given `12.5` it writes `12.5%`.

### Dates and times

`DateStyle` names which parts appear and how long they are. The locale decides their order, the words and what stands between them. ICU4X calls these [field sets](https://blog.unicode.org/2025/05/icu4x-20-released.html) and gave up patterns for them, because "a common error in ICU skeletons is to write an incorrect skeleton string". The first pass has three sets and a weekday. More can follow as new cases of `DateFields`.

A `datetime.Zoned` is written through its `civil` field. **The name of a time zone is not in this pass.** "Central European Time" in 657 locales is large data. Write the offset or the name of the city yourself.

The clock, 12 or 24 hours, comes from the locale. `-u-hc-h23` in the tag changes it.

### Money

`money.Currency.of("EUR")` has checked the code against ISO 4217 before a `Money` exists. ICU4X does not check: it wrote `ABC 1.00` for a code that does not exist. A currency made with `Currency.other` is written with its code.

Finch rounds before it calls ICU4X, with `amount.rounded()`, to the digits that `money.Currency` has. ICU4X rounds half away from zero: `2.5` yen became `¥3`. `Money.rounded()` is half to even and makes `2` of it today, and one invoice must not have two rules. For another rule, call `rounded(.halfUp)` on the `Money` first.

`.accounting` writes a negative amount the way bookkeeping does, in `en-US` as `($1,234.56)`. The name of a currency, "1.234,50 Euro", is not in this pass. It needs the larger data of names.

### What it costs

Release builds of Rust programs on macOS arm64, stripped. Each calls ICU4X 2.4.0 with all its locales:

| Program | Size | More than nothing |
| --- | ---: | ---: |
| Nothing | 0.33 MB | |
| Numbers | 0.41 | 0.08 |
| Percent | 0.41 | 0.08 |
| Money with signs | 0.48 | 0.15 |
| Dates in three lengths | 1.26 | 0.93 |
| All of these, with weekday, month and day, and times | 1.50 | 1.17 |

A Finch program that does not import `intl` should gain nothing, since [the linker drops unused code](0035-localization.md#plan). That was measured for the prototype of the paused RFC, and not for this API.

**All locales are in these numbers,** so nobody has to choose languages. The dates are the large part because they follow the calendar of the locale, with the data of the Thai, Persian, Japanese and other calendars.

**The runtime gets a large dependency.** Finch has no ICU4X crate today. Through the crate `icu` come 48 crates of ICU4X and about 100 in all. Naming only the needed ones gives fewer. How much longer the runtime builds was not measured.

**Updates and licence.** New data comes with a new Finch, never by itself, and the release notes say that output can change. The licence, [Unicode-3.0](https://www.unicode.org/license.txt), allows all use and wants its notice kept, in the documentation of Finch and in programs that ship.

### What does not change

f-strings, `{:,}`, `{:.1%}`, `fmt.intWithCommas`, `fmt.percent`, `formatIso`, `sorted()` and `uppercased()` do what they do today, on every machine. `fmt` gets no locale argument. There is one way to write for a program, and one way to write for a reader.

### In or out

| | |
| --- | --- |
| **Numbers, percent, dates, times, money with a sign or code** | In |
| **Compact numbers ("1.2K"), units, relative times, names of currencies and time zones** | Later. ICU4X calls them experimental, or their data is large |
| **Sorting, upper and lower case, plurals, lists, direction** | Later, with the paused RFC. They serve sentences |
| **Translated texts** | Out of this RFC. See [the paused one](0035-localization.md) |
| **Reading numbers and dates back** | Out. `03/04/2026` is two dates. Java 20 [could not read what Java 19 wrote](https://bugs.openjdk.org/browse/JDK-8304925) |
| **Patterns, and a locale that reaches into an f-string** | Out. See below |

## Drawbacks

- **Money and percent use the experimental part of ICU4X.** Its documentation says that it "will usually undergo a major SemVer bump for every ICU4X release". Finch pins the version and hides it behind its own API, so a program does not see the change, but each update is work for us.
- **ICU4X's money is not finished.** [Its own list](https://github.com/unicode-org/icu4x/issues/8159) for calling it stable has 9 of 35 points done, and names 89.9% of Unicode's 27,138 test cases as passing. So some amount in some locale is written wrongly today, and we did not look for which.
- A large dependency in the runtime, for a feature that many programs never use.
- Calls are longer than in Swift. `de.date(day, intl.DateStyle(length: .long))` says everything, and it is a lot to say.
- Output is not stable for ever, and it has spaces that cannot be seen.
- Each call builds its formatter again. The prototype of the paused RFC measured 0.3 to 1.6 µs for one. A table of a million cells would want a kept formatter, which this pass does not have.

## Rationale and alternatives

- **Do nothing.** Each program writes its own separators, and gets India, Switzerland and the yen wrong.
- **A package instead.** Possible. But `wisp`, a mail package and a program then need the same one, and they must agree on what a locale is.
- **Tables in Finch instead of ICU4X.** Separators are small. Dates in 657 locales are 2 MB of data with rules of inheritance. Finch already wraps Rust crates where the data is large.
- **Options as arguments,** `de.number(x, digits: 2, grouping: false)`. Shorter for one call. But the options cannot be kept, named and passed on, and each new option changes every signature. Elixir's `ex_cldr` went this way and has a growing list of keywords.
- **A formatter object,** `de.numbers(style).format(x)`, as in JavaScript and ICU4X. It saves the building for each call, and it is what everybody else has. It can be added later without changing a caller: `{ x in de.number(x, style) }` is the same thing today. Left out because the building is cheap.
- **Methods on the value,** `day.formatted(de)` as in Swift. It reads well. But `datetime`, `decimal`, `money` and `bignum` would then import `intl`, and Swift's own form has a default locale that is hidden state.
- **A locale that reaches into an f-string,** `de.text(f"{n:,} on {day}")`, as C# does with `string.Create(culture, $"…")`. It needs a new kind of f-string and a compiler that passes the locale to each `{}`. And the same `{n:,}` would then print differently by what stands around it.
- **A current locale for a task.** Shorter calls. Every system that has one lost it somewhere: Django and Spring leak it between requests, Elixir loses it in a spawned process, and .NET changed how it flows between versions.

## Prior art

Read on 25 December 2026 through four research agents, which opened the linked pages. Their links were not opened a second time.

| System | What it does | What it teaches |
| --- | --- | --- |
| **JavaScript, `Intl`** | [`new Intl.NumberFormat('de', options)`](https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/Number/toLocaleString): an immutable object from a locale and options. The best-liked of all. Leaving out the locale means the hidden one, and an update of the data [broke tests everywhere](https://github.com/nodejs/node/issues/46123) with a new kind of space | Options apart from the value. A locale that cannot be left out. Say that output changes |
| **ICU4X** | [Formatters with a required locale](https://docs.rs/icu/latest/icu/decimal/index.html), field sets instead of patterns, ["no global caches"](https://icu4x.unicode.org/principles). In Firefox, Chrome and Android | The engine, and the source of `DateStyle` |
| **ICU, `NumberFormatter`** | An ["unlocalized" formatter](https://unicode-org.github.io/icu-docs/apidoc/released/icu4j/com/ibm/icu/number/NumberFormatter.html) is a template kept in a constant, and `.locale(x)` comes last. It replaced a mutable class that was not safe between threads | Exactly a style and a locale. Immutable values need no advice about threads |
| **Swift, `FormatStyle`** | [`value.formatted(style)`](https://raw.githubusercontent.com/swiftlang/swift-foundation/main/Sources/FoundationEssentials/Formatting/FormatStyle.swift), where the style is a value. The locale defaults to the current one, and a cache for all tasks is hidden inside. People [cannot find the options](https://mjtsai.com/blog/2024/05/20/swift-formatstyle-issues/) | Styles as values, without the default and without the cache. Few options, with plain names |
| **Go, `x/text`** | [`message.NewPrinter(language.German)`](https://pkg.go.dev/golang.org/x/text/message), one value passed down, no global. Since years ["time.Time … planned"](https://pkg.go.dev/golang.org/x/text/message) | One value for a request is right. Half a library is not: each stage here is complete |
| **C++20, `std::format`** | [Independent of a locale by default](https://www.open-std.org/jtc1/sc22/wg21/docs/papers/2019/p0645r10.html). Dates were localized by default at first, and [that was repaired](https://www.open-std.org/jtc1/sc22/wg21/docs/papers/2021/p2372r3.html) within a year | `{}` stays as it is |
| **Java, .NET, C** | A locale of the process or the thread. Java needed [lint rules](https://errorprone.info/bugpattern/DefaultLocale), .NET [changed `IndexOf`](https://github.com/dotnet/runtime/issues/43736) with new data, and C code [wrote JSON with commas](https://github.com/nlohmann/json/issues/228) | Every short form that meant "the hidden locale" was regretted |
| **Kotlin** | Made [`uppercase()` independent](https://github.com/Kotlin/KEEP/blob/master/proposals/stdlib/locale-agnostic-case-conversions.md) of the locale, with new names and a deprecation | Starting that way costs nothing |
| **Python, Babel** | [`format_decimal(x, locale='de')`](https://babel.pocoo.org/en/latest/api/numbers.html), with the locale optional | An optional locale is hidden state again |

The same task in three of them:

```js
new Intl.NumberFormat('de', {style: 'currency', currency: 'EUR'}).format(1234.5)   // JavaScript
```

```swift
1234.5.formatted(.currency(code: "EUR").locale(Locale(identifier: "de")))         // Swift, from memory
```

```go
message.NewPrinter(language.German).Sprint(currency.EUR.Amount(1234.5))            // Go, from memory
```

## Verification

- **A locale without data is refused.** ICU4X falls back without a word: `tlh` wrote `€ 5.00` and `12,345`. It has no call for "do you have this locale". [The issue](https://github.com/unicode-org/icu4x/issues/58) is open and planned for its release 2.5. But its data says how it answered. Finch asks for the names of the months, and gets with them the locale that had them. For `de`, `ja`, `th`, `zh-TW`, `en-SE` and 13 more this was the language itself or its parent. For `tlh`, `gsw`, `la`, `haw` and `xx` it was the root, whose months are `M01` to `M12`, and these are `.noData`. Numbers cannot be asked this way: `en`, `ja` and `th` share their separators with the root. Tried in Rust with the data that ICU4X ships.
- Every locale that `of` accepts writes a number, a date and an amount, and no date has `M12` in it.
- The table above, and 20 more locales, against an independent implementation: `Intl` in Node, which uses ICU and not ICU4X. Where the two have different data, the case is noted and left out.
- Money: each currency of ISO 4217 with its digits. Ties round to even. ICU4X and `money.Currency` agree on the digits of each currency, or the difference is listed.
- `number` with `.exactly(n)` has the digits of `f"{x:.nf}"`, for random `Float64`.
- 100,000 calls from eight tasks give the same text as from one, and take no longer for each task.
- A program that does not import `intl` has the size that it had, on all three platforms. **If it does not, `intl` is not put into the runtime.**
- The whole of Finch's tests pass with ICU4X in the runtime, with Miri for the new adapters.

## Plan

| Stage | Work | Must be true to go on |
| --- | --- | --- |
| **1. Locale and numbers** | `Locale` with `of`, `standard`, `ofUser`, `wishes`. `number`, `percent`, `NumberStyle`. The guide chapter and the API page | A locale without data is refused. A program without `intl` does not grow |
| **2. Dates and times** | `date`, `time`, `dateTime`, their styles | Stage 1 on all three platforms |
| **3. Money** | `money`, `MoneyStyle`, and `Decimal` as a `Numeric` | Stage 1. `Decimal` and `money.Money` are there, from [RFC 0040](0040-decimal-and-money.md). The amounts agree with Node for the 30 most used currencies in 20 locales |

Each stage is complete alone. Stages 2 and 3 do not need each other.

## Unresolved questions

- **78.** **ICU4X, or tables of our own?** **Answered** on 25 December 2026: ICU4X.
- **85.** **Is the module called `intl`?** **Answered** on 25 December 2026: yes.
- **88.** **Money in this pass, although ICU4X calls that part experimental and passes 89.9% of Unicode's cases?** **Answered** on 25 December 2026: yes, as the last stage, and only if the amounts of the 30 most used currencies in 20 locales agree with Node.
- **89.** **Options as style values, and not as labelled arguments?** **Answered** on 25 December 2026: yes.
- **90.** **Does `money` refuse a `Float64`?** **Answered** on 25 December 2026, through [questions 92 to 97](0040-decimal-and-money.md#unresolved-questions): yes. Ryan first said "maybe" and asked for a look at a decimal type of fixed size. `money` now takes a `money.Money`, whose amount is a `Decimal`.
- **91.** **Do dates follow the calendar of the locale, so that `th` writes 2569?** **Answered** on 25 December 2026: yes. `-u-ca-gregory` in the tag turns it off.

## Future possibilities

- A kept formatter for large tables, and the parts of a text (which characters are the currency sign) for an interface that styles them.
- `.long` in place of `intl.DateStyle(length: .long)`. Today the short form finds only cases of an enum, and not a constant of a struct (`E0352`).
- The rest of the paused RFC: sorting, plurals and translated texts. Its generated functions would call exactly these methods.
- Compact numbers, units and relative times, when ICU4X calls them stable.

## What was checked

- **Run, the installed Finch** (`main` at `a480bbb0`), macOS 27.2.1 arm64, Apple M5 Max: the program under *Motivation*. A skeleton of the API without ICU4X, which only swaps the `.` for a `,`: a generic `number` for `Int`, `Float64`, `Decimal` and `BigDecimal`, a method `money` that takes a `money.Money` and rounds it, styles with defaults, a style as a constant of a module, and the result in an f-string with a width. It wrote `1234,50 EUR` for 1234.5 euros and for 123450 cents, `1234 JPY` for 1234.5 yen, `2 JPY` for 2.5 yen and `19,99`. A `Float64` as an amount gave the `E0371` shown above.
- **Run earlier, on `2b3af194`, and not again:** `static let` in an `impl`, and two refusals: a constant that calls a function (`E0405`) and `.long` for a constant (`E0352`).
- **Run, ICU4X 2.4.0 with `icu_experimental` 0.7.0** from Rust 1.95.0, on the same machine: every output in this text, the sizes (one build each, `opt-level = 3`, stripped), the bytes of the spaces, `tlh`, `ABC`, the rounding of yen, the tags with `-u-`, and which locale answered for the months, the separators and the plurals of 24 tags.
- **Read:** the source of `icu_experimental` for the currency and percent formatters and its statement about versions. Finch's `datetime`, `bignum`, `decimal`, `money` and `fmt`.
- **Read through agents:** everything under *Prior art*, and ICU4X's two issues, its tutorial on data and its changelog.
- **Not tried:** ICU4X inside Finch's runtime, the size of a Finch program with and without `intl`, Linux, x64, `.accounting`, the narrow sign, `wishes`, `ofUser`, the building time of the runtime, and any timing.
- **From memory:** the Swift and Go lines under *Prior art*.

## References

The linked pages. The research of 25 December 2026 is in the session that wrote this, and in [RFC 0035](0035-localization.md) for texts.
