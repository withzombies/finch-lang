//! `Decimal` is a type of the library module `decimal`, and `money` builds
//! on it (`guide/src/stdlib/decimal-and-money.md`).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[allow(dead_code)]
mod common;

use std::process::{Command, Output};
use std::time::Duration;

fn run(source: &str, args: &[&str]) -> Output {
    let dir = tempfile::tempdir().expect("scratch directory");
    let input = dir.path().join("decimal.finch");
    std::fs::write(&input, source).expect("write testcase");
    common::try_run_bounded(
        Command::new(env!("CARGO_BIN_EXE_finchc"))
            .args(args)
            .arg(&input),
        Duration::from_secs(120),
    )
    .unwrap()
}

/// The same output from both profiles and from the interpreter. Division
/// and shares go through `bignum`, which the interpreter does not have.
fn output(source: &str, interpreted: bool) -> String {
    let mut shown = Vec::new();
    let runs: &[&[&str]] = if interpreted {
        &[&["run"], &["run", "--release"], &["interpret"]]
    } else {
        &[&["run"], &["run", "--release"]]
    };
    for &args in runs {
        let output = run(source, args);
        let error = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{args:?}\n{source}\n{error}");
        shown.push(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    assert_eq!(shown[0], shown[1], "debug and release");
    if interpreted {
        assert_eq!(shown[0], shown[2], "compiled and interpreted");
    }
    shown.remove(0)
}

/// One error with `code` at `part`. Returns the message, labels and help.
fn refused(source: &str, code: &str, part: &str) -> String {
    let checked = finch_sema::check_source("decimal.finch", source);
    let errors = checked.diagnostics.diagnostics();
    assert_eq!(errors.len(), 1, "{source}\n{errors:#?}");
    let error = &errors[0];
    assert_eq!(
        error.code.map(|c| c.to_string()).as_deref(),
        Some(code),
        "{source}\n{errors:#?}"
    );
    let label = error.labels.first().expect("a label");
    let found = source
        .get(label.span.range())
        .expect("a span in the source");
    assert!(found.starts_with(part), "{found}\n{error:#?}");
    format!("{error:?}")
}

#[test]
fn a_program_imports_decimal() {
    let shown = output(
        r#"
import decimal

struct Line: Equatable, Debug {
    let price: Decimal
    let count: Int
}

func total(_ lines: [Line]) -> Decimal {
    var sum = Decimal(0)
    for line in lines { sum += line.price * Decimal(line.count) }
    return sum
}

func main() -> Result<Void, DecimalError> {
    let lines = [Line(price: Decimal.parse("19.99")?, count: 3), Line(price: Decimal.of(units: 5, scale: 2), count: 1)]
    let sum = total(lines)
    print(f"{sum} {-sum} {sum.round(scale: 0, mode: .halfEven)} {sum == Decimal.parse("60.020")?}")
    print(f"{Decimal.parse("0.1")? + Decimal.parse("0.2")? == Decimal.parse("0.3")?} {0.1 + 0.2 == 0.3}")
    print(f"{Decimal.of(units: 14, scale: 1).toInt(rounding: .down)!r} {lines[0]!r}")
    return .ok(())
}
"#,
        true,
    );
    assert_eq!(
        shown,
        "60.02 -60.02 60 true\ntrue false\nsome(1) Line(price: Decimal(19.99), count: 3)\n"
    );
}

#[test]
fn money_adds_one_currency_and_shares_every_cent() {
    let shown = output(
        r#"
import decimal
import money

func main() -> Result<Void, DecimalError> {
    let eur = money.Currency.eur
    let price = money.Money(Decimal.parse("19.99")?, eur)
    let tax = price.scaled(by: Decimal.parse("0.0725")?)
    print(f"{tax} {tax.rounded()} {price + tax.rounded()} {-price}")
    print(f"{money.Currency.of("JPY")!r} {money.Money.of(minor: 3000, money.Currency.jpy)}")
    print(f"{price.checkedAdd(money.Money(Decimal(1), money.Currency.usd))!r} {price.minorUnits()!r}")
    return .ok(())
}
"#,
        true,
    );
    assert_eq!(
        shown,
        "1.449275 EUR 1.45 EUR 21.44 EUR -19.99 EUR\n\
         ok(Currency(JPY, digits: 0)) 3000 JPY\n\
         nil ok(1999)\n"
    );
    let shares = output(
        "import decimal\nimport money\n\
         func main() {\n    \
         print(f\"{money.Money(Decimal(100), money.Currency.eur).split(into: 3)!r}\")\n    \
         print(f\"{Decimal(10).div(by: Decimal(3), scale: 4, rounding: .halfEven)}\")\n}\n",
        false,
    );
    assert_eq!(
        shares,
        "[Money(33.34 EUR), Money(33.33 EUR), Money(33.33 EUR)]\n3.3333\n"
    );
}

#[test]
fn decimal_is_not_in_scope_without_its_import() {
    let missing = refused(
        "func main() {\n    let price: Decimal? = nil\n    print(price == nil)\n}\n",
        "E0213",
        "Decimal",
    );
    assert!(missing.contains("add `import decimal`"), "{missing}");
    // `money` imports it for itself, and that does not reach its users.
    let through = refused(
        "import money\nfunc main() {\n    let price: Decimal? = nil\n    print(price == nil)\n}\n",
        "E0213",
        "Decimal",
    );
    assert!(through.contains("add `import decimal`"), "{through}");
}

#[test]
fn a_type_of_the_program_named_decimal_is_its_own() {
    let shown = output(
        "struct Decimal: Equatable, Debug { let digits: Int }\n\
         func main() { print(f\"{Decimal(digits: 3)!r}\") }\n",
        true,
    );
    assert_eq!(shown, "Decimal(digits: 3)\n");
}

#[test]
fn both_sides_are_decimals_and_division_names_its_rounding() {
    let mixed = refused(
        "import decimal\nfunc main() { print(f\"{Decimal(2) * 3}\") }\n",
        "E0356",
        "Decimal(2) * 3",
    );
    assert!(
        mixed.contains("both sides of this operator are `Decimal`"),
        "{mixed}"
    );
    let float = refused(
        "import decimal\nfunc main() { print(f\"{Decimal(2) + 0.5}\") }\n",
        "E0356",
        "Decimal(2) + 0.5",
    );
    assert!(float.contains("`Decimal` and `Float64`"), "{float}");
    let divided = refused(
        "import decimal\nfunc main() { print(f\"{Decimal(2) / Decimal(3)}\") }\n",
        "E0356",
        "Decimal(2) / Decimal(3)",
    );
    assert!(divided.contains("not defined for `Decimal`"), "{divided}");
    let scaled = refused(
        "import decimal\nimport money\n\
         func main() {\n    let price = money.Money(Decimal(2), money.Currency.eur)\n    print(f\"{price * price}\")\n}\n",
        "E0356",
        "price * price",
    );
    assert!(scaled.contains("not defined for `Money`"), "{scaled}");
}

#[test]
fn too_many_digits_and_two_currencies_stop_the_program() {
    let overflow = "import decimal\nfunc main() -> Result<Void, DecimalError> {\n    \
        let most = Decimal.parse(\"9999999999999999999999999999\")?\n    \
        print(f\"{most + Decimal(1)}\")\n    return .ok(())\n}\n";
    let zeros = "import decimal\nfunc main() {\n    \
        print(f\"{Decimal(12).round(scale: 27, mode: .down)}\")\n}\n";
    let currencies = "import decimal\nimport money\nfunc main() {\n    \
        let euros = money.Money(Decimal(1), money.Currency.eur)\n    \
        print(f\"{euros + money.Money(Decimal(1), money.Currency.usd)}\")\n}\n";
    let order = "import decimal\nimport money\nfunc main() {\n    \
        let euros = money.Money(Decimal(1), money.Currency.eur)\n    \
        print(euros < money.Money(Decimal(2), money.Currency.usd))\n}\n";
    for (source, place) in [
        (overflow, "stdlib/decimal/arithmetic.finch"),
        (zeros, "stdlib/decimal/arithmetic.finch"),
        (currencies, "stdlib/money/money.finch"),
        (order, "stdlib/money/money.finch"),
    ] {
        for args in [&["run"][..], &["run", "--release"]] {
            let output = run(source, args);
            let error = String::from_utf8_lossy(&output.stderr);
            assert_ne!(output.status.code(), Some(0), "{args:?}\n{error}");
            assert!(
                error.contains("precondition failed") && error.contains(place),
                "{args:?}\n{error}"
            );
            assert!(output.stdout.is_empty(), "{args:?}");
        }
    }
}
