//! What library values print. The audit in `stdlib_docs::printable` finds a
//! type without a text form. These programs check the words themselves.
#![allow(clippy::expect_used, clippy::panic)]

use std::process::Command;
use std::time::Duration;

pub mod common;

/// Exit status, standard output and standard error in both build profiles.
fn check(name: &str, source: &str, success: bool, stdout: &str, stderr: &str) {
    for release in [false, true] {
        let (_dir, exe) = common::build_finch_profile(name, source, release);
        let out = common::run_bounded(&mut Command::new(exe), Duration::from_secs(60));
        assert_eq!(out.status.success(), success, "release={release}: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), stdout, "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stderr), stderr, "{out:?}");
    }
}

#[test]
fn every_case_prints_without_importing_io() {
    check(
        "io_error_text",
        r#"
struct Job: Debug { let error: IOError }
func show<T: Display>(_ value: T) -> String { value.description() }
func main() {
    let errors: [IOError] = [.closed, .unsupported, .notFound, .limitExceeded, .other("disk full")]
    for error in errors {
        let erased: any Display = error
        print(error)
        print(f"{error!r}, {show(error)}, {erased}, {Job(error: error)!r}")
    }
    if let missing = File.open("/nonexistent/finch/io_error").err() {
        print(f"cannot open: {missing}")
    }
}
"#,
        true,
        r#"stream closed
IOError.closed, stream closed, stream closed, Job(error: IOError.closed)
unsupported I/O operation
IOError.unsupported, unsupported I/O operation, unsupported I/O operation, Job(error: IOError.unsupported)
not found
IOError.notFound, not found, not found, Job(error: IOError.notFound)
byte limit exceeded
IOError.limitExceeded, byte limit exceeded, byte limit exceeded, Job(error: IOError.limitExceeded)
disk full
IOError.other("disk full"), disk full, disk full, Job(error: IOError.other("disk full"))
cannot open: not found
"#,
        "",
    );
}

#[test]
fn an_error_returned_from_main_shows_its_text() {
    check(
        "io_error_main",
        r#"func main() -> Result<Void, IOError> { .err(.other("disk full")) }"#,
        false,
        "",
        "disk full\n",
    );
}

/// `main` and `#expect` accept a type with no text form. A generic error
/// around one shows a type name and its bounds are not assumed.
#[test]
fn an_unprintable_argument_leaves_the_type_name() {
    for (import, error, value, shown) in [
        (
            "",
            "TimeoutError<Plain>",
            ".operation(.disk)",
            "TimeoutError<Plain>",
        ),
        (
            "import http",
            "http.BodyError<Plain>",
            ".consumer(.disk)",
            "BodyError<Plain>",
        ),
        (
            "import http",
            "http.BodyError<Shown>",
            ".consumer(.disk)",
            "BodyError.consumer(Shown.disk)",
        ),
        (
            "import process",
            "process.SignalError<Plain>",
            ".operation(.disk)",
            "SignalError<Plain>",
        ),
    ] {
        let source = format!(
            "{import}\nenum Plain {{ case disk }}\nenum Shown: Debug {{ case disk }}\n\
             func main() -> Result<Void, {error}> {{ .err({value}) }}"
        );
        check(
            "unprintable_error",
            &source,
            false,
            "",
            &format!("{shown}\n"),
        );
    }
}

