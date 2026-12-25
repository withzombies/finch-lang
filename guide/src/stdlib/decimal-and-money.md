# Decimals and money

A `Float64` cannot hold `0.1`, so `0.1 + 0.2` is not `0.3`. That is fine for
a measurement and wrong for a price. `Decimal` holds decimal digits exactly,
and `money.Money` adds the currency.

| Type | Holds | Import |
| --- | --- | --- |
| `Decimal` | Up to 28 digits, of which up to 28 after the point | `import decimal` |
| `money.Money` | A `Decimal` amount and its currency | `import money` |
| `money.Currency` | A code such as `EUR` and the digits of its smallest unit | `import money` |
| [`bignum.BigDecimal`](binary-and-bignum.md) | Any number of digits, on the heap | `import bignum` |

## Exact decimal numbers

`import decimal` brings `Decimal` into the file. It is a value of 16 bytes
that is copied, compared and hashed by its value.

```finch
import decimal

func main() -> Result<Void, DecimalError> {
    let price = Decimal.parse("19.99")?
    let rate = Decimal.parse("0.0725")?
    let tax = price * rate
    precondition(f"{tax}" == "1.449275")
    precondition(f"{tax.round(scale: 2, mode: .halfEven)}" == "1.45")
    precondition(Decimal.parse("0.1")? + Decimal.parse("0.2")? == Decimal.parse("0.3")?)
    precondition(0.1 + 0.2 != 0.3)
    return .ok(())
}
```

