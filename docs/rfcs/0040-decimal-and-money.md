# RFC 0040: Exact decimals of a fixed size, and money that knows its currency

**Status:** Implemented, except format codes, the money of a reader and database columns. Stages 1 and 2 are on `main` since 25 December 2026, checked on macOS arm64 and Linux arm64 and not on Linux x64: `Decimal` in the module `decimal`, used with `import decimal`, and the module `money`. Stage 3 is now only the format codes `{x:.2f}` and `{x:,}`, and is not started: Ryan took the literals out on 25 December 2026, see [question 104](#unresolved-questions). Stage 4 waits for [the formats of the reader](0039-locale-formats.md), which is paused. Nobody works on either. The guide chapter is [Decimals and money](../../guide/src/stdlib/decimal-and-money.md), and [What was built](#what-was-built) lists where the build differs from this text. Accepted by Ryan on 25 December 2026, all four stages. The `+`, `-` and `*` come from [the RFC on operators](0041-operators-for-library-types.md). *Today* in the text below describes Finch before this work (`main` at `2b3af194`), and code marked `ignore` shows the proposal as it was written, without the import. Ryan asked for this RFC while deciding how [money is written for a reader](0039-locale-formats.md).

## Summary

Finch has two ways to hold a price, and both are wrong for a shop. A `Float64` cannot hold `0.1`. A `bignum.BigDecimal` is exact, but each addition takes about 300 ns and memory from the heap. This proposes two things:

1. **`Decimal`**, an exact decimal number in 16 bytes: up to 28 digits, of which up to 28 after the point. `+`, `-`, `*` and the comparisons work on it as on an `Int`.
2. **`money.Money`**, a type of the library: an amount with its currency. Adding euros to dollars stops the program, as an overflow of an `Int` does, and a bill can be divided without losing a cent.

```finch,ignore
import money

let price = money.Money(Decimal.parse("19.99")?, money.Currency.eur)
let tax = price.scaled(by: Decimal.parse("0.0725")?).rounded() // 1.45 EUR
let total = price + tax                                        // 21.44 EUR
let shares = total.split(into: 3)                              // 7.15, 7.15, 7.14 EUR
```

An integer of cents, as Stripe and Square send it, is a conversion at the border and not the way to keep an amount.

## Motivation

```finch
import bignum

func main() {
    print(f"{0.1 + 0.2}")                          // 0.30000000000000004
    print(f"{0.1 + 0.2 == 0.3}")                   // false
    var total = 0.0
    var i = 0
    while i < 10 {
        total = total + 0.10
        i = i + 1
    }
    print(f"{total} {total == 1.0}")               // 0.9999999999999999 false
    print(f"{1.005 * 100.0} {1.005:.2f}")          // 100.49999999999999 1.00

    let cents = 1000
    let share = cents / 3
    print(f"{share} {share * 3}")                  // 333 999

    let price = bignum.BigDecimal.parse("19.99").ok()!
    let rate = bignum.BigDecimal.parse("0.0725").ok()!
    let tax = price.mul(rate).round(scale: 2, mode: .halfEven)
    print(f"{tax} {price.add(tax)}")               // 1.45 21.44
}
```

Three ways, and each has a fault:

- **`Float64`.** Ten times ten cents is not one euro, and `1.005` rounds down. Nothing warns.
- **An `Int` of cents.** Exact and fast. But a cent is lost when ten euros are divided by three, a tax rate has no place in it, and the number alone does not say whether `3000` is 30 euros or 3,000 yen.
- **`BigDecimal`.** Right, as the last line shows. It is slow for a table of prices, and it does not know a currency either.

| Two million additions of 19.99 | Time | For each |
| --- | ---: | ---: |
| `bignum.BigDecimal` | 0.61 s | about 300 ns |

Who meets this: every program with a price, a balance or an invoice, and every program that reads a `NUMERIC` column. They meet it on the first day, and the wrong choice is the shortest one to write.

## Guide-level explanation

### A decimal number

```finch,ignore
let price = Decimal.parse("19.99")?          // exact
let three = Decimal(3)                       // from an Int, always exact
let sum = price * three                      // 59.97
print(f"{sum} {sum > price} {Decimal.parse("1.20")? == Decimal.parse("1.2")?}")
// 59.97 true true
```

A `Decimal` is a value like an `Int`. It comes with `import decimal`. It is copied, it can be a key of a dictionary, and any task can have one. **`+`, `-` and `*` are those of an `Int`:** exact, and if a result needs more than 28 digits, the program stops, as it does when an `Int` overflows. `checkedAdd`, `checkedSubtract` and `checkedMultiply` return `nil` instead. Both sides must be a `Decimal`. Finch does not mix kinds of numbers, so three times a price is `price * Decimal(3)`.

**Dividing and rounding always say how,** so there is no `/`:

```finch,ignore
let third = Decimal(10).div(by: Decimal(3), scale: 4, rounding: .halfEven)     // 3.3333
let tax = (price * Decimal.parse("0.0725")?).round(scale: 2, mode: .halfEven)  // 1.45
```

The rounding modes are those of `bignum.BigDecimal`.

**Reject** `/` and a mixed sum. The first is `E0356` today, "this operator is not defined", and should then say to use `div(by:scale:rounding:)`. The second is the ordinary error for two kinds of numbers. The texts are not written yet.

```finch,ignore
let half = price / Decimal(2)       // no: how many places, and rounded how?
let more = price + 1                // no: write price + Decimal(1)
```

**Reject** a `Float64` where a `Decimal` is wanted. There is no silent way from one to the other:

```finch,ignore
let price: Decimal = someFloat                 // the ordinary error for a wrong type
let price = Decimal.nearest(to: someFloat, scale: 2)   // says what happens, and is nil for NaN
```

### Money

```finch,ignore
import money

let eur = money.Currency.eur
let price = money.Money(Decimal.parse("19.99")?, eur)
let cart = price + money.Money(Decimal.parse("5.00")?, eur)         // 24.99 EUR
```

**Money follows the rules of `Int` too.** `+` gives the sum or stops the program, and `checkedAdd` gives `nil` instead. Two currencies are treated like an overflow:

```finch,ignore
let dollars = money.Money(Decimal(5), money.Currency.usd)
price.checkedAdd(dollars)           // nil
price + dollars                     // stops: cannot add USD to EUR
```

Use `checkedAdd` where the currency comes from outside, such as the rows of a database. The text of the trap is not written yet.

**An amount keeps all its digits until you round it.** `price.scaled(by: rate)` for `19.99` and `0.0725` is `1.449275`, and `rounded()` makes `1.45` of it, because the euro has two digits. The yen has none, and the Kuwaiti dinar three.

**Dividing a bill loses nothing:**

```finch,ignore
let bill = money.Money(Decimal(100), eur)
bill.split(into: 3)                 // 33.34, 33.33, 33.33
bill.allocate([70, 20, 10])         // 70.00, 20.00, 10.00
money.Money(Decimal.parse("0.05")?, eur).allocate([70, 30])     // 0.04, 0.01
```

The shares always add up to the whole. What is left over goes to the first shares, one smallest unit each.

**At the border to Stripe or Square** an amount is an integer of the smallest unit:

```finch,ignore
let charge = price.minorUnits()?                         // 1999
let paid = money.Money.of(minor: 1999, eur)              // 19.99 EUR
money.Money.of(minor: 3000, money.Currency.jpy)          // 3000 JPY, and not 30
```

`minorUnits` is an error if the amount has more digits than the currency, so nothing is rounded without a word. Round first.

## Reference-level explanation

### `Decimal`

```finch,ignore
pub struct Decimal: Equatable, Comparable, Hashable, Additive, Signed, Multiplicative,
                    Debug, Display, Default, Encode, Decode { /* 96 bits of digits, a sign, a scale of 0 to 28, hidden */ }

impl Decimal {
    pub init(_ whole: Int)
    pub static func parse(_ text: String) -> Result<Decimal, DecimalError>   // "19.99", "-0.5", no exponent
    pub static func of(units: Int, scale: Int) -> Decimal                     // 1999 and 2 is 19.99. Traps unless 0...28
    pub static func nearest(to value: Float64, scale: Int) -> Decimal?
    pub static func fromBig(_ value: bignum.BigDecimal) -> Decimal?

    // a + b, a - b, a * b, -a: exact, and trap if the result does not fit, like those of Int
    // ==, !=, <, <=, >, >=: by value
    pub func checkedAdd(_ other: Decimal) -> Decimal?
    pub func checkedSubtract(_ other: Decimal) -> Decimal?
    pub func checkedMultiply(_ other: Decimal) -> Decimal?
    pub func mul(_ other: Decimal, scale: Int, rounding: bignum.RoundingMode) -> Decimal   // a product, rounded
    pub func div(by other: Decimal, scale: Int, rounding: bignum.RoundingMode) -> Decimal       // traps for zero, like `/` of Int
    pub func checkedDiv(by other: Decimal, scale: Int, rounding: bignum.RoundingMode) -> Decimal?
    pub func round(scale: Int, mode: bignum.RoundingMode) -> Decimal
    pub func abs() -> Decimal
    pub func isZero() -> Bool
    pub func scaleValue() -> Int
    pub func toInt(rounding: bignum.RoundingMode) -> Int?
    pub func toFloat() -> Float64
    pub func toBig() -> bignum.BigDecimal
}
```

- **Size.** 96 bits hold every whole number of 28 digits. With a sign and a scale this is 16 bytes, the layout of .NET's `decimal` and of Rust's `rust_decimal`.
- **Equal means equal in value.** `1.20 == 1.2`, they hash alike, and `<` orders by value. This is the rule of `BigDecimal`. A `Decimal` still remembers its scale for printing, so `1.20` prints as `1.20`.
- **The operators** come from the traits `Additive`, `Signed` and `Multiplicative` of [the RFC on operators](0041-operators-for-library-types.md). `a + b` is `a.adding(b)`. There is no `Divisible`, because a division needs a scale and a rounding. `Decimal` replaces `bignum.NumericRing` by these traits too.
- **Written in Finch.** No Rust and no unsafe code. The digits are three parts of 32 bits each in `UInt64` fields, so that a product of two parts fits.
- **Nothing is lost in silence.** .NET rounds a product that has more than 28 places. Here `*` traps, and `mul(_:scale:rounding:)` is the form that rounds, with a product of 192 bits inside.
- **Text.** `Display` writes plain digits with `.` and never an exponent. It is the form for files, logs and protocols, and it is the same on every machine.
- **For a reader.** Some languages write `19,99`. That is the work of [`intl`](0039-locale-formats.md): `Decimal` is one of the numbers that `locale.number` takes, so `de.number(price)` is `19,99`, and `locale.money` takes a `Money`. `Decimal` itself never looks at a locale.
- **JSON.** A `Decimal` is written as a text, `"19.99"`, always with `.`, as Shopify, PayPal and Open Banking do. A JSON number goes through a `Float64` in many programs. Whether Finch's decoder can hand over the digits of a JSON number unchanged was not checked. If it can, a number is accepted too.

### `money`

```finch,ignore
pub enum MoneyError: Equatable, Debug, Display {
    case unknownCurrency(String)
    case tooPrecise(Money)              // minorUnits of 1.449275 EUR
    case tooLarge(Money)
}

pub struct Currency: Equatable, Hashable, Debug, Display, Encode, Decode { /* the code, hidden */ }
impl Currency {
    pub static func of(_ code: String) -> Result<Currency, MoneyError>              // ISO 4217, "EUR"
    pub static func other(code: String, digits: Int) -> Result<Currency, MoneyError>  // points, tokens, tests
    pub static let eur: Currency                                                    // and usd, gbp, jpy, chf, cny
    pub func code() -> String
    pub func digits() -> Int                                                        // 2, and 0 for JPY
}

pub struct Money: Equatable, Hashable, Debug, Display, Encode, Decode {
    pub let amount: Decimal
    pub let currency: Currency
}
impl Money {
    pub init(_ amount: Decimal, _ currency: Currency)
    pub static func of(minor units: Int, _ currency: Currency) -> Money
    pub func minorUnits() -> Result<Int, MoneyError>

    // impl Additive and Signed: a + b, a - b, -a
    pub func adding(_ other: Money) -> Money              // traps for two currencies and when it does not fit
    pub func subtracting(_ other: Money) -> Money
    pub func checkedAdd(_ other: Money) -> Money?         // nil for both
    pub func checkedSubtract(_ other: Money) -> Money?
    pub func scaled(by factor: Decimal) -> Money          // exact
    pub func negated() -> Money
    pub func rounded(_ mode: bignum.RoundingMode = .halfEven) -> Money              // to the digits of the currency
    pub func split(into parts: Int) -> [Money]
    pub func allocate(_ ratios: [Int]) -> [Money]
    pub func converted(to currency: Currency, rate: Decimal, rounding: bignum.RoundingMode) -> Money
}
```

- **The operators of `Money`** are `+`, `-` and unary `-`, through `Additive` and `Signed`. A price times a rate has two types, so it is `scaled(by:)`.
- **No order between currencies.** `Money` is not `Comparable`. Is one euro more than one dollar? Compare `a.amount < b.amount` after you know that the currencies agree.
- **No rounding by itself.** Only `rounded`, `split`, `allocate`, `converted` and `minorUnits` look at the digits of the currency. Java's Moneta has a type that rounds after each step and [warns](https://raw.githubusercontent.com/JavaMoney/jsr354-ri/master/moneta-core/src/main/asciidoc/userguide.adoc) that it "may produce unwanted side effects".
- **No rate from somewhere.** `converted` takes the rate as an argument. There is no table of rates and no default bank.
- **The digits of a currency** come from ISO 4217, in a table inside Finch that changes only with a new Finch. The lists do not agree everywhere. For the Icelandic krona ISO says none, and [Stripe](https://docs.stripe.com/currencies) and [Adyen](https://docs.adyen.com/development-resources/currency-codes) still send two. So `of(minor:)` and `minorUnits` also have a form with `digits:` for the border to such a service. **An amount that is kept as a `Decimal` stays right when a list changes. A kept integer of cents does not.**
- **Text and JSON.** `Display` writes `19.99 EUR`. JSON is `{"amount": "19.99", "currency": "EUR"}`.
- **`split` and `allocate`** trap for no parts, for a negative ratio and when all ratios are zero. These are mistakes of the program and not data.

### For the whole machine

- **Parallel use.** Both are immutable values and `Send`. Nothing is shared, so nothing waits and no task meets another.
- **Tasks that move.** No state of a thread.
- **Memory.** 16 bytes for a `Decimal`, and a `Money` beside it holds a code of three letters. Only `split`, `allocate` and the texts allocate, by the size of their result.
- **The short call is the good one.** `+` is exact or stops. The call that can lose digits has `rounding:` in its name. One and many workers behave alike.

### What it costs

Apple M5 Max, macOS 27.2.1, the installed Finch, release builds, three runs each:

| Addition | Calls | Time | For each | Memory |
| --- | ---: | ---: | ---: | ---: |
| `bignum.BigDecimal` | 2 million | 0.61 to 0.70 s | about 300 ns | 7.2 MB |
| Prototype, 64 bits of digits | 200 million | 1.11 to 1.19 s | 5.6 ns | 7.1 MB |
| Prototype, 96 bits of digits with carry | 200 million | 1.47 to 1.54 s | 7.3 ns | 7.0 MB |

The prototypes are structs written in Finch. They add two numbers of the same scale and sign, and check the overflow. They do not bring two scales together, and they do not multiply or divide. Those will cost more, and were not measured.

## Drawbacks

- A third kind of number beside `Float64` and `BigDecimal`, and people have to choose.
- **The signs wait for another RFC.** If it is turned down, sums are `a.adding(b)`.
- **`price * rate` is not possible** for a `Money` and a `Decimal`, while `price + tax` is.
- **No `19.99` until stage 3.** A literal with a point is a `Float64`, so a constant is `Decimal.of(units: 1999, scale: 2)` or `Decimal.parse` until then.
- **No `/`.** People will look for it.
- **Two currencies stop a program.** A server that adds the rows of a database with `+` goes down for one wrong row. It has to use `checkedAdd` there, and nothing but its documentation says so.
- 28 digits are not endless. A token with 18 places leaves 10 digits before the point. `BigDecimal` remains for that.
- The table of currencies is data that ages. A new currency needs a new Finch, or `Currency.other`.

## Rationale and alternatives

- **Do nothing.** People take `Float64`, because it is there and has `+`. The program under *Motivation* is the result.
- **An `Int` of the smallest unit and nothing else,** as Stripe and Square send it. Fastest, and one register. But every service that began so had to add something: Stripe [a decimal text of 12 places](https://docs.stripe.com/api/prices/object) for prices below a cent, `dinero.js` [a scale](https://www.dinerojs.com/docs/core-concepts/scale) because "a screw costs $0.035", and Ruby's `money` an endless precision. And the meaning of the integer hangs on a table that the services do not agree on.
- **64 bits of digits,** 18 digits, as Go's [`govalues/decimal`](https://github.com/govalues/decimal). Simpler, and 5.6 against 7.3 ns. But an amount of 12 digits times a rate of 10 places does not fit, and one euro in a token of 18 places is the whole range.
- **128 bits,** as IEEE's decimal128. 34 digits that money does not use, one value can be written in several ways, and it is larger than 16 bytes with its scale.
- **`BigDecimal` only,** as Java and Python. Right, and slow: memory from the heap for every sum. It stays for what does not fit.
- **Wrap Rust's `rust_decimal`.** Proven. But each sum would cross into Rust, and the type is small enough to write and test in Finch, against `BigDecimal`.
- **Methods and no operators.** No change in the compiler. But a sum of prices is the most common line of such a program, and Ryan expected `+`.
- **`Decimal` as a number of the language,** or a struct that the compiler knows by name. Ryan considered the first and then chose operators for the library: `time.Duration` and `BigInt` have the same need.
- **Operators for every type,** through traits such as `Add`. It would give `Duration` and `BigDecimal` theirs too. It is a change of the language with its own questions, so it is not hidden in this proposal.
- **A `/` that rounds to 28 places,** as .NET has. Then `Decimal(1) / Decimal(3) * Decimal(3)` is not one, and nobody chose the rounding.
- **Adding money with a `Result`,** as Rust's `rusty_money` and Go's `go-money` have it. It forces every caller to think of two currencies. But a program with one currency would write `?` after every sum, and `Int` does not ask that for its overflow either. Ryan chose the rules of `Int`.
- **Money that converts by itself,** as Ruby's `money` does by default. It needs a rate from somewhere, which is hidden state.
- **A package instead of the library.** Possible. But a database driver, `intl` and a payment package must agree on the type, as with a locale.

## Prior art

Read on 25 December 2026 through a research agent, which opened the linked pages. Its links were not opened a second time.

| System | What it does | What it teaches |
| --- | --- | --- |
| **Stripe, Square, Adyen** | [An integer of the smallest unit](https://docs.stripe.com/currencies) and a code. [Square](https://developer.squareup.com/docs/build-basics/common-data-types/working-with-monetary-amounts): JPY `100` is ¥100. Stripe keeps the krona at two digits "for backward compatibility" | Right for a wire. The table of digits is the weak point, so the conversion gets a `digits:` |
| **PayPal, Shopify, Open Banking** | A decimal text and a code. Shopify: ["serialized as a string"](https://shopify.dev/docs/api/admin-graphql/latest/scalars/Decimal) | JSON as a text |
| **.NET, `decimal`** | [96 bits and a scale of 0 to 28](https://learn.microsoft.com/en-us/dotnet/api/system.decimal), "appropriate for financial calculations". Keeps zeros at the end, and rounds a product that is too long | The layout. Not the silent rounding |
| **Rust, `rust_decimal` and `rusty_money`** | [The same layout](https://docs.rs/rust_decimal/latest/rust_decimal/). `rusty_money`: ["all arithmetic operations return `Result`"](https://raw.githubusercontent.com/varunsrin/rusty_money/master/README.md) for two currencies | Two currencies are never added. Finch reports it as `Int` reports an overflow |
| **Go** | None in the standard library. A decimal was [declined in 2016](https://github.com/golang/go/issues/12127), and [the other request](https://github.com/golang/go/issues/19787) is open since 2017. The most used package says of itself that it ["is less performant"](https://raw.githubusercontent.com/shopspring/decimal/master/README.md) | Without one in the library, every project chooses again |
| **Swift, `Decimal`** | A literal [goes through a `Double`](https://forums.swift.org/t/how-to-initialize-decimal/53630): `3.133` becomes `3.132999999999999488` | A literal must be read from its digits, or not exist |
| **Java** | `BigDecimal`: [`equals` wants the same scale](https://docs.oracle.com/en/java/javase/21/docs/api/java.base/java/math/BigDecimal.html), and `new BigDecimal(0.1)` is not 0.1. Moneta has an exact `Money` and a `FastMoney` in a `long` with five places, which rounds what does not fit | Equal in value. No way in for a float. One type and not two |
| **JavaScript** | The [proposal for a decimal](https://github.com/tc39/proposal-decimal) is at stage 1, with 128 bits, equal in value and without operators | Others also begin without `+` |
| **PostgreSQL** | [`numeric`](https://www.postgresql.org/docs/current/datatype-numeric.html) is "especially recommended for storing monetary amounts". Its own `money` is [advised against](https://wiki.postgresql.org/wiki/Don%27t_Do_This): no part of a cent, and "it doesn't store a currency" | A column of `numeric` and a column for the code |
| **Fowler, [Money](https://martinfowler.com/eaaCatalog/money.html)** | "It's easy to lose pennies … because of rounding errors" | `allocate` and `split` |
| **Joda-Money, Shopify's gem, `ex_money`** | A decimal amount with its currency. Shopify: ["will not lose pennies during divisions"](https://raw.githubusercontent.com/Shopify/money/main/README.md) | The libraries made for money agree on this shape |

The same sum, a tax of 7.25% on 19.99, in two of them:

```csharp
decimal tax = Math.Round(19.99m * 0.0725m, 2, MidpointRounding.ToEven);   // C#, from memory
```

```rust
let tax = (dec!(19.99) * dec!(0.0725)).round_dp(2);                       // Rust with rust_decimal, from memory
```

Both have a literal that is read from its digits (`m`, `dec!`) and both have `*`. Finch has the `*` from the first stage and the literal from the third.

## Verification

- **Against `BigDecimal`.** For random pairs, `+`, `-`, `*`, `div`, `round` and the comparison give what `bignum.BigDecimal` gives, or trap exactly when the result needs more than 28 digits. Finch has the judge already.
- **Against others:** the tests of `rust_decimal`, the [General Decimal Arithmetic](https://speleotrove.com/decimal/dectest.html) cases as far as the rules agree (from memory that they are there), and the cases of Joda-Money and Ruby's `money` for `allocate`.
- Every tie of every rounding mode, for positive and negative numbers.
- With [the RFC on operators](0041-operators-for-library-types.md): `a + b` gives what `a.adding(b)` gives for `Decimal` and `Money`, and `price + 1` and `money * money` are refused at the operator.
- `split` and `allocate`: the shares add up to the whole, for random amounts, parts and currencies.
- `Money.of(minor:)` and `minorUnits` are inverses for every currency of ISO 4217.
- Text and JSON out and in again change nothing.
- An addition takes under 20 ns and a multiplication under 60 ns, with one task and with one for each core. **If the type cannot be this fast in Finch, the question of wrapping Rust comes back.**

## Plan

| Stage | Work | Must be true to go on |
| --- | --- | --- |
| **1. `Decimal`** | *Done.* The struct with `adding`, `subtracting`, `multiplied(by:)`, texts, `round`, `div`, the conversions, JSON. Written in Finch. The guide chapter and the API page. The signs come when [the RFC on operators](0041-operators-for-library-types.md) lands, before or after | It agrees with `BigDecimal`, and is as fast as said above |
| **2. `money`** | *Done.* `Currency` with the table of ISO 4217, `Money`, `split`, `allocate`, the smallest units, JSON | Stage 1 |
| **3. Format codes** | `{x:.2f}` and `{x:,}` for a `Decimal` in an f-string. Not started. How an f-string hands a code to a type of the library is not designed yet. The literals `let rate: Decimal = 0.0725` and `price * 3` are left out, see question 104 | Stage 1 |
| **4. Readers and databases** | Not started. [`locale.money(amount)`](0039-locale-formats.md) takes a `Money`, once that RFC is taken up again. `NUMERIC` columns of PostgreSQL, MySQL and SQLite as `Decimal` | Stage 2. How the drivers read `NUMERIC` today was not checked |

### What was built

Stages 1 and 2 are the modules `decimal` and `money`, written in Finch without Rust or unsafe code. The build differs from the text above in these points:

- **An explicit import.** `Decimal` is a type of the module `decimal`, and a file that uses it writes `import decimal`, as for every other module. `money` imports it for itself. Ryan decided this on 25 December 2026, after two other tries on the same day. First the compiler loaded the module for every source that had the word `Decimal`, so that no import was needed. He asked why `money` then had to import it, and why the type was special: "it either needs to be a type in the prelude like int float int8 int64 or an import we need explicitly", and then "we should put it in an explicit import and not prelude and not magically imported". The compiler now has no code for `Decimal`. Without the import it reports `E0213` and proposes `import decimal`.
- **Powers.** Ryan asked on 25 December 2026 for `pow(_:scale:rounding:)` and `checkedPow`. The power is calculated exactly and rounded once. The exponent is 0 to 35,000, because `bignum` rounds a number of at most a million places.
- **28 digits, not 96 bits.** The limit is 10^28. .NET and `rust_decimal` also take the 29-digit numbers below 2^96. One limit in digits is easier to say and to test.
- **Names.** The rounded product is `multiplied(by:scale:rounding:)`, not `mul`. New are `normalized()`, `isNegative()`, `negated()`, `zero()` and `one()`. `Decimal` also implements the smaller `bignum.NumericRing`.
- **A sum or a product drops zeros to fit.** If a result has more than 28 digits and ends in zeros after the point, zeros go, as few as possible. Any other digit is never dropped. A division, a rounded product, `round` and `nearest` have exactly the scale they name, or no result.
- **`Money` has an order.** Ryan asked on 25 December 2026 for `Comparable`, the sign tests and `abs`. `<` stops the program for two currencies, as `+` does, and `checkedCompare(to:)` returns `nil`. There is nothing for interest or other formulas of finance, as in Joda-Money, Money for PHP and Dinero.js.
- **Checked against Python.** `python3 -I scripts/test-decimal.py` answers 200,000 random cases with Finch and with Python's `decimal` and compares the texts: sums, products, order, rounding, division, powers, whole numbers, and for money rounding, shares and the smallest units. All agree.
- **JSON** takes a text only. A JSON number is refused.
- **Dividing, shares and the conversions** to a float and to `BigDecimal` go through `bignum` and allocate. `+`, `-`, `*`, the comparisons, `round` and `toInt` do not.
- **`money`** has two forms more for services that count a currency in another unit: `Money.of(minor:digits:_:)` and `minorUnits(digits:)`. A currency of `Currency.other` is not read from JSON, because JSON holds the code only.
- **The table of ISO 4217** is list one of 17 September 2026: 165 codes with a smallest unit. The 13 codes without one, such as gold, are left out.
- **Shares.** What is left over goes to the first shares. Money for PHP gives it to the share with the largest fraction, and Dinero.js to the first.

Measured on a MacBook Pro with an M5 Max under macOS, release build, 20 million rounds, three runs that agreed within 3 %:

| Operation | Time |
| --- | --- |
| `Decimal` `+`, same scale | 18 ns |
| `Decimal` `+`, two scales | about 130 ns |
| `Decimal` `*`, both below 2^32 | 17 ns |
| `Decimal` `<` | 12 ns |
| `Decimal.round` | 124 ns |
| `Money` `+` | 52 ns |
| `BigDecimal` `+` | 310 ns |

Not done: Linux x64, a product of large numbers in the timing, and the literals of stage 3.

## Unresolved questions

All were answered by Ryan on 25 December 2026.

- **92.** **96 bits and 28 digits, and not 64 bits and 18?** **Answered:** yes.
- **93.** **Is `Decimal` a type without an import, like `Int`, with `Money` and `Currency` in a module `money`?** **Answered:** yes. He then considered a number of the language, and chose: "keep decimal in the library and add standard overloads, heavily restricted". That is [the RFC on operators](0041-operators-for-library-types.md). **Changed on 25 December 2026:** `Decimal` needs `import decimal`, see [What was built](#what-was-built).
- **94.** **Is adding two currencies a `Result`, and not a trap?** **Answered:** no, "it should match int semantics", and then: "I kinda assumed we could use + on decimal, decimal+decimal". So `+`, `-` and `*` trap as those of `Int` do, with `checkedAdd`, `checkedSubtract` and `checkedMultiply` beside them. Our reading, and not his word: the same for `Money`, and `div` traps for zero and has `checkedDiv`.
- **95.** **Does a `Decimal` that does not fit stop the program, as an `Int` does, with `checkedAdd` beside it?** **Answered:** yes.
- **96.** **Later, a literal and operators for `Decimal` in the compiler?** **Answered:** yes. After his answer to 94 the operators moved to stage 1. The literal and the f-string codes are stage 3. **Changed on 25 December 2026** by question 104: the literal is left out.
- **97.** **JSON as a text, `"19.99"`?** **Answered:** yes, "with option for locale printing in the future (some languages use , for decimal points)". JSON keeps the `.`. The comma is written by `intl`, which takes a `Decimal` and a `Money`.

One question came up after the build:

- **104.** **`Decimal` is now a type of the library behind `import decimal`. Do the literals of stage 3 go?** **Answered** on 25 December 2026: "yeah leave the literals out and keep the format codes". The compiler then knows no type of the library by name. A program writes `Decimal.parse("0.0725")?`, `Decimal.of(units: 725, scale: 4)` and `price * Decimal(3)`.

With these, [question 90](0039-locale-formats.md#unresolved-questions) of the other RFC is answered too: `intl` writes a `Money`, and a `Float64` has no way in except `Decimal.nearest`.

## Future possibilities

- Cash rounding, for example to 0.05 francs, from Unicode's list.
- A general way for a library to check a literal while the program is built, which would give `Decimal` its literal without a special rule. Ryan named this gap on 25 December 2026.
- A wider decimal, if tokens with 18 places become common.

## What was checked

- **Run, the installed Finch** (`finchc` 0.1.0, runtime sources `d95e2484b3de1ca2`), macOS 27.2.1 arm64, Apple M5 Max: the program under *Motivation*, and the three timings. That `==` and `>` work for a struct with `Equatable` and `Comparable`, and that `+` is refused with `E0356` for `time.Duration` and for `BigDecimal`.
- **Read:** `stdlib/bignum`, for the names, the rounding modes and the JSON form of `BigDecimal`. For the operators, see [the RFC on operators](0041-operators-for-library-types.md).
- **Read through an agent:** everything under *Prior art* and *Rationale*.
- **Not tried:** a `Decimal` with two scales, multiplication, division, the JSON decoder with numbers, the database drivers, `rust_decimal` beside it, Linux and x64.
- **From memory:** the two lines of C# and Rust, and the General Decimal Arithmetic cases.

## References

The linked pages, and [Numbers, dates and money in the format of the reader](0039-locale-formats.md).