/// The program prints only the messages that are wrong.
#[test]
fn prelude_errors_describe_every_case() {
    check(
        "prelude_errors",
        r#"
func check<T: Display & Debug>(_ value: T, _ text: String, _ debug: String) {
    if f"{value}" != text { print(f"expected {text!r}, found {value}") }
    if value.description() != text { print(f"description: {text}") }
    if f"{value!r}" != debug { print(f"expected {debug}, found {value!r}") }
}
func main() {
    check(EncodeError.failed("why"), "encoding failed: why", "EncodeError.failed(\"why\")")
    check(EncodeError.ambiguousNull, "nested optional has no unambiguous encoded form", "EncodeError.ambiguousNull")
    check(EncodeError.unsupportedName("a-b"), "unsupported name \"a-b\"", "EncodeError.unsupportedName(\"a-b\")")
    check(DecodeError.missingKey("k"), "missing key \"k\"", "DecodeError.missingKey(\"k\")")
    check(DecodeError.unknownKey("k"), "unknown key \"k\"", "DecodeError.unknownKey(\"k\")")
    check(DecodeError.duplicateKey("k"), "duplicate key \"k\"", "DecodeError.duplicateKey(\"k\")")
    check(DecodeError.invalidValue("Int"), "invalid value: Int", "DecodeError.invalidValue(\"Int\")")
    check(SendError.closed, "receiver is closed", "SendError.closed")
    check(SendError.full, "buffer is full", "SendError.full")
    check(ServiceError.unavailable, "service is not running", "ServiceError.unavailable")
    check(ServiceError.closed, "service is closed", "ServiceError.closed")
    check(ServiceError.outcomeUnknown, "service stopped before it replied, so the request may have run", "ServiceError.outcomeUnknown")
    check(StartupError<IOError>.service(.closed), "service did not start: service is closed", "StartupError.service(ServiceError.closed)")
    check(StartupError<IOError>.initialization(.notFound), "service initialization failed: not found", "StartupError.initialization(IOError.notFound)")
    check(TimeoutError<Never>.expired, "timed out", "TimeoutError.expired")
    check(TimeoutError<IOError>.operation(.closed), "stream closed", "TimeoutError.operation(IOError.closed)")
    check(CancellationError<Never>.cancelled, "cancelled", "CancellationError.cancelled")
    check(CancellationError<String>.operation("late"), "late", "CancellationError.operation(\"late\")")
    print(f"{Ordering.less!r} {Field<Int>.present(3)!r} {0..<3!r} {[1...2]!r}")
}
"#,
        true,
        "Ordering.less Field.present(3) 0..<3 [1...2]\n",
        "",
    );
}

