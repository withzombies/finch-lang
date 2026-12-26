# RFC 0039: Numbers, dates and money in the format of the reader

**Status:** Paused since 25 December 2026, and revised on that day after a review. Ryan accepted a first design, all three stages, and then put it aside: "We'll revisit locale formats after, i think it needs to bake a bit more". Four reviews then looked for faults and found them: formatting could stop the program, money was rounded twice, and two entry points turned to English without a word. This text is the design after the review. Ryan answered what it changes, [questions 105 to 112](#unresolved-questions), on 26 December 2026: seven as recommended, and for question 108 he chose that `ofUser` and `best` fall back and do not give `nil`. He has not said to start, so the RFC stays paused. Nothing of `intl` is built, nothing is saved elsewhere and nobody works on it. *Today* describes the installed Finch on 25 December 2026 (`main` at `a480bbb0`). Code marked `ignore` shows the proposal and does not compile. The outputs in the tables come from ICU4X 2.4.0 called from Rust and from Node, not from Finch. See [What was checked](#what-was-checked) for who ran what.

This is the first, small part of [RFC 0035, dates, numbers and texts in the language of the reader](0035-localization.md). That RFC is paused too. Ryan asked on 25 December 2026 for a pass with numbers, dates and money only, and without translated texts. What he decided there on 24 December holds here: nothing that Finch has today changes with a locale, and the default is `en-US`. Where the two texts differ, this one is newer: dates follow the calendar of the locale, and money has data for every locale.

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
4. **Finch decides the digits.** How many digits an amount shows, and how it is rounded, is Finch's rule and is written in the style. The library below only dresses the digits.

It wraps ICU4X, the Rust library of the Unicode project. Linked from C on macOS, all of it adds 1.3 MB to a program that uses it. For a Finch program, and for one that does not import `intl`, this is not measured yet.

**Numbers and dates can be built on ICU4X 2.4.0. Money cannot yet.** Its currency formatter rounds every amount by its own table and offers no way to turn that off. See [Money](#money).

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

A German reader expects `24.12.2026`, `1.234.567,50` and `1.234.567,50 €`. A reader in India expects `12,34,567.50`. A Japanese invoice has no decimals at all: `￥1,234,568`. A `Money` knows its amount exactly and how many digits its currency has, but it writes them in one way only. Nothing in the library can write the others, and a program cannot do it well by itself, because the rules are data: hundreds of locales, each with its separators, its order of day and month, and the place of the currency sign.

Who needs it: a shop that shows a price, a server with visitors from two countries, an exported table, a letter. A page in English with `1.234,50 €` is already better for a German reader, and a page in German with `1,234.50` is wrong.

**What the first user asked for is only partly here.** `wisp` ranks its needs (RFC 0007 of `wisp`, in `crates/wisp/rfcs/0007-languages.md` of `finch-wisps`): plurals first, then dates, then numbers, and for money "Nothing". It also needs to know whether a language is written from right to left. This RFC gives it numbers and dates, and the choice of a locale for a request. Plurals, direction and translated texts stay in RFC 0035, so `wisp` keeps its own layer for sentences.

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

**Two calls fall back, and no other.** `ofUser` gives `standard()` when nothing is set, and for `C` and `POSIX`. `best` gives the first locale that the program offers when no wish fits. Ryan chose this on 26 December 2026 ([question 108](#unresolved-questions)): a call that always has an answer is shorter to use than an optional. A mistake is still an error and never English: `Locale.of("de_DE")` is `.malformed("de_DE")`, and a language without data, such as `tlh`, is `.noData("tlh")`.

A locale cannot be a constant of a module, because making one is a call (`E0405` today). Make it where the program starts, or for each request.

### Numbers, dates and money

Each row is one locale. The outputs are those of ICU4X 2.4.0. A second run got the same characters:

| | `number(1234567.5, twoDigits)` | `percent(0.125)` | `date(day)` | `time(at)` | `money(euros)` | `money(yen)` |
| --- | --- | --- | --- | --- | --- | --- |
| `en-US` | 1,234,567.50 | 12.5% | Dec 24, 2026 | 3:04 PM | €1,234,567.50 | ¥1,234,568 |
| `de` | 1.234.567,50 | 12,5 % | 24.12.2026 | 15:04 | 1.234.567,50 € | 1.234.568 ¥ |
| `fr` | 1 234 567,50 | 12,5 % | 24 déc. 2026 | 15:04 | 1 234 567,50 € | 1 234 568 JP¥ |
| `en-IN` | 12,34,567.50 | 12.5% | 24 Dec 2026 | 3:04 PM | €12,34,567.50 | JP¥12,34,568 |
| `ja` | 1,234,567.50 | 12.5% | 2026/12/24 | 15:04 | €1,234,567.50 | ￥1,234,568 |

Node, which uses another library with the same Unicode data one version older, agrees in 28 of the 30 cells. It writes `1 234 568 JPY` for French yen and `3:04 pm` for `en-IN`. The yen in this table are 1234567.5 rounded up by ICU4X. Finch would write `1,234,568` too, because half to even goes to the even 8.

The same code gives every row. Only the value `locale` differs:

```finch,ignore
import datetime
import intl
import money

let twoDigits = intl.NumberStyle(digits: .exactly(2))        // a constant of the module

func row(_ locale: intl.Locale, price: money.Money, day: datetime.CivilDate) -> String {
    return f"{locale.number(1234567.5, twoDigits)} | {locale.date(day)} | {locale.money(price)}"
}
```

**A style says what to show, and a locale says how.** A style has no language in it:

```finch,ignore
intl.NumberStyle(digits: .exactly(2))                        // 1.234.567,50
intl.NumberStyle(grouping: .never)                           // 1234567,5
intl.DateStyle(length: .long)                                // 24. Dezember 2026
intl.DateStyle(length: .long, fields: .yearMonthDayWeekday)  // Donnerstag, 24. Dezember 2026
intl.DateStyle(fields: .monthDay)                            // 24. Dez.
intl.DateStyle(length: .long, fields: .yearMonth)            // Dezember 2026
intl.TimeStyle(precision: .seconds)                          // 15:04:05
intl.MoneyStyle(currency: .code)                             // -1.234,50 CHF and -USD 1,234.50
```

**There are lengths and no patterns.** `"dd.MM.yyyy"` is a guess about somebody else's language. For a file or a protocol, use `formatIso`.

**Choose the digits of a `Float64` that you calculated.** The default shows a number as it is, so `de.number(0.1 + 0.2)` is `0,30000000000000004`, as `f"{0.1 + 0.2}"` is `0.30000000000000004`. With `twoDigits` it is `0,30`. A `Decimal` has no such digits.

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
de.money(fuel, intl.MoneyStyle(digits: .asGiven))            // 1,759 €, a price for one litre
de.number(Decimal.parse("19.99")?)                           // 19,99
```

The style decides the digits, and its default is the digits of the currency in `money.Currency`: two for the euro, none for the yen, three for the Kuwaiti dinar. An amount with more digits is rounded in the text, half to even unless the style names another rule. The `Money` itself is not changed. `.asGiven` shows every digit that the amount has, for a price of one unit or a rate.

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

A server has no current user. It chooses once for each request, from the languages that it has, and passes the value on:

```finch,ignore
let offered = [english, german, japanese]                                  // made once, when the server starts
let reader = intl.Locale.best(for: header, among: offered)                 // header: "de-AT,de;q=0.8"
let body = invoice(for: order, reader)
```

`best` gives a language that the site has, with the region of the reader. For `de-AT,de;q=0.8` that is `de-AT`. For `fr-FR,en;q=0.8` on this site it is `en-FR`: English words with French habits, `24 Dec 2026` and `15:04`. A French month inside an English sentence would be wrong, and a medium date has the name of a month in it. When the reader wants nothing that the site has, the answer is `nil`, and the program writes its own default.

Three tasks can answer a German, an English and a Japanese request at the same moment. Each has its own `reader`, and nothing is shared.

### Five things to know

- **The text is for people.** It changes when Unicode corrects its data, which comes with a new Finch. Do not read it back, and do not store it. A test should compare it only for a locale and a case that it cares about.
- **Some spaces are not the space of the keyboard.** In `1.234,50 €` the space is U+00A0, so that the sign stays on the line. French groups with U+202F, and `3:04 PM` has one too. `==` against a text typed by hand fails, and nobody sees why. Node writes an ordinary space in `3:04 PM`, so the two cannot be compared byte for byte.
- **A width in an f-string counts wrongly for some locales.** A Hebrew or Arabic amount begins with marks that take no room, and a Japanese sign takes the room of two. `{locale.money(price):>18}` lines up only for Latin letters.
- **Digits and calendars belong to the locale.** `ar-EG` writes `١٬٢٣٤٫٥`, and `th` writes the year 2569. `locale.with(calendar: .gregorian)` and `locale.with(digits: .latin)` ask otherwise.
- **A month of the Gregorian calendar is not a month elsewhere.** In `fa`, December 2026 is parts of Azar and Dey 1405. To name a period of your books, such as "December 2026", use `with(calendar: .gregorian)`.

## Reference-level explanation

### `intl`

```finch,ignore
pub enum LocaleError: Equatable, Debug { case malformed(String)  case noData(String) }   // Display is written by hand
pub struct Locale: Equatable, Hashable, Debug, Display { /* the canonical tag, hidden */ }

impl Locale {
    pub static func of(_ tag: String) -> Result<Locale, LocaleError>              // BCP 47
    pub static func ofPosix(_ name: String) -> Result<Locale?, LocaleError>       // "de_DE.UTF-8@euro"
    pub static func ofUser(_ variable: (String) -> String?) -> Result<Locale, LocaleError>
    pub static func standard() -> Locale                                          // en-US
    pub static func best(for header: String, among offered: [Locale]) -> Locale   // RFC 9110

    pub func with(calendar: Calendar) -> Locale     // .gregorian, .ofLocale
    pub func with(digits: DigitSet) -> Locale       // .latin, .ofLocale
    pub func with(hours: HourCycle) -> Locale       // .h12, .h23, .ofLocale

    pub func number<N: Numeric>(_ value: N, _ style: NumberStyle = NumberStyle()) -> String
    pub func percent<N: Numeric>(_ fraction: N, _ style: NumberStyle = NumberStyle()) -> String
    pub func date(_ day: datetime.CivilDate, _ style: DateStyle = DateStyle()) -> String
    pub func time(_ at: datetime.CivilTime, _ style: TimeStyle = TimeStyle()) -> String
    pub func dateTime(_ at: datetime.CivilDateTime, date: DateStyle = DateStyle(), time: TimeStyle = TimeStyle()) -> String
    pub func zoned(_ at: datetime.Zoned, date: DateStyle = DateStyle(), time: TimeStyle = TimeStyle()) -> String
    pub func money(_ amount: money.Money, _ style: MoneyStyle = MoneyStyle()) -> String
}

pub struct NumberStyle: Equatable, Hashable, Debug {
    pub let digits: FractionDigits = .asGiven        // .asGiven, .exactly(Int), .upTo(Int)
    pub let grouping: Grouping = .standard           // .standard, .always, .never
    pub let sign: NumberSign = .negative             // .negative, .always
}
pub struct DateStyle: Equatable, Hashable, Debug {
    pub let length: DateLength = .medium             // .long, .medium, .short
    pub let fields: DateFields = .yearMonthDay       // .yearMonthDay, .yearMonthDayWeekday, .monthDay, .monthDayWeekday, .yearMonth
}
pub struct TimeStyle: Equatable, Hashable, Debug {
    pub let precision: TimePrecision = .minutes      // .minutes, .seconds
}
pub struct MoneyStyle: Equatable, Hashable, Debug {
    pub let currency: CurrencySign = .symbol         // .symbol, .narrow, .code
    pub let negative: NegativeMoney = .minus         // .minus, .accounting
    pub let digits: MoneyDigits = .ofCurrency        // .ofCurrency, .asGiven, .exactly(Int)
    pub let rounding: bignum.RoundingMode = .halfEven
}
```

The names of the option types say what they belong to, because the public types of an imported module can be written without `intl.` and a `Sign` or a `Length` would meet the names of a program. The weekday is a case of `DateFields`, so a style that makes no sense, a weekday with only year and month, cannot be written. `dateTime` and `zoned` label their two styles, so that a caller who wants seconds does not write an empty `DateStyle()` first.

`intl` imports `bignum`, `datetime`, `decimal` and `money` for its signatures. That gives a caller nothing: a file that names `Decimal` or `money.Money` imports the module itself. None of the four imports `intl`.

- **Parallel use.** A `Locale` and every style are immutable values and `Send`. Any number of tasks use one at once, without a lock. There is no cache and no global table that tasks could meet at.
- **Tasks that move.** Nothing is kept for a thread. A call does not wait, block or spawn.
- **Memory.** A call allocates the text that it returns and nothing that stays. The digits of a style are limited, so a style cannot ask for a text of a hundred million characters.
- **Failure.** Making a `Locale` can fail, and says so in its result. **No value makes formatting fail:** every number, date and `Money` that the types can hold is written. A style with digits outside 0 to 100 is a mistake of the programmer and stops the program at the call, as an index out of range does.
- **No default locale in an argument.** The locale is the receiver, so it cannot be left out. Babel, Dart and JavaScript made it an optional argument, and the hidden default came back through it.

### Making a locale

**`of`** reads a BCP 47 tag and keeps its canonical form. Old codes become the present ones: `iw` is `he`, `in` is `id`, `tl` is `fil`. ICU4X does this only when asked, through `LocaleCanonicalizer`. Without it these seven gave the data of no language at all: `iw`, `in`, `tl`, `mo`, `sh`, `jw`, `cmn`. Two locales are equal when their canonical tags are, so `of("de-DE")` and `of("DE-de")` are equal, and `of("de")` is another value.

Three things are refused and not guessed:

| Tag | Result | Why |
| --- | --- | --- |
| `tlh`, `gsw`, `haw`, `la` | `.noData` | ICU4X ships no data for the language. Alone it would write `2026 M12 24` |
| `und`, `de_DE` | `.malformed` | No language, or not BCP 47 |
| `de-u-ca-bogus`, `de-u-hc-h99` | `.malformed` | ICU4X formats these as if the key were not there |

**Whether a language has data comes from a list**, which the build of Finch makes from the data of ICU4X (`iter_ids` of its data crates gave 452 identifiers). The first design asked ICU4X for the names of the months and looked at which locale answered. That worked for all 452, but it would have linked the data of dates into a program that only writes numbers. A region without data of its own is accepted: `en-BR` writes as `en` does, because Unicode has no Brazilian habits for English. That is a quiet fallback in the region and not in the language, and the guide says so.

**`ofPosix`** reads the form of the environment, `de_DE.UTF-8@euro`: language, `_` region, then a codeset and a modifier, which are dropped, except that `@latin` and `@cyrillic` become the script. `C`, `POSIX` and the empty text give `nil`. This is the only other grammar, and it has a name of its own so that it can be tested.

**`ofUser`** asks for variables through the closure, so that a test can pass its own, in this order:

1. `LC_ALL`, if it is set and not empty. It decides alone.
2. Otherwise the language of `LC_MESSAGES` or else `LANG`, with the region of the first of `LC_TIME`, `LC_NUMERIC` and `LC_MONETARY` that is set. Somebody with `LANG=en_US.UTF-8` and `LC_TIME=de_DE.UTF-8` chose English with German formats in the settings of the desktop, and gets `en-DE`: `24 Dec 2026` and `15:04`.
3. If nothing is set, or only `C` or `POSIX`: `standard()`.

One `Locale` cannot hold three different regions. If `LC_TIME` and `LC_NUMERIC` differ, the first in the order wins, and the guide says so. A program piped into another, `LC_ALL=C tool | awk`, gets `en-US` and so `1,234.5`. `ofUser` does not tell it that nothing was set. What a tool prints for other programs it prints without `intl`, or it asks `ofPosix`, which keeps the `nil`. A language without data is `.err(.noData)`, so a tool decides for itself what a speaker of Swiss German sees: `gsw` has no data in ICU4X, though Node has it. macOS keeps the 24 hour switch and its own separators outside the environment. They are not read.

**`best(for:among:)`** follows RFC 9110. Wishes are tried from the highest `q` down, `q=0` means "not this one", and `*` stands for the first offered locale. A wish and an offered locale match when language and script agree after canonicalizing and after adding the likely script and region (`zh-TW` is `zh-Hant-TW`, and `sr` is not `sr-Latn`). The result is the offered locale with the region of the wish. Extensions in the header are dropped: a visitor does not choose the calendar and the digits of an invoice, and the number of different locales that a server can be made to build stays small. A malformed wish is skipped. At most 32 wishes are read. If no wish fits, or the header is empty, the result is the first offered locale: the order of the list says which language the server speaks by default. With an empty list it is `standard()`. The first offered locale is how this text reads Ryan's answer, "fall back to a standard locale", for a server: `en-US` would be a language that the server does not offer.

### Numbers

`Numeric` is a trait of `intl` with one method, which gives the digits of the value for a `FractionDigits`: a sign, decimal digits and where the point stands, or "not a number", or "infinite". `intl` implements it for every integer type of the language, `Float64`, `Decimal`, `bignum.BigInt`, `bignum.BigUInt` and `bignum.BigDecimal`. A type of a program can implement it too. The result is a checked value and not a text, so a wrong implementation cannot put other characters into a number.

| | `.asGiven` | `.exactly(n)` | `.upTo(n)` |
| --- | --- | --- | --- |
| Integers | All digits | The digits and `n` zeros | All digits |
| `Float64` | As `f"{x}"`: the shortest text that reads back as the same value | As `f"{x:.nf}"` | As `.exactly(n)`, then without zeros at the end |
| `Decimal`, `BigDecimal` | With its scale: `19.90` keeps the zero | Rounded half to even to `n` places, or filled with zeros | Rounded to `n` places if it has more, otherwise as given |

- **No value stops the program.** A `Decimal` is not padded with `round(scale:mode:)`, which stops for a number of 28 digits. `intl` writes the zeros into the text.
- **A number that shows only zeros has no minus,** for every type. `-0.004` with two digits is `0,00`. `.always` writes `+` for a number above zero and nothing for zero.
- **Not a number and infinity** are written as Unicode's data for the locale has them, `NaN` and `∞` in most. ICU4X's number type holds neither, so `intl` writes them itself. Where the texts come from in ICU4X was not looked up.
- **`percent` takes a fraction,** as the `%` code of an f-string does, so `0.125` is `12,5 %` and the `Int` `1` is `100 %`. Finch moves the decimal point in the digits. It does not multiply the `Float64`, which would make `7.000000000000001` out of `0.07`. The digits of the style count after the move. ICU4X does not multiply at all: given `12.5` it writes `12.5%`.
- **`.always` for grouping** exists because `es`, `pl`, `pt-PT`, `hu` and `it` write `1234,5` beside `12.345,5`. A column of numbers wants one rule.

**ICU4X's percent is wrong for Arabic and Persian digits.** `ar-EG` gave `١٢٫٥%` with the Latin sign, where Node has `١٢٫٥٪`. 34 of 440 locales differed. Stage 1 does not ship percent for a locale that differs from Node, or `intl` places the sign itself.

### Dates and times

`DateStyle` names which parts appear and how long they are. The locale decides their order, the words and what stands between them. ICU4X calls these [field sets](https://blog.unicode.org/2025/05/icu4x-20-released.html) and prefers them to the short codes of ICU, because "a common error in ICU skeletons is to write an incorrect skeleton string". The first pass has five sets. More can follow as new cases of `DateFields`.

**A `datetime.Zoned` is written by `zoned`, with its offset:** `24.12.2026, 15:04 GMT+1`. `dateTime` takes only a civil time and writes no zone. A server that sends `15:04` to readers in three zones, with nothing behind it, has told two of them the wrong time, and no code shows that. The offset needs one small pattern for each locale. **The name of a zone,** "Central European Time", is not in this pass: that is large data. Finch has no overloading by type, so the method for a `Zoned` needs its own name, and it is chosen now.

The clock, 12 or 24 hours, and the calendar come from the locale. `with(hours:)` and `with(calendar:)` change them. They replace a key in the tag. Adding `-u-ca-gregory` to a text by hand fails when the tag has an extension already.

### Money

**Finch gives ICU4X finished digits, and nothing rounds them again.** The amount is rounded once, by the `rounding` of the style, to the digits that `MoneyDigits` names:

| `MoneyDigits` | Digits | For |
| --- | --- | --- |
| `.ofCurrency` | Those of `money.Currency`, which are ISO 4217's | An amount to pay. It agrees with `minorUnits()` |
| `.asGiven` | Those of the amount | A price of one unit, a rate |
| `.exactly(n)` | `n` | A table with one width, or `$5` with `n` as 0 |

**ICU4X 2.4.0 cannot do this.** Its `CurrencyFormatter` rounds every amount to the digits of Unicode's table, half away from zero, and its options have one field, which is not this one. So:

- **Two tables.** Unicode has no decimals for 15 currencies where ISO 4217 has two, or three for the Iraqi dinar: AFN, ALL, COP, HUF, IDR, IQD, IRR, KPW, LAK, LBP, MGA, MMK, SOS, SYP, YER. 1234.495 forint is `1234.50 HUF` after `rounded()` today, and ICU4X then writes `1235 Ft`. One rounding gives 1234. The page and `minorUnits()` would differ.
- **Two rules.** ICU4X writes `¥3` for 2.5 yen. `Money.rounded()` makes `2` of it.
- **Other currencies.** A currency made with `Currency.other` gets two digits whatever it has: 0.00012345 BTC was `BTC 0.00`. A code of more than three letters cannot be passed at all.
- **No price of one unit.** `1,759 €` for a litre cannot be written.

There are two ways out, and neither was tried. Finch writes the digits with ICU4X's number formatter and puts them into the currency pattern of the locale itself, from ICU4X's data. Or ICU4X gets an option for the digits; its developers have not decided its rounding yet. **Stage 3 does not start before one of them works.**

`money.Currency.of("EUR")` has checked the code against ISO 4217 before a `Money` exists. ICU4X does not check: it wrote `ABC 1.00` for a code that does not exist. A currency made with `Currency.other` is written with its code and its own digits, where the locale puts a code. That holds also for `Currency.other(code: "EUR", digits: 4)`, which is not equal to `Currency.eur`.

**Half to even is Finch's rule for money, and not every law's.** The rule of the European Union for the euro and the Polish rule for VAT round a half up. `MoneyStyle(rounding: .halfUp)` writes that. A `Money` never rounds by itself, and `intl.money` does not change it: it rounds the text that it shows, by a rule that the style holds.

`.narrow` writes `$5.00` for the dollars of the United States, Canada, Australia and Mexico alike. The default `.symbol` writes `CA$5.00` in `en-US`. `.accounting` writes a negative amount the way bookkeeping does, in `en-US` as `($1,234.56)`. German, Spanish and Swedish have no such form and keep the minus. The name of a currency, "1.234,50 Euro", is not in this pass. It needs the larger data of names.

### What it costs

Release builds of Rust programs on macOS arm64, stripped, with ICU4X 2.4.0 and all its locales. A second build gave the same bytes. The last column is the same code as a static library, linked from C with `-dead_strip`, which is how Finch links on macOS:

| Program | Size | More than nothing | Linked from C |
| --- | ---: | ---: | ---: |
| Nothing | 0.33 MB | | 0.31 |
| Numbers | 0.41 | 0.08 | 0.38 |
| Percent | 0.41 | 0.08 | |
| Money with signs | 0.48 | 0.15 | 0.48, with numbers and percent |
| Dates in three lengths | 1.26 | 0.93 | |
| All of these, with weekday, month and day, and times | 1.50 | 1.17 | 1.51, with the narrow sign and accounting |

Dates with the Gregorian calendar only take 0.70 MB and not 1.26. The others are the Thai, Persian, Japanese and further calendars. Without `-dead_strip` every program was 21.9 MB. Linux, which drops unused code in another way, was not tried.

**A program that does not import `intl` should gain nothing.** This is not measured for Finch. A program that prints one line is 1.19 MB today and has nothing of `regex` or `rustls` in it, which the runtime also carries, so the linker does drop what is not used on macOS.

**The runtime gets a large dependency.** `icu` and `icu_experimental` bring 71 crates, 34 of them of ICU4X. 17 are in Finch already, so 54 are new. Without money and percent it is 43, and 31 new. A clean release build of the library took 12 s on 18 cores, 63 s of processor time, on a busy machine. The archive of the runtime, 34 MB today, would grow by about 30 MB. `icu_experimental` had three versions in 2026, each of which can break its callers.

**Each call builds its formatter again, and that is most of the call.** 200,000 calls each, best of seven, on a busy machine:

| Locale | What | Build and write | With a kept formatter |
| --- | --- | ---: | ---: |
| `de` | A number | 110 ns | 46 ns |
| `de` | Money | 534 | 108 |
| `de` | A date | 662 | 120 |
| `ja` | A date | 707 | 117 |
| `en-US` | A date | 1,774 | 142 |
| `en-US` | Money | 1,247 | 152 |
| `en-US` | Date and time | 2,923 | 268 |

`en-US` is the slowest, because ICU4X looks in three places for its data. A million dates in `en-US` take 1.8 s and not 0.14. A page with fifty values takes 0.1 ms. See [question 111](#unresolved-questions).

**Updates and licence.** New data comes with a new Finch, never by itself, and the release notes say that output can change. A new era of Japan or a new currency needs the program built again. The licence, [Unicode-3.0](https://www.unicode.org/license.txt), allows all use and wants its notice kept, in the documentation of Finch and in programs that ship. How the notice reaches a program that ships is not designed.

### What does not change

f-strings, `{:,}`, `{:.1%}`, `fmt.intWithCommas`, `fmt.percent`, `formatIso`, `sorted()` and `uppercased()` do what they do today, on every machine. `fmt` gets no locale argument. There is one way to write for a program, and one way to write for a reader.

### In or out

| | |
| --- | --- |
| **Numbers, percent, dates, times, the offset of a zone, money with a sign or code** | In |
| **Compact numbers ("1.2K"), units, relative times, names of currencies and time zones, a range of dates, a month by itself** | Later. ICU4X calls them experimental, or their data is large |
| **Sorting, upper and lower case, plurals, lists, direction** | Later, with RFC 0035. They serve sentences |
| **Translated texts** | Out of this RFC. See [RFC 0035](0035-localization.md) |
| **Reading numbers and dates back** | Out. `03/04/2026` is two dates. Java 20 [could not read what Java 19 wrote](https://bugs.openjdk.org/browse/JDK-8304925), and Java answered by reading more loosely. A form where a German types `1.234,50` needs the separators of the locale, which could be given out later |
| **Patterns, and a locale that reaches into an f-string** | Out. See below |

## Drawbacks

- **Money cannot be built on ICU4X as it is,** and its developers still decide the rounding, the layout of the data and whether a formatter serves one currency or many.
- **Money and percent use the experimental part of ICU4X.** Its documentation says that it "will usually undergo a major SemVer bump for every ICU4X release". Finch pins the version and hides it behind its own API, so a program does not see the change, but each update is work for us.
- **ICU4X's money is not finished.** A [comment on its list](https://github.com/unicode-org/icu4x/issues/8159) for calling it stable names 89.9% of Unicode's 27,138 test cases as passing, and 98.1% of the 18,646 for the standard and the accounting form, which are the ones used here. None of the 66 points of the list is marked as done.
- **ICU4X and Node disagree today.** For 30 currencies in 24 locales with two amounts, 278 of 1,440 texts with a sign differed. All 60 of `de-AT` did: `€ 1 234 567,50` where Node writes `€ 1.234.567,50`. `fr-CH` differed in 52. Seven locales wrote `JP¥` where Node writes `JPY`, which ICU4X corrected after 2.4.0.
- A large dependency in the runtime, for a feature that many programs never use.
- Calls are longer than in Swift. `de.date(day, intl.DateStyle(length: .long))` says everything, and it is a lot to say.
- Output is not stable for ever, and it has spaces that cannot be seen. They do not exist in the letters of an SMS.
- One `Locale` holds one region, where a desktop can set three.
- `fmt.intWithCommas`, `{:,}` and `locale.number` are three ways to group digits. Two are for programs and one is for readers, and a newcomer has to learn which.

## Rationale and alternatives

- **Do nothing.** Each program writes its own separators, and gets India, Switzerland and the yen wrong.
- **A package instead.** RFC 0035 says that it is possible today, and its prototype was one. A package pins Unicode's data apart from the compiler, so a new Finch does not change what a program prints, and a crate that breaks three times a year stays out of the runtime. Against it: `wisp`, a mail package and a program then need the same package, and must agree on what a locale is.
- **The `Locale` in the library and the formats in a package.** The library would have `of`, `ofUser`, `best` and the value, and a package the calls that need data. Packages agree on the type, and the runtime gets only the reading of tags. But choosing a locale needs the list of those with data, which belongs to the formats, and a program then has two things to keep at the same version. [Question 112](#unresolved-questions).
- **Tables in Finch instead of ICU4X.** Separators, the percent sign, the names of months and days and the signs of 30 currencies are about 1 KB for a locale, estimated from Node's data, so 20 locales are 20 KB against 1.2 MB. What costs is the rest: every locale, the calendars that are not Gregorian, and a program that makes the tables from Unicode's files for each release. Finch already wraps Rust crates where the data is large.
- **Options as arguments,** `de.number(x, digits: 2, grouping: false)`. Shorter for one call. But the options cannot be kept, named and passed on, and each new option changes every signature. Elixir's `ex_cldr` went this way and has a growing list of keywords.
- **A formatter object,** `de.numbers(style).format(x)`, as in JavaScript and ICU4X. It saves the building for each call, which is 2 to 12 times the writing. Both projects say to keep one: MDN that making it for each call "is potentially inefficient", ICU4X that "reusable objects should be kept for later use". It is left out because the short call must be the good one, and a second way to do the same asks every caller to choose. It can be added without changing a caller. ICU4X's formatters can go to another task only with its feature `sync`, so the runtime turns that on from the start.
- **Methods on the value,** `day.formatted(de)` as in Swift. It reads well. But `datetime`, `decimal`, `money` and `bignum` would then import `intl`, and Swift's own form has a default locale that is hidden state.
- **A locale that reaches into an f-string,** `de.text(f"{n:,} on {day}")`, as C# does with `string.Create(culture, $"…")`. It needs a new kind of f-string and a compiler that passes the locale to each `{}`. And the same `{n:,}` would then print differently by what stands around it.
- **A current locale for a task.** Shorter calls. Every system that has one lost it somewhere: Django and Spring leak it between requests, Elixir loses it in a spawned process, and .NET changed how it flows between versions.
- **The digits of Unicode for money,** so that forint have none. That is what a reader in Hungary sees in a shop. But the amount of a `Money` and its `minorUnits()` would then disagree with the page. `.exactly(0)` writes it when a program wants it.
- **`nil` when there is nothing to choose,** for `ofUser` and `best`, so that the program writes its own `?? standard()`. The review asked for it, and this text had it for a day: the fallback is then in the code of the program. Ryan decided against it on 26 December 2026. Every caller would write the same `??`.
- **A list of all wishes with data,** which the first design had as `wishes`. The caller then matches by hand, and `wishes(header).first ?? standard()` turned to English for an empty header and for one that nobody could serve, with no difference.

## Prior art

The pages were read through research agents on 25 December 2026. A review agent then opened every link again. Three claims of the first text were wrong and are corrected here.

| System | What it does | What it teaches |
| --- | --- | --- |
| **JavaScript, `Intl`** | [`new Intl.NumberFormat('de', options)`](https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/Intl/NumberFormat/NumberFormat): an object from a locale and options. Leaving out the locale means the hidden one. An update of the data put a new kind of space before `PM`, and [the tests of a project failed](https://github.com/nodejs/node/issues/46123); V8 took the space back | Options apart from the value. A locale that cannot be left out. Say that output changes |
| **ICU4X** | [Formatters that take a locale](https://docs.rs/icu/latest/icu/decimal/index.html), field sets beside patterns, ["no global caches"](https://icu4x.unicode.org/principles). Its blog names Firefox, Android and Flutter as users | The engine, and the source of `DateStyle`. It keeps a module for patterns, for those who need them |
| **ICU, `NumberFormatter`** | An ["unlocalized" formatter](https://unicode-org.github.io/icu-docs/apidoc/released/icu4j/com/ibm/icu/number/NumberFormatter.html) is a template kept in a constant, and `.locale(x)` comes last. It is "immutable and thread safe" | Exactly a style and a locale. Immutable values need no advice about threads |
| **Swift, `FormatStyle`** | [`value.formatted(style)`](https://raw.githubusercontent.com/swiftlang/swift-foundation/main/Sources/FoundationEssentials/Formatting/FormatStyle.swift), where the style is a value. The locale defaults to the current one, and "Foundation caches identical instances". People [cannot find the options](https://mjtsai.com/blog/2024/05/20/swift-formatstyle-issues/), and like that no formatter has to be kept | Styles as values, without the default. Few options, with plain names. The cache is why its short call is fast |
| **Go, `x/text`** | [`message.NewPrinter(language.German)`](https://pkg.go.dev/golang.org/x/text/message), one value passed down, no global. "Other builtin types such as time.Time and slices are planned" | One value for a request is right. Half a library is not: each stage here is complete |
| **C++20, `std::format`** | [Independent of a locale by default](https://www.open-std.org/jtc1/sc22/wg21/docs/papers/2019/p0645r10.html). Dates were localized by default at first, and [that was repaired](https://www.open-std.org/jtc1/sc22/wg21/docs/papers/2021/p2372r3.html) as a defect | `{}` stays as it is |
| **Java, .NET, C++** | A locale of the process or the thread. Java needed [a lint](https://errorprone.info/bugpattern/DefaultLocale), .NET 5 [changed what `IndexOf` finds](https://github.com/dotnet/runtime/issues/43736), and a C++ library [wrote JSON with commas](https://github.com/nlohmann/json/issues/228) | Every short form that meant "the hidden locale" was regretted |
| **Kotlin** | Made [`uppercase()` independent](https://github.com/Kotlin/KEEP/blob/master/proposals/stdlib/locale-agnostic-case-conversions.md) of the locale, with new names and a deprecation | Starting that way costs nothing |
| **Python, Babel** | [`format_decimal(x, locale='de')`](https://babel.pocoo.org/en/latest/api/numbers.html), with the locale optional | An optional locale is hidden state again |
| **ECMA-402** | Later [added](https://tc39.es/proposal-intl-numberformat-v3/out/numberformat/proposed.html) a sign that leaves out the minus of a zero, a way to drop `.00`, steps of 0.05 and a range of two values. It rounds a half away from zero | What a small API is asked for next. The first is a rule here, the second is `.exactly(0)`, the others are later |

The same task in three of them. All three were run:

```js
new Intl.NumberFormat('de', {style: 'currency', currency: 'EUR'}).format(1234.5)   // 1.234,50 €
```

```swift
1234.5.formatted(.currency(code: "EUR").locale(Locale(identifier: "de")))         // 1.234,50 €
```

```go
message.NewPrinter(language.German).Sprint(currency.EUR.Amount(1234.5))            // EUR 1.234,50
```

Go writes the code and not the sign. That is the half library of the table.

## Verification

Each check names the result that stops the stage.

| Check | Stops the stage if |
| --- | --- |
| Every identifier in the list of locales writes a number, a date and a time, also with each calendar | One fails, or a date has `M12` in it without `with(calendar:)` |
| The seven old codes, `und`, and unknown values of `-u-` keys | One is accepted as it stands |
| `ofUser` and `ofPosix` for a table of settings: `LC_ALL`, mixed categories, `C`, nothing, `sr_RS@latin`, `de_DE@euro`. `ofUser` gives `en-US` for `C` and for nothing, and `ofPosix` gives `nil` | One differs from the table |
| `best` for a table of headers: `q=0`, `*`, `zh-TW`, `iw`, `en_US`, an extension, an empty text, 1,000 wishes, no wish that fits, an empty list of offers | One differs, or the call takes longer with more wishes than 32 |
| Numbers, percent, dates and times for 24 locales against `Intl` in Node, with spaces made equal | A cell differs that is not in a list in the test, with its reason. The list starts with `en-IN` time and the percent of Arabic digits |
| `number` with `.exactly(n)` has the digits of `f"{x:.nf}"`, for random `Float64` | One differs |
| Every `Decimal` of 28 digits and every `Money`, with every style | The program stops |
| A text of money for each currency of ISO 4217, and for `Currency.other` with 0, 4 and 8 digits | A digit differs from `rounded(mode)` of the amount |
| Money for 30 currencies in 24 locales against Node, without amounts that end in a half and without the 15 currencies of the two tables | A text differs that is not in the list. Today 278 of 1,440 would |
| 100,000 calls from 1, 18 and 180 tasks | A task takes longer for a call than one alone |
| The size of a program without `intl`, on all three platforms | It grows. **Then `intl` is not put into the runtime** |
| The whole of Finch's tests with ICU4X in the runtime, with Miri for the new adapters | One fails |

## Plan

| Stage | Work | Must be true to go on |
| --- | --- | --- |
| **0. An adapter to measure** | ICU4X in the runtime in a worktree, with one call for a number. The sizes with and without `intl`, the time of a call and of the build, on three platforms | A program without `intl` does not grow. Ryan has seen the numbers and answered question 112 |
| **1. Locale and numbers** | `Locale` with `of`, `ofPosix`, `ofUser`, `standard`, `best`, `with(digits:)`. `number`, `percent`, `NumberStyle`. The guide chapter and the API page | The checks for locales and numbers |
| **2. Dates and times** | `date`, `time`, `dateTime`, `zoned`, their styles, `with(calendar:)` and `with(hours:)` | Stage 1 on all three platforms |
| **3. Money** | `money`, `MoneyStyle`. `Decimal` is a `Numeric` from stage 1 | Stage 1. A way to give ICU4X finished digits. The comparison with Node |

Each stage is complete alone. Stages 2 and 3 do not need each other. Stage 1 brings the whole dependency for what could be a small table, so it is worth its cost only if stage 2 follows.

## Unresolved questions

Answered for the first design:

- **78.** **ICU4X, or tables of our own?** **Answered** on 25 December 2026: ICU4X.
- **85.** **Is the module called `intl`?** **Answered** on 25 December 2026: yes.
- **88.** **Money in this pass, although ICU4X calls that part experimental and passes 89.9% of Unicode's cases?** **Answered** on 25 December 2026: yes, as the last stage, and only if the amounts of the 30 most used currencies in 20 locales agree with Node. The review found that they do not today, and that Node rounds otherwise than Finch. The check under *Verification* is the stricter form of this answer.
- **89.** **Options as style values, and not as labelled arguments?** **Answered** on 25 December 2026: yes.
- **90.** **Does `money` refuse a `Float64`?** **Answered** on 25 December 2026, through [questions 92 to 97](0040-decimal-and-money.md#unresolved-questions): yes. `money` takes a `money.Money`, whose amount is a `Decimal`.
- **91.** **Do dates follow the calendar of the locale, so that `th` writes 2569?** **Answered** on 25 December 2026: yes. `with(calendar: .gregorian)` turns it off.

New after the review. **All eight answered** by Ryan on 26 December 2026:

- **105.** **Does Finch decide the digits and the rounding of money, with `.ofCurrency` as ISO 4217 has them, so that forint show two decimals unless the style says otherwise?** **Answered:** yes. The page agrees with `minorUnits()`, and `.exactly(0)` writes `1 235 Ft`.
- **106.** **Does money stay rounded half to even when it is shown, with `MoneyStyle(rounding:)` for the laws that round a half up?** **Answered:** yes, the same rule as `Money.rounded()`.
- **107.** **Does the default keep showing a `Float64` as it is, `0,30000000000000004`, and not three digits as JavaScript does?** **Answered:** yes. The guide says to name the digits of a number that was calculated.
- **108.** **Do `ofUser` and `best` give `nil` when there is nothing to choose, so that the program writes its own `?? standard()`?** **Answered:** no, against the recommendation. They fall back: `ofUser` to `standard()`, and `best` to the first offered locale, which is this text's reading of the answer for a server. `wishes` stays out.
- **109.** **Does `ofUser` take the language from `LANG` and the region from the first of `LC_TIME`, `LC_NUMERIC` and `LC_MONETARY`?** **Answered:** yes.
- **110.** **A method `zoned` that writes the offset, `15:04 GMT+1`, in stage 2?** **Answered:** yes.
- **111.** **One call that builds its formatter each time, 0.1 to 3 µs, and no kept formatter in this pass?** **Answered:** yes for now, with ICU4X's feature `sync` turned on so that a kept one can follow. Decide again with the numbers of stage 0, measured in Finch.
- **112.** **All of `intl` in the standard library, and not in a package, when it brings 54 new crates and about 30 MB to the archive of the runtime?** **Answered:** decide after stage 0. In the library if a program without `intl` does not grow on all three platforms. Otherwise a package.

## Future possibilities

- A kept formatter for large tables, and the parts of a text (which characters are the currency sign) for an interface that styles them.
- `.long` in place of `intl.DateStyle(length: .long)`. Today the short form finds only cases of an enum, and not a constant of a struct (`E0352`).
- The rest of RFC 0035: sorting, plurals, direction and translated texts. Its generated functions would call exactly these methods.
- Compact numbers, units and relative times, when ICU4X calls them stable. A range of dates, a month by itself, and a year of four digits in the short form.
- Steps of cash, such as 0.05 francs. They belong to `Money`, as a rounding to a multiple.
- The separators of a locale, for a form that reads what a person typed. A text with only ordinary spaces, for an SMS.
- The version of the data, for the key of a cache and for a test that keeps old output.

## What was checked

- **Run by the author, the installed Finch** (`main` at `a480bbb0`), macOS 27.2.1 arm64, Apple M5 Max: the program under *Motivation*. A skeleton of the first API without ICU4X, which only swaps the `.` for a `,`: a generic `number`, a method `money` that takes a `money.Money`, styles with defaults, a style as a constant of a module. A `Float64` as an amount gave the `E0371` shown above. `Money.rounded()` of a whole amount of 28 digits stopped the program at `stdlib/decimal/arithmetic.finch:238`. Node 26.12.0 with ICU 78.3 and Unicode's data 48: `1235 Ft` for 1234.50 forint, `￥3` for 2.5 yen, `€ 1.234.567,50` for `de-AT`, `1 234 568 JPY` for `fr`, `BTC 0.00`, `0,3` for `0.1 + 0.2` in `de`, and `١٢٫٥٪` for `ar-EG`.
- **Run by the author earlier, ICU4X 2.4.0 with `icu_experimental` 0.7.0** from Rust 1.95.0: the table, the sizes, `tlh`, `ABC`, the rounding of yen and the tags with `-u-`.
- **Run by four review agents on 25 December 2026, and not a second time,** on the same machine while it was busy: everything else with a number in this text. A skeleton of the API in Finch, with the stops of the program and the errors `E0398`, `E0368`, `E0264`, `E0251` and `E0405`. The table and the sizes again, with the same result. The two tables of digits, compared for the 165 codes of `stdlib/money/currency.finch`. The comparison with Node for money and percent. The times of a call. The counts of crates and the time of a build. The seven old codes, `und`, the unknown keys and `iter_ids`. Every link, and the three lines of JavaScript, Swift and Go.
- **Read:** the source of `icu_experimental` for the currency and percent formatters and its statement about versions. Finch's `datetime`, `bignum`, `decimal`, `money` and `fmt`. Unicode's `supplementalData.xml` for the digits of currencies. The RFCs of `wisp` on languages.
- **Not tried:** ICU4X inside Finch's runtime, the size of a Finch program with and without `intl`, Linux, x64, the two ways out for money, the offset of a zone in ICU4X, where the texts for not a number come from, `ofUser`, `ofPosix` and `best`, which are designs on paper, and any timing in Finch.
- **From memory, of a review agent:** that GNOME and Ubuntu set `LC_TIME` and `LC_NUMERIC` for "formats", what macOS keeps outside the environment, and that the offset needs only a pattern.

## References

The linked pages. The four reviews are in the session that wrote this, and their programs were in its scratch folder. [RFC 0035](0035-localization.md) has the research for texts.