`+`, `-`, `*` and the unary `-` are exact. They come from
[the operator traits](../traits-and-generics.md#arithmetic-operators), so
both sides are a `Decimal`: write `price * Decimal(3)`, not `price * 3`.
A result that needs more than 28 digits stops the program, as an overflow
of an `Int` does. The `checked` calls return `nil` instead.

```finch
import decimal

func main() -> Result<Void, DecimalError> {
    let most = Decimal.parse("9999999999999999999999999999")?
    precondition(most.checkedAdd(Decimal(1)) == nil)
    precondition(most.checkedMultiply(Decimal(2)) == nil)
    precondition(most.checkedSubtract(Decimal(1)) == .some(Decimal.parse("9999999999999999999999999998")?))
    return .ok(())
}
```

| To | Call | When it does not fit |
| --- | --- | --- |
| Add, subtract, multiply | `a + b`, `a - b`, `a * b`, `-a` | Stops the program |
| The same, with a check | `checkedAdd`, `checkedSubtract`, `checkedMultiply` | `nil` |
| Multiply and round | `a.multiplied(by: b, scale: 2, rounding: .halfEven)` | Stops the program |
| Divide | `a.div(by: b, scale: 4, rounding: .halfEven)` | Stops the program, also for zero |
| Divide, with a check | `a.checkedDiv(by: b, scale: 4, rounding: .down)` | `nil`, also for zero |
| Round or add zeros | `a.round(scale: 2, mode: .halfEven)` | Stops the program |
| A whole power | `a.pow(12, scale: 8, rounding: .halfEven)` | Stops the program |
| A power, with a check | `a.checkedPow(12, scale: 8, rounding: .down)` | `nil` |

There is no `/`. Most quotients have no end, such as a third, so a division
names the number of places and the rounding. The modes are those of
[`bignum.RoundingMode`](binary-and-bignum.md).

```finch
import decimal

func main() {
    let third = Decimal(10).div(by: Decimal(3), scale: 4, rounding: .halfEven)
    precondition(f"{third}" == "3.3333")
    precondition(Decimal(1).checkedDiv(by: Decimal(0), scale: 2, rounding: .down) == nil)
}
```

### Powers

`pow` multiplies a number by itself a whole number of times, exactly, and
rounds once at the end. The exact `*` would run out of 28 digits after a
few steps, and rounding every step would add up the errors. The exponent
is 0 to 35,000.

```finch
import decimal

func main() -> Result<Void, DecimalError> {
    // 5 % a year, added every month, for one year.
    let monthly = Decimal(1) + (Decimal.parse("0.05")?).div(by: Decimal(12), scale: 10, rounding: .halfEven)
    let growth = monthly.pow(12, scale: 8, rounding: .halfEven)
    precondition(f"{monthly} {growth}" == "1.0041666667 1.05116190")
    precondition(Decimal(2).pow(10, scale: 0, rounding: .down) == Decimal(1024))
    precondition(Decimal(10).checkedPow(28, scale: 0, rounding: .down) == nil)
    return .ok(())
}
```

### Scale, equality and text

A `Decimal` remembers how many places it was written with. `1.20` prints as
`1.20`. It is still equal to `1.2` and has the same hash, so both find the
same entry of a dictionary. `normalized()` drops the zeros at the end.

A sum has the larger scale of its two sides, and a product has the sum of
both. If that many places do not fit in 28 digits, zeros at the end go, as
few as possible. No other digit is ever dropped. A division, a rounded
product and `round` have exactly the scale they name, or there is no
result.

```finch
import decimal

func main() -> Result<Void, DecimalError> {
    let long = Decimal.parse("1.20")?
    let short = Decimal.parse("1.2")?
    precondition(long == short && f"{long}" == "1.20" && long.scaleValue() == 2)
    precondition(f"{long.normalized()}" == "1.2")
    precondition(Set.from([long, short]).count == 1)
    precondition(f"{long + Decimal.parse("0.005")?}" == "1.205")
    return .ok(())
}
```

`parse` reads digits with at most one `-` in front and one `.` between
digits. It refuses an exponent, a space, a `+` and a comma. The text that a
`Decimal` prints is the same in every country. JSON holds a `Decimal` as a
text such as `"19.99"`, so that no reader passes it through a float.

```finch
import decimal
import json

struct Line: Equatable, Debug, Encode, Decode {
    let price: Decimal
    let count: Int
}

func main() -> Result<Void, JsonError> {
    precondition(Decimal.parse("1e3") == .err(.invalidSyntax("1e3")))
    precondition(Decimal.parse("1,5") == .err(.invalidSyntax("1,5")))
    let line: Line = json.decode(#"{"price":"19.90","count":2}"#)?
    precondition(f"{line.price}" == "19.90")
    precondition(json.encode(line) == .ok(#"{"price":"19.90","count":2}"#))
    return .ok(())
}
```

### Other numbers

| From or to | Call | Loses digits |
| --- | --- | --- |
| An `Int` | `Decimal(42)` | Never |
| A count of a small unit | `Decimal.of(units: 1999, scale: 2)` is `19.99` | Never |
| A `Float64` | `Decimal.nearest(to: 0.1, scale: 2)` | Rounds to the scale. `nil` for NaN and too large |
| To an `Int` | `price.toInt(rounding: .down)` | By the mode. `nil` outside `Int` |
| To a `Float64` | `price.toFloat()` | The nearest float |
| `bignum.BigDecimal` | `price.toBig()`, `Decimal.fromBig(big)` | Never. `nil` if it does not fit |

```finch
import decimal

func main() {
    precondition(Decimal.nearest(to: 0.1 + 0.2, scale: 2) == .some(Decimal.of(units: 30, scale: 2)))
    precondition(Decimal.of(units: 1999, scale: 2).toInt(rounding: .down) == .some(19))
    precondition(Decimal.of(units: 5, scale: 1).toFloat() == 0.5)
}
```

There is no conversion from a `Float64` without a scale. `0.1` as a float is
`0.1000000000000000055511151231257827`, and no caller wants that as a price.

## Money

An amount of money is a `Decimal` and a currency. `money.Money` keeps both
together, so euros are never added to dollars by accident.

```finch
import decimal
import money

func main() -> Result<Void, DecimalError> {
    let price = money.Money(Decimal.parse("19.99")?, money.Currency.eur)
    let shipping = money.Money(Decimal.parse("4.50")?, money.Currency.eur)
    precondition(f"{price + shipping}" == "24.49 EUR")
    let dollars = money.Money(Decimal(5), money.Currency.usd)
    precondition(price.checkedAdd(dollars) == nil)
    return .ok(())
}
```

`+` and `-` of two currencies stop the program. That is a mistake in the
program, like an index out of range. Where the currency comes from outside,
use `checkedAdd` and `checkedSubtract`, which return `nil`.

`Money` has no `*`. Euros times euros means nothing. `scaled(by:)` takes a
plain `Decimal`, such as a tax rate or a count.

Amounts of one currency have an order, so `<` and `sorted()` work. They
stop the program for two currencies too, and `checkedCompare(to:)` returns
`nil`. `isZero()`, `isPositive()`, `isNegative()` and `abs()` look at the
sign.

```finch
import decimal
import money

func main() -> Result<Void, DecimalError> {
    let eur = money.Currency.eur
    let price = money.Money(Decimal.parse("19.99")?, eur)
    let budget = money.Money(Decimal(15), eur)
    let short = budget - price
    precondition(budget < price && short.isNegative() && f"{short.abs()}" == "4.99 EUR")
    precondition([price, budget].sorted() == [budget, price])
    precondition(price.checkedCompare(to: money.Money(Decimal(5), money.Currency.usd)) == nil)
    return .ok(())
}
```

There is nothing for interest, loans or other formulas of finance. Those
need a rule for days, periods and rounding that differs from one contract
to the next. Write them with `scaled(by:)`, [`Decimal.pow`](#powers) and
`rounded`.

### Rounding is a decision

An amount keeps all its digits until you round it. `rounded()` rounds to
the digits of the currency, with a tie to the even digit unless you name
another mode.

```finch
import decimal
import money

func main() -> Result<Void, DecimalError> {
    let price = money.Money(Decimal.parse("19.99")?, money.Currency.eur)
    let tax = price.scaled(by: Decimal.parse("0.0725")?)
    precondition(f"{tax}" == "1.449275 EUR")
    precondition(f"{tax.rounded()}" == "1.45 EUR")
    precondition(f"{tax.rounded(.down)}" == "1.44 EUR")
    let yen = money.Money(Decimal.parse("1.5")?, money.Currency.jpy)
    precondition(f"{yen.rounded()}" == "2 JPY")
    return .ok(())
}
```

### Shares that add up

A third of 100.00 EUR is 33.33 EUR, and three of those are 99.99 EUR.
`split` and `allocate` hand the cent that is left over to the first shares,
so the shares always add up to the whole.

```finch
import decimal
import money

func main() {
    let bill = money.Money(Decimal(100), money.Currency.eur)
    let thirds = bill.split(into: 3)
    precondition(f"{thirds[0]} {thirds[1]} {thirds[2]}" == "33.34 EUR 33.33 EUR 33.33 EUR")
    precondition(thirds[0] + thirds[1] + thirds[2] == bill)
    let parts = money.Money.of(minor: 5, money.Currency.eur).allocate([70, 30])
    precondition(f"{parts[0]} {parts[1]}" == "0.04 EUR 0.01 EUR")
}
```

### Currencies

`money.Currency.of("EUR")` looks a code up in ISO 4217. The table is the
list of 17 September 2026, with 165 codes, and changes only with a new
Finch. `Currency.eur`, `usd`, `gbp`, `jpy`, `chf` and `cny` need no lookup.
`Currency.other(code:digits:)` makes a currency that the list does not
have, such as points or a token.

```finch
import decimal
import money

func main() -> Result<Void, money.MoneyError> {
    precondition((money.Currency.of("JPY")?).digits() == 0)
    precondition((money.Currency.of("KWD")?).digits() == 3)
    precondition(money.Currency.of("EURO") == .err(.unknownCurrency("EURO")))
    let points = money.Currency.other(code: "POINTS", digits: 0)?
    precondition(f"{money.Money(Decimal(120), points)}" == "120 POINTS")
    return .ok(())
}
```

### Payment services count the smallest unit

Stripe, Square and Adyen send an amount as a whole number of the smallest
unit: `1999` for 19.99 EUR and `3000` for 3000 JPY. `Money.of(minor:_:)`
reads that, and `minorUnits()` writes it. An amount with more digits than
its currency is an error and is not rounded without a word.

```finch
import decimal
import money

func main() -> Result<Void, DecimalError> {
    let eur = money.Currency.eur
    precondition(f"{money.Money.of(minor: 1999, eur)}" == "19.99 EUR")
    precondition(f"{money.Money.of(minor: 3000, money.Currency.jpy)}" == "3000 JPY")
    let tax = money.Money(Decimal.parse("1.449275")?, eur)
    precondition(tax.minorUnits() == .err(.tooPrecise(tax)))
    precondition(tax.rounded().minorUnits() == .ok(145))
    return .ok(())
}
```

A service may count a currency in another unit than ISO 4217 does. Read its
table and pass the digits: `Money.of(minor: 3000, digits: 2, currency)` and
`minorUnits(digits: 2)`.

### Another currency

There is no table of rates. The caller brings the rate, and names the
rounding.

```finch
import decimal
import money

func main() -> Result<Void, DecimalError> {
    let price = money.Money(Decimal(100), money.Currency.eur)
    let yen = price.converted(to: money.Currency.jpy, rate: Decimal.parse("161.357")?, rounding: .halfEven)
    precondition(f"{yen}" == "16136 JPY")
    return .ok(())
}
```

### Text and JSON

`Money` prints as the amount, a space and the code: `19.99 EUR`. It prints
no symbol and no grouping, because those depend on the reader's country.
JSON holds `{"amount":"19.99","currency":"EUR"}`. Reading accepts the codes
of ISO 4217.

```finch
import json
import money

func main() -> Result<Void, JsonError> {
    let price: money.Money = json.decode(#"{"amount":"19.90","currency":"EUR"}"#)?
    precondition(f"{price}" == "19.90 EUR")
    precondition(json.encode(price) == .ok(#"{"amount":"19.90","currency":"EUR"}"#))
    return .ok(())
}
```

## With many tasks

`Decimal`, `Money` and `Currency` are plain values and can be sent to any
task. No call waits, locks or keeps state. `+`, `-`, `*`, the comparisons,
`round` and `toInt` allocate nothing. Dividing, powers, shares and the
conversions to and from a float or a `BigDecimal` go through `bignum` and
allocate.