#[test]
fn library_errors_describe_every_case() {
    check(
        "library_errors",
        r#"
import asn1
import bignum
import dns
import http
import io
import ip
import math
import process
import strings
import toml
import websocket

func check<T: Display & Debug>(_ value: T, _ text: String) {
    if f"{value}" != text { print(f"expected {text!r}, found {value}") }
    if f"{value!r}".isEmpty { print(f"no debug form: {text}") }
}

func main() {
    check(asn1.Asn1Error.truncated(7), "truncated DER at byte 7")
    check(asn1.Asn1Error.indefiniteLengthForbiddenInDer, "DER forbids an indefinite length")
    check(asn1.Asn1Error.nonMinimalLength, "DER length is not in its shortest form")
    check(asn1.Asn1Error.nonMinimalInteger, "DER integer is not in its shortest form")
    check(asn1.Asn1Error.invalidOid("1.x"), "invalid object identifier: 1.x")
    check(asn1.Asn1Error.invalidUtf8, "ASN.1 text is not valid UTF-8")
    check(asn1.Asn1Error.invalidBitStringUnusedBits(9), "invalid unused bits in a DER bit string: 9")
    check(asn1.Asn1Error.trailingBytes(2), "unexpected bytes after the DER value: 2")
    check(asn1.Asn1Error.unexpectedTag(2, 4), "expected ASN.1 tag 2, found 4")
    check(asn1.Asn1Error.codec(.missingKey("id")), "missing key \"id\"")
    check(asn1.CodecError.failed("why"), "encoding failed: why")
    check(asn1.CodecError.ambiguousNull, "nested optional has no unambiguous encoded form")
    check(asn1.CodecError.unsupportedName("a"), "unsupported name \"a\"")
    check(asn1.CodecError.unknownKey("a"), "unknown key \"a\"")
    check(asn1.CodecError.duplicateKey("a"), "duplicate key \"a\"")
    check(asn1.CodecError.invalidValue("Int"), "invalid value: Int")
    let broken: Result<Int, asn1.CodecError> = asn1.decodeRecordDer([48])
    if let error = broken.err() { check(error, "truncated DER at byte 1") }

    check(toml.TomlError.syntax(2, 5, "expected value"), "invalid TOML at line 2, column 5: expected value")
    check(toml.TomlError.duplicateKey("a.b"), "duplicate TOML key \"a.b\"")
    check(toml.TomlError.conflictingTable("a"), "conflicting TOML table \"a\"")
    check(toml.TomlError.typeMismatch("Int"), "unexpected TOML type: Int")
    check(toml.TomlError.codec(.failed("why")), "encoding failed: why")
    check(toml.CodecError.ambiguousNull, "nested optional has no unambiguous encoded form")
    check(toml.CodecError.unsupportedName("a"), "unsupported name \"a\"")
    check(toml.CodecError.missingKey("a"), "missing key \"a\"")
    check(toml.CodecError.unknownKey("a"), "unknown key \"a\"")
    check(toml.CodecError.duplicateKey("a"), "duplicate key \"a\"")
    check(toml.CodecError.invalidValue("Int"), "invalid value: Int")
    check(toml.CodecError.syntax("line 1:2: x"), "invalid TOML: line 1:2: x")

    check(bignum.BigNumError.invalidSyntax("1x"), "invalid number \"1x\"")
    check(bignum.BigNumError.divisionByZero, "division by zero")
    check(bignum.BigNumError.negativeExponent(-1), "negative exponent -1")
    check(bignum.BigNumError.invalidRadix(1), "radix 1 is outside 2...36")
    check(bignum.BigNumError.negativeUnsigned, "an unsigned number cannot be negative")
    check(bignum.BigNumError.overflow, "number is out of range")
    check(strings.ParseIntError.empty, "expected at least one digit")
    check(strings.ParseIntError.invalidDigit("x"), "invalid digit \"x\"")
    check(strings.ParseIntError.invalidRadix(99), "radix 99 is outside 2...36")
    check(strings.ParseIntError.overflow, "integer is out of range")
    check(math.MathError.divisionByZero, "division by zero")
    check(math.MathError.negativeExponent(-2), "negative exponent -2")
    check(math.MathError.invalidRange, "lower bound exceeds the upper bound")
    check(math.MathError.overflow, "arithmetic overflow")

    let reasons: [(strings.TextErrorReason, String)] = [
        (.badLead, "unexpected first byte"),
        (.badContinuation, "unexpected continuation byte"),
        (.overlong, "sequence is longer than necessary"),
        (.surrogate, "encoded surrogate"),
        (.outOfRange, "value is above U+10FFFF"),
        (.incomplete, "incomplete final sequence"),
        (.unpairedHigh, "high surrogate without a low surrogate"),
        (.unpairedLow, "low surrogate without a high surrogate"),
        (.nonAscii, "character is not ASCII"),
    ]
    for (reason, text) in reasons {
        check(reason, text)
        check(strings.TextError(encoding: .utf8, reason: reason, location: .bytes(4, 1)), f"invalid UTF-8 at byte 4: {text}")
    }
    check(strings.TextError(encoding: .utf16(.little), reason: .closed, location: .bytes(0, 0)), "UTF-16LE decoder is closed")
    check(strings.TextLocation.utf16Units(3, 1), "UTF-16 unit 3")
    check(strings.TextLocation.utf32Units(3, 1), "UTF-32 unit 3")
    precondition(f"{strings.TextEncoding.ascii} {strings.TextEncoding.utf16(.big)}" == "ASCII UTF-16BE")
    precondition(f"{strings.TextEncoding.utf32(.big)} {strings.TextEncoding.utf32(.little)}" == "UTF-32BE UTF-32LE")

    check(dns.ResolveError.invalidHost("a b"), "invalid host name \"a b\"")
    check(dns.ResolveError.internationalName("é"), "host name \"é\" is not ASCII")
    check(dns.ResolveError.notFound("a"), "host \"a\" not found")
    check(dns.ResolveError.noAddresses("a"), "host \"a\" has no usable address")
    check(dns.ResolveError.timedOut, "DNS lookup timed out")
    check(dns.ResolveError.temporaryFailure(2), "temporary DNS failure (code 2)")
    check(dns.ResolveError.resolverFailure(4), "DNS lookup failed (code 4)")
    check(dns.ResolveError.refused(5), "DNS server refused the query (code 5)")
    check(dns.ResolveError.protocolError, "malformed DNS response")
    check(dns.ResolveError.nxDomain("a"), "domain \"a\" does not exist")
    check(dns.ResolveError.randomUnavailable, "no secure random bytes available")
    check(dns.ResolveError.transport("reset"), "DNS transport error: reset")
    check(dns.ResolveError.tlsTransport(.closed), "DNS transport error: tls session closed")
    check(dns.ResolveError.httpStatus(503), "DNS server returned HTTP status 503")
    check(dns.ResolveError.httpsTransport("reset"), "DNS over HTTPS failed: reset")
    let kinds: [dns.RecordType] = [.a, .aaaa, .ptr, .cname, .mx, .srv, .txt]
    precondition(kinds.map { kind in f"{kind}" }.join(" ") == "A AAAA PTR CNAME MX SRV TXT")

    check(io.AddrParseError.missingSeparator, "expected host:port")
    check(io.AddrParseError.emptyHost, "host is empty")
    check(io.AddrParseError.invalidHost("a b"), "invalid host \"a b\"")
    check(io.AddrParseError.emptyPort, "port is empty")
    check(io.AddrParseError.invalidPort("x"), "invalid port \"x\"")
    check(io.AddrParseError.portOutOfRange(0), "port 0 is outside 1...65535")
    check(ip.AddressError.invalidAddress("x"), "invalid IP address \"x\"")
    check(ip.AddressError.invalidByteCount(3), "expected 4 or 16 address bytes, found 3")
    check(ip.AddressError.invalidPrefix("x"), "invalid address prefix \"x\"")
    check(ip.AddressError.invalidPrefixLength(40), "prefix length 40 is out of range")
    check(ip.AddressError.hostBitsSet("10.0.0.1/8"), "address prefix \"10.0.0.1/8\" has host bits set")
    check(ip.AddressError.invalidEndpoint("x"), "invalid socket address \"x\"")
    check(ip.AddressError.invalidPort(-1), "port -1 is outside 0...65535")
    check(ip.AddressError.invalidZone("x"), "invalid IPv6 zone \"x\"")
    precondition(f"{ip.IpFamily.ipv4} {ip.IpFamily.ipv6}" == "IPv4 IPv6")

    check(http.BodyError<IOError>.request(.timeout), "http request timed out")
    check(http.BodyError<IOError>.consumer(.closed), "stream closed")
    check(process.SignalError<Never>.registration(.closed), "signal registration failed: process handle or pipe is closed")
    check(process.SignalError<IOError>.operation(.closed), "stream closed")
    check(websocket.WebSocketError.transport(.closed), "websocket transport error: stream closed")
}
"#,
        true,
        "",
        "",
    );
}

