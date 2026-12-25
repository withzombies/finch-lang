# RFC — Exact decimals of a fixed size, and money that knows its currency

**Status** — Accepted by Ryan on 25 December 2026, all four stages, not implemented. His answers are under [Unresolved questions](#unresolved-questions). Two of them changed the text: money follows the rules of `Int`, and a `Decimal` can be written for a reader. *Today* describes the installed Finch on 25 December 2026 (`main` at `2b3af194`). Code marked `ignore` shows the proposal and does not compile. Two small prototypes were timed, see [What was checked](#what-was-checked). Ryan asked for this RFC on 25 December 2026, while deciding how [money is written for a reader](locale-formats.md).

## Summary

Finch has two ways to hold a price, and both are wrong for a shop. A `Float64` cannot hold `0.1`. A `bignum.BigDecimal` is exact, but each addition takes about 300 ns and memory from the heap. This proposes two things:

1. **`Decimal`**, an exact decimal number in 16 bytes: up to 28 digits, of which up to 28 after the point. It needs no memory from the heap. An addition took 7 ns in a prototype.
2. **`money.Money`**, an amount with its currency. Adding euros to dollars stops the program, as an overflow of an `Int` does, and a bill can be divided without losing a cent.

```finch,ignore
import money

let price = money.Money(Decimal.parse("19.99")?, money.Currency.eur)
let tax = price.mul(Decimal.parse("0.0725")?).rounded()        // 1.45 EUR
let total = price.add(tax)                                     // 21.44 EUR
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
let sum = price.mul(three)                   // 59.97
print(f"{sum} {sum > price} {Decimal.parse("1.20")? == Decimal.parse("1.2")?}")
// 59.97 true true
```

A `Decimal` is a value like an `Int`. It is copied, it can be a key of a dictionary, and any task can have one. Adding, subtracting and multiplying are exact. If a result needs more than 28 digits, the program stops, as it does when an `Int` overflows. `checkedAdd` and its relatives return `nil` instead.

**Dividing and rounding always say how:**

```finch,ignore
let third = Decimal(10).div(by: Decimal(3), scale: 4, rounding: .halfEven)     // 3.3333
let tax = price.mul(Decimal.parse("0.0725")?).round(scale: 2, mode: .halfEven) // 1.45
```

The names and the rounding modes are those of `bignum.BigDecimal`, so moving between the two changes a type and nothing else.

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
let cart = price.add(money.Money(Decimal.parse("5.00")?, eur))      // 24.99 EUR
```

**Money follows the rules of `Int`.** `add` gives the sum or stops the program, and `checkedAdd` gives `nil` instead. Two currencies are treated like an overflow:

```finch,ignore
let dollars = money.Money(Decimal(5), money.Currency.usd)
price.checkedAdd(dollars)           // nil
price.add(dollars)                  // stops: cannot add USD to EUR
```

Use `checkedAdd` where the currency comes from outside, such as the rows of a database. The text of the trap is not written yet.

**An amount keeps all its digits until you round it.** `19.99` times `0.0725` is `1.449275`, and `rounded()` makes `1.45` of it, because the euro has two digits. The yen has none, and the Kuwaiti dinar three.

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
pub struct Decimal: Equatable, Comparable, Hashable, Debug, Display, Default, Encode, Decode { /* 96 bits of digits, a sign, a scale of 0 to 28 */ }

impl Decimal {
    pub init(_ whole: Int)
    pub static func parse(_ text: String) -> Result<Decimal, DecimalError>   // "19.99", "-0.5", no exponent
    pub static func of(units: Int, scale: Int) -> Decimal                     // 1999 and 2 is 19.99. Traps unless 0...28
    pub static func nearest(to value: Float64, scale: Int) -> Decimal?
    pub static func fromBig(_ value: bignum.BigDecimal) -> Decimal?

    pub func add(_ other: Decimal) -> Decimal            // traps if it does not fit, like `+` of Int
    pub func sub(_ other: Decimal) -> Decimal
    pub func mul(_ other: Decimal) -> Decimal            // exact: the scales add up
    pub func checkedAdd(_ other: Decimal) -> Decimal?    // and checkedSub, checkedMul
    pub func mul(_ other: Decimal, scale: Int, rounding: bignum.RoundingMode) -> Decimal
    pub func div(by other: Decimal, scale: Int, rounding: bignum.RoundingMode) -> Decimal       // traps for zero, like `/` of Int
    pub func checkedDiv(by other: Decimal, scale: Int, rounding: bignum.RoundingMode) -> Decimal?
    pub func round(scale: Int, mode: bignum.RoundingMode) -> Decimal
    pub func negated() -> Decimal
    pub func abs() -> Decimal
    pub func isZero() -> Bool
    pub func scaleValue() -> Int
    pub func toInt(rounding: bignum.RoundingMode) -> Int?
    pub func toFloat() -> Float64
    pub func toBig() -> bignum.BigDecimal
}
```

- **Size.** 96 bits hold every whole number of 28 digits. With a sign and a scale this is 16 bytes, the layout of .NET's `decimal` and of Rust's `rust_decimal`. How Finch lays out the fields of a struct was not checked.
- **Equal means equal in value.** `1.20 == 1.2`, they hash alike, and `<` orders by value. This is the rule of `BigDecimal`. A `Decimal` still remembers its scale for printing, so `1.20` prints as `1.20`.
- **Nothing is lost in silence.** .NET rounds a product that has more than 28 places. Here `mul` traps, and `mul(_:scale:rounding:)` is the form that rounds, with a product of 192 bits inside.
- **Text.** `Display` writes plain digits with `.` and never an exponent. It is the form for files, logs and protocols, and it is the same on every machine.
- **For a reader.** Some languages write `19,99`. That is the work of [`intl`](locale-formats.md): `Decimal` is one of the numbers that `locale.number` takes, so `de.number(price)` is `19,99`, and `locale.money` takes a `Money`. `Decimal` itself never looks at a locale.
- **JSON.** A `Decimal` is written as a text, `"19.99"`, always with `.`, as Shopify, PayPal and Open Banking do. A JSON number goes through a `Float64` in many programs. Whether Finch's decoder can hand over the digits of a JSON number unchanged was not checked. If it can, a number is accepted too.
- **Written in Finch.** No Rust and no unsafe code. The digits are three parts of 32 bits each in `UInt64` fields, so that a product of two parts fits.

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

    pub func add(_ other: Money) -> Money                 // traps for two currencies and when it does not fit
    pub func sub(_ other: Money) -> Money
    pub func checkedAdd(_ other: Money) -> Money?         // nil for both
    pub func checkedSub(_ other: Money) -> Money?
    pub func mul(_ factor: Decimal) -> Money
    pub func negated() -> Money
    pub func rounded(_ mode: bignum.RoundingMode = .halfEven) -> Money              // to the digits of the currency
    pub func split(into parts: Int) -> [Money]
    pub func allocate(_ ratios: [Int]) -> [Money]
    pub func converted(to currency: Currency, rate: Decimal, rounding: bignum.RoundingMode) -> Money
}
```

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
- **The short call is the good one.** `add` is exact or stops. The call that can lose digits has `rounding:` in its name. One and many workers behave alike.

### What it costs

Apple M5 Max, macOS 27.2.1, the installed Finch, release builds, three runs each:

| Addition | Calls | Time | For each | Memory |
| --- | ---: | ---: | ---: | ---: |
| `bignum.BigDecimal` | 2 million | 0.61 to 0.70 s | about 300 ns | 7.2 MB |
| Prototype, 64 bits of digits | 200 million | 1.11 to 1.19 s | 5.6 ns | 7.1 MB |
| Prototype, 96 bits of digits with carry | 200 million | 1.47 to 1.54 s | 7.3 ns | 7.0 MB |

The prototypes add two numbers of the same scale and sign, and check the overflow. They do not bring two scales together, and they do not multiply or divide. Those will cost more, and were not measured.

## Drawbacks

- A third kind of number beside `Float64` and `BigDecimal`, and people have to choose.
- **No `+` and no `19.99` until stage 4.** Finch has no operators for a type of the library, and a literal with a point is a `Float64`. So a sum is `a.add(b)` and a constant is `Decimal.of(units: 1999, scale: 2)` until the compiler knows the type.
- **Two currencies stop a program.** A server that adds the rows of a database with `add` goes down for one wrong row. It has to use `checkedAdd` there, and nothing but its documentation says so.
- 28 digits are not endless. A token with 18 places leaves 10 digits before the point. `BigDecimal` remains for that.
- The table of currencies is data that ages. A new currency needs a new Finch, or `Currency.other`.

## Rationale and alternatives

- **Do nothing.** People take `Float64`, because it is there and has `+`. The program under *Motivation* is the result.
- **An `Int` of the smallest unit and nothing else,** as Stripe and Square send it. Fastest, and one register. But every service that began so had to add something: Stripe [a decimal text of 12 places](https://docs.stripe.com/api/prices/object) for prices below a cent, `dinero.js` [a scale](https://www.dinerojs.com/docs/core-concepts/scale) because "a screw costs $0.035", and Ruby's `money` an endless precision. And the meaning of the integer hangs on a table that the services do not agree on.
- **64 bits of digits,** 18 digits, as Go's [`govalues/decimal`](https://github.com/govalues/decimal). Simpler, and 5.6 against 7.3 ns. But an amount of 12 digits times a rate of 10 places does not fit, and one euro in a token of 18 places is the whole range.
- **128 bits,** as IEEE's decimal128. 34 digits that money does not use, one value can be written in several ways, and it is larger than 16 bytes with its scale.
- **`BigDecimal` only,** as Java and Python. Right, and slow: memory from the heap for every sum. It stays for what does not fit.
- **Wrap Rust's `rust_decimal`.** Proven. But each sum would cross into Rust, and the type is small enough to write and test in Finch, against `BigDecimal`.
- **`add` with a `Result`,** as Rust's `rusty_money` and Go's `go-money` have it. It forces every caller to think of two currencies. But a program with one currency would write `?` after every sum, and `Int` does not ask that for its overflow either. Ryan chose the rules of `Int`.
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

Both have a literal that is read from its digits (`m`, `dec!`) and both have `*`. Finch would have neither at first.

## Verification

- **Against `BigDecimal`.** For random pairs, `add`, `sub`, `mul`, `div`, `round` and the comparison give what `bignum.BigDecimal` gives, or trap exactly when the result needs more than 28 digits. Finch has the judge already.
- **Against others:** the tests of `rust_decimal`, the [General Decimal Arithmetic](https://speleotrove.com/decimal/dectest.html) cases as far as the rules agree (from memory that they are there), and the cases of Joda-Money and Ruby's `money` for `allocate`.
- Every tie of every rounding mode, for positive and negative numbers.
- `split` and `allocate`: the shares add up to the whole, for random amounts, parts and currencies.
- `Money.of(minor:)` and `minorUnits` are inverses for every currency of ISO 4217.
- Text and JSON out and in again change nothing.
- An addition takes under 20 ns and a multiplication under 60 ns, with one task and with one for each core. **If the type cannot be this fast in Finch, the question of wrapping Rust comes back.**

## Plan

| Stage | Work | Must be true to go on |
| --- | --- | --- |
| **1. `Decimal`** | The type, texts, comparison, `add`, `sub`, `mul`, `round`, `div`, the conversions, JSON. The guide chapter and the API page | It agrees with `BigDecimal`, and is as fast as said above |
| **2. `money`** | `Currency` with the table of ISO 4217, `Money`, `split`, `allocate`, the smallest units, JSON | Stage 1 |
| **3. Readers and databases** | [`locale.money(amount)`](locale-formats.md) takes a `Money`. `NUMERIC` columns of PostgreSQL, MySQL and SQLite as `Decimal` | Stage 2. How the drivers read `NUMERIC` today was not checked |
| **4. The compiler** | `let rate: Decimal = 0.0725` read from its digits, `+`, `-`, `*` and comparison, `{x:.2f}` and `{x:,}` | Stages 1 and 2 are in use |

## Unresolved questions

All were answered by Ryan on 25 December 2026.

- **92.** **96 bits and 28 digits, and not 64 bits and 18?** **Answered:** yes.
- **93.** **Is `Decimal` a type without an import, like `Int`, with `Money` and `Currency` in a module `money`?** **Answered:** yes.
- **94.** **Is adding two currencies a `Result`, and not a trap?** **Answered:** no, "it should match int semantics". So `add` and `sub` trap, and `checkedAdd` and `checkedSub` give `nil`. Read in the same way, `div` traps for zero and has `checkedDiv`. That last step is our reading and not his word.
- **95.** **Does a `Decimal` that does not fit stop the program, as an `Int` does, with `checkedAdd` beside it?** **Answered:** yes.
- **96.** **Later, a literal and operators for `Decimal` in the compiler, as stage 4?** **Answered:** yes.
- **97.** **JSON as a text, `"19.99"`?** **Answered:** yes, "with option for locale printing in the future (some languages use , for decimal points)". JSON keeps the `.`. The comma is written by `intl`, which takes a `Decimal` and a `Money`.

With these, [question 90](locale-formats.md#unresolved-questions) of the other RFC is answered too: `intl` writes a `Money`, and a `Float64` has no way in except `Decimal.nearest`.

## Future possibilities

- Cash rounding, for example to 0.05 francs, from Unicode's list.
- A general way for a library to check a literal while the program is built, which would give `Decimal` its literal without a special rule. Ryan named this gap on 25 December 2026.
- A wider decimal, if tokens with 18 places become common.

## What was checked

- **Run, the installed Finch** (`finchc` 0.1.0, runtime sources `d95e2484b3de1ca2`), macOS 27.2.1 arm64, Apple M5 Max: the program under *Motivation*, and the three timings. That `==` and `>` work for a struct with `Equatable` and `Comparable`.
- **Read:** `stdlib/bignum`, for the names, the rounding modes and the JSON form of `BigDecimal`. The index of RFCs, where no earlier proposal for a decimal or for money was found.
- **Read through an agent:** everything under *Prior art* and *Rationale*.
- **Not tried:** a `Decimal` with two scales, multiplication, division, the size of the struct in memory, the JSON decoder with numbers, the database drivers, `rust_decimal` beside it, Linux and x64.
- **From memory:** the two lines of C# and Rust, and the General Decimal Arithmetic cases.

## References

The linked pages, and [Numbers, dates and money in the format of the reader](locale-formats.md).
