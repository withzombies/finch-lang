//! Every row of `stdlib/mutations.tsv` has a call here that it changes, so a
//! renamed function or another type of one is noticed.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::collections::BTreeSet;

use finch_mir::{Borrow, LowerOptions, lower_typed_package};
use finch_mutate::{Kind, NEIGHBORS};

const CALLS: &str = r#"import bignum
import collections
import crypto
import datetime
import decimal
import fs
import hash
import http
import math
import mem
import money
import sql
import strings
import tasks
import time

func texts(_ s: String) {
    _ = (s.hasPrefix("a"), s.hasSuffix("a"), s.prefix(1), s.suffix(1), s.dropFirst(), s.dropLast(2))
    _ = (strings.splitOnce(s, separator: ","), strings.splitLast(s, separator: ","))
    _ = (s.byteOffset(of: "a"), s.lastByteOffset(of: "a"), s.lowercased(), s.uppercased())
    _ = (s.trimmed(), s.normalized(.nfc), s.replacing("a", with: "b"))
}

func items(_ l: [Int], _ s: Set<Int>, _ d: [String: Int]) {
    let isBig = { (n: Int) -> Bool in n > 3 }
    _ = (l.last, l.last { n in n > 1 })
    _ = (l.firstIndex(of: 1), l.lastIndex(of: 1), l.lastIndex(where: isBig))
    _ = (l.prefix(1), l.suffix(1), l.dropFirst(), l.dropLast(), l.min(), l.max())
    _ = (l.allSatisfy(isBig), l.contains(where: isBig), l.hasPrefix([1]), l.hasSuffix([1]))
    _ = (l.sorted(), l.sorted { a, b in a > b }, l.sorted(byKey: { n in -n }), l.reversed(), l.filter(isBig))
    _ = (collections.deduped(l), s.union(s), s.intersection(s), s.subtracting(s), s.filter(isBig))
    _ = (s.isSubset(of: s), s.isSuperset(of: s), d.filter { _, n in n > 1 })
}

func numbers(_ n: Int, _ x: Float64, _ d: decimal.Decimal, _ m: money.Money) {
    _ = (n.min(1), n.max(1), math.minFloat(x, 1.0), math.maxFloat(x, 1.0), math.floor(x), math.ceil(x), math.round(x))
    _ = (n.abs(), math.absFloat(x), d.abs(), m.abs(), n.clamped(to: 1...3), math.clamp(n, min: 1, max: 3))
    _ = (d.round(scale: 1, mode: .halfEven), d.round(scale: 1, mode: .halfUp), d.round(scale: 1, mode: .down))
    _ = (d.round(scale: 1, mode: .floor), d.round(scale: 1, mode: bignum.RoundingMode.ceiling))
}

func dates(_ n: Int, _ day: datetime.CivilDate, _ weekday: datetime.Weekday) {
    _ = (time.Duration.milliseconds(n), time.Duration.seconds(n), time.Duration.minutes(n), time.Duration.hours(n))
    _ = (datetime.Span.years(n), datetime.Span.months(n), datetime.Span.weeks(n), datetime.Span.days(n))
    _ = (day.addingMonths(n), day.addingDays(n), day.addingYears(n), weekday.next(), weekday.previous())
}

func files(_ path: String, _ bytes: [UInt8]) {
    _ = (fs.append(path, "a"), fs.appendBytes(path, bytes), fs.write(path, "a"))
    _ = (fs.writeString(path, "a"), fs.writeBytes(path, bytes))
}

func database(_ db: sql.MockSqlDb) {
    let isConflict = { (e: sql.SqlError) -> Bool in false }
    _ = sql.withTransaction(db) { tx in tx.execute("a") }
    _ = sql.withTransaction(db, mapError: { e in e }) { tx in tx.execute("a") }
    _ = sql.withTransaction(db, attempts: 2) { tx in tx.execute("a") }
    _ = sql.withTransaction(db, attempts: 2, mapError: { e in e }, tryAgainAfter: isConflict) { tx in tx.execute("a") }
}

func web(_ request: http.Request, _ response: http.Response, _ url: http.Url, _ answer: http.Answer) {
    _ = (response.errorForStatus(), response.withHeader("a", "b"), answer.withHeader("a", "b"))
    _ = (request.withHeader("a", "b"), request.addingHeader("a", "b"), request.withQueryParam("a", "b"))
    _ = url.withQueryParam("a", "b")
}

func security(_ key: crypto.Ed25519VerifyingKey, _ shared: crypto.SymmetricKey, _ bytes: [UInt8]) {
    _ = (shared.constantTimeEquals(shared), mem.constantTimeEq(bytes, bytes))
    _ = (crypto.verifyPassword("a", against: "b"), key.verifyChecked(message: bytes, signature: bytes))
    _ = hash.verifyHmacSha256(key: bytes, data: bytes, expectedTag: bytes)
    _ = hash.verifyHmacSha512(key: bytes, data: bytes, expectedTag: bytes)
    _ = hash.verifyBlake3Keyed(key: bytes, data: bytes, expectedTag: bytes)
}

func again(_ policy: tasks.RetryPolicy) {
    _ = tasks.retry(attempts: 3, delay: time.Duration.zero()) { () -> Result<Int, String> in .ok(1) }
    _ = tasks.retryWithPolicy(policy) { () -> Result<Int, String> in .ok(1) }
}
"#;

#[test]
fn every_row_of_the_library_changes_a_call() {
    let library = NEIGHBORS.iter().map(|row| row.kind);
    let kinds: BTreeSet<_> = library.map(|name| Kind::named(name).unwrap()).collect();
    let changed = support::changes(CALLS, kinds);
    let diagnostics = &changed.sema.diagnostics;
    assert!(!diagnostics.has_errors(), "{diagnostics:?}");
    assert_eq!(changed.dropped, []);

    let last = |name: &'static str| {
        let name = name.split('(').next().unwrap();
        name.rsplit('.').next().unwrap()
    };
    let mut missing = Vec::new();
    for row in NEIGHBORS.iter() {
        let is_changed = changed.changes.iter().any(|change| {
            change.place.kind.name() == row.kind
                && change.text.contains(last(row.written))
                && change.question.as_deref() == Some(row.question)
        });
        if !is_changed {
            missing.push(row.written);
        }
    }
    assert_eq!(missing, [""; 0]);
    // Each call above is there once, so two functions of one name count twice.
    assert_eq!(changed.changes.len(), NEIGHBORS.len());

    for optimize in [false, true] {
        let options = LowerOptions {
            debug_assertions: !optimize,
            optimize,
            borrow: Borrow::All,
            test_mode: true,
            holds_changes: true,
        };
        lower_typed_package(&changed.sema.package, &options).unwrap();
    }
}

/// Two rows for the same call would make two entries of one question.
#[test]
fn every_row_says_something_else() {
    let rows: BTreeSet<_> = NEIGHBORS.iter().map(|row| (row.written, row.instead)).collect();
    assert_eq!(rows.len(), NEIGHBORS.len());
    let lines = include_str!("../../../stdlib/mutations.tsv").lines();
    let lines = lines.filter(|line| !line.is_empty() && !line.starts_with('#'));
    assert_eq!(lines.count(), NEIGHBORS.len());
}