#[test]
fn configured_secrets_stay_out_of_debug() {
    check(
        "hidden_secrets",
        r#"
import connections
import mysql
import postgres
import redis
import sql
import tls
import websocket

func hidden(_ text: String) {
    if text.contains("hunter2") { print(f"leaked: {text}") }
    if !text.contains("[REDACTED]") { print(f"not marked: {text}") }
}

func main() {
    let options = redis.RedisOptions.resp2().withPassword("hunter2")
    hidden(f"{options!r}")
    precondition(f"{redis.RedisOptions.resp2()!r}".contains("password: nil"))

    let server = tls.TlsServerConfig.fromPem(certPem: "C", keyPem: "hunter2")
    let client = tls.TlsClientConfig.defaultWebpki().withClientIdentity(certPem: "C", keyPem: "hunter2")
    hidden(f"{server!r}")
    hidden(f"{tls.TlsAcceptor(config: server)!r}")
    hidden(f"{client!r}")
    hidden(f"{tls.TlsConnector(config: client)!r}")
    hidden(f"{tls.SelfSignedIdentity(certPem: "C", keyPem: "hunter2")!r}")
    hidden(f"{websocket.Options(tlsConfig: .some(client))!r}")
    precondition(f"{tls.TlsClientConfig.defaultWebpki()!r}".contains("clientKeyPem: \"\""))

    let policy = connections.WireTlsPolicy.verified(serverName: "db", config: .some(client))
    let my = mysql.MySqlConfig.connect(host: "db", port: 3306, user: "app", password: "hunter2", database: "birds")
    let pg = postgres.PostgresConfig.connect(host: "db", port: 5432, user: "app", password: "hunter2", database: "birds")
    hidden(f"{my!r}")
    hidden(f"{pg!r}")
    print(f"{policy!r}")
    print(f"{pg!r}")
}
"#,
        true,
        r#"WireTlsPolicy(mode: WireTlsMode.require, serverName: "db")
PostgresConfig(host: "db", port: 5432, user: "app", password: [REDACTED], database: "birds", tls: WireTlsPolicy(mode: WireTlsMode.disable, serverName: ""))
"#,
        "",
    );
}

#[test]
fn text_that_a_library_can_parse_survives_a_round_trip() {
    check(
        "text_round_trips",
        r#"
import asn1
import bignum
import datetime
import http
import io
import ip
import log
import trace
import uri
import uuid

func same<T: Display & Equatable, E: Display>(_ text: String, _ parse: (String) -> Result<T, E>) {
    match parse(text) {
        case let .ok(value) => {
            if parse(f"{value}").ok() != .some(value) { print(f"{text} became {value}") }
        }
        case let .err(error) => print(f"{text}: {error}")
    }
}

func main() {
    for text in ["2024-02-29", "0001-01-01"] { same(text) { s in datetime.CivilDate.parseIso(s) } }
    for text in ["23:59:59", "01:02:03.000000004"] { same(text) { s in datetime.CivilTime.parseIso(s) } }
    same("2024-02-29T01:02:03.5") { s in datetime.CivilDateTime.parseIso(s) }
    for text in ["1970-01-01T00:00:00Z", "2024-02-29T12:00:00.123456789+05:30"] {
        same(text) { s in datetime.Instant.parseRfc3339(s) }
    }
    for text in ["+05:30", "-08:00", "+00:00"] { same(text) { s in datetime.UtcOffset.parse(s) } }
    same("2024-07-01T12:00:00-04:00[America/New_York]") { s in datetime.Zoned.parseRfc9557(s) }
    same("America/New_York") { s in datetime.TimeZone.iana(s) }
    precondition(f"{datetime.TimeZone.utc()}" == "UTC")
    for text in ["0", "-123456789012345678901234567890"] { same(text) { s in bignum.BigInt.parse(s) } }
    same("123456789012345678901234567890") { s in bignum.BigUInt.parse(s) }
    for text in ["1.50", "-0.001", "1200"] { same(text) { s in bignum.BigDecimal.parse(s) } }
    for text in ["10.0.0.1", "::1", "2001:db8::ff"] { same(text) { s in ip.IpAddress.parse(s) } }
    for text in ["10.0.0.0/8", "2001:db8::/32"] { same(text) { s in ip.IpPrefix.parse(s) } }
    for text in ["10.0.0.1:80", "[::1]:443"] { same(text) { s in ip.SocketAddress.parse(s) } }
    for text in ["birds.example:80", "[::1]:443"] { same(text) { s in io.HostPort.parse(s) } }
    for text in ["https://birds.example/x?q=1", "http://[::1]:8080/"] { same(text) { s in http.Url.parse(s) } }
    for text in ["https://me:pw@birds.example:8443/x?q=1#top", "mailto:a@b"] { same(text) { s in uri.parse(s) } }
    same("f81d4fae-7dec-11d0-a765-00a0c91e6bf6") { s in uuid.Uuid.parse(s) }
    same("1.2.840.113549") { s in asn1.ObjectIdentifier.parse(s) }
    same("DELETE") { s in http.Method.parse(s) }
    same("4bf92f3577b34da6a3ce929d0e0e4736") { s in trace.TraceId.parseHex(s) }
    same("00f067aa0ba902b7") { s in trace.SpanId.parseHex(s) }
    let levels: [log.Level] = [.trace, .debug, .info, .warn, .error]
    for level in levels { precondition(log.Level.parse(f"{level}") == .some(level)) }
}
"#,
        true,
        "",
        "",
    );
}

#[test]
fn library_data_has_a_debug_form() {
    check(
        "library_data",
        r#"
import codec
import collections
import fs
import http
import iter
import math
import mem
import regex

func main() {
    let queue = collections.queueEnqueue(collections.queueFrom([1, 2]), 3)
    print(f"{queue!r} {collections.queueFrom([1, 2, 3])!r}")
    print(f"{collections.Pair(first: 1, second: "a")!r}")
    let either: collections.Either<Int, String> = .right("b")
    let side: iter.PairOrSide<Int, String> = .both(1, "c")
    print(f"{either!r} {side!r}")
    let ring: mem.RingBuffer<Int> = mem.makeRingBuffer(capacity: 2)
    precondition(mem.ringPushBack(ring, 4))
    print(f"{ring!r} {math.Modulus.of(7)!r} {fs.WriteMode.append!r}")
    print(f"{codec.CodecValue.record(["a": .integer(1)])!r}")
    print(f"{regex.RegexPart.exactly(2, [.digit])!r}")
    print(f"{http.MultipartForm.empty().field("bird", "heron")!r}")
}
"#,
        true,
        r#"Queue([1, 2, 3]) Queue([1, 2, 3])
Pair(first: 1, second: "a")
Either.right("b") PairOrSide.both(1, "c")
RingBuffer([4]) some(Modulus(value: 7)) WriteMode.append
CodecValue.record(["a": CodecValue.integer(1)])
RegexPart.exactly(2, [RegexPart.digit])
MultipartForm(parts: [FormPart.field("bird", "heron")])
"#,
        "",
    );
}
