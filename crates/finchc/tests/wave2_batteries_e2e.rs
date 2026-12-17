#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! End-to-end native integration tests for all Wave 2 batteries-included stdlib
//! modules (`datetime`, `fs`, `tempfile`, `watch`, `hash`, `crypto`, `compress`,
//! `regex`, `io/transport.finch`, `tls`, `http`, `sql`, `sqlite`, `postgres`,
//! `mysql`, `redis`, `process`, plus Wave 2-upgraded `bytes`, `bignum`, `mem`,
//! and `core/math`).
//!
//! Verifies that:
//! 1. Every Wave 2 and upgraded stdlib module's native `@Test` suite compiles,
//!    MIR-verifies, links against `libfinch_rt.a`, and passes 100% natively;
//! 2. A single standalone user binary compiled outside the workspace imports the
//!    entire batteries-included stdlib and executes a live end-to-end showcase:
//!    - Real TLS 1.3 loopback connection (`tls`) with ALPN `"h2"`,
//!    - Generic `Repository<DB: sql.SqlExecutor>` executing identically across
//!      `sqlite.SqlitePool` (real `libsqlite3`), `postgres.PostgresPool` (over a
//!      live SOCKS5 proxy + STARTTLS `SSLRequest` upgrade!), and
//!      `mysql.MySqlPool` (MySQL v10 prepared binary protocol),
//!    - Concurrent green-thread `redis.RedisPool` loopback RESP3 exchange,
//!    - Cross-platform `process` native OS pipeline + `MockProcessRunner`,
//!    - Jiff-style `datetime` (`Instant` -> `Zoned` in `"America/New_York"` + RFC 9557),
//!    - `crypto` (`ChaCha20Poly1305` + `Ed25519`), `hash` (`BLAKE3`/`SHA-256`),
//!      `compress` (`gzip`/`gunzip`), `regex`, `fs` (`MemFs` + `OsFs`) +
//!      `tempfile`, `http` (live loopback server + `Client`), `toml`, `asn1`,
//!      `encoding`, `bytes`, `bignum`, `mem`, `log`, `trace`, and `json`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

const WAVE2_STDLIB_FILES: &[(&str, usize)] = &[
    ("stdlib/datetime/datetime.finch", 25),
    ("stdlib/fs/fs.finch", 20),
    ("stdlib/tempfile/tempfile.finch", 15),
    ("stdlib/watch/watch.finch", 15),
    ("stdlib/hash/hash.finch", 20),
    ("stdlib/crypto/crypto.finch", 20),
    ("stdlib/compress/compress.finch", 15),
    ("stdlib/regex/regex.finch", 20),
    ("stdlib/io/transport.finch", 20),
    ("stdlib/tls/tls.finch", 12),
    ("stdlib/http/http.finch", 28),
    ("stdlib/sql/sql.finch", 20),
    ("stdlib/sqlite/sqlite.finch", 18),
    ("stdlib/postgres/postgres.finch", 16),
    ("stdlib/mysql/mysql.finch", 16),
    ("stdlib/redis/redis.finch", 20),
    ("stdlib/process/process.finch", 22),
    ("stdlib/bytes/bytes.finch", 22),
    ("stdlib/bignum/bignum.finch", 25),
    ("stdlib/mem/mem.finch", 22),
    ("stdlib/core/math.finch", 15),
];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn find_or_build_runtime_lib() -> PathBuf {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_finchc"));
    if let Some(target_profile_dir) = bin.parent() {
        let candidate = target_profile_dir.join("libfinch_rt.a");
        if candidate.is_file() {
            return candidate;
        }
    }
    let root = workspace_root();
    let debug_lib = root.join("target/debug/libfinch_rt.a");
    if debug_lib.is_file() {
        return debug_lib;
    }
    let status = Command::new("cargo")
        .args(["build", "-p", "finch-rt"])
        .current_dir(&root)
        .status()
        .expect("failed to build finch-rt staticlib");
    assert!(status.success(), "cargo build -p finch-rt failed");
    debug_lib
}

fn passed_count(stdout: &str) -> Option<usize> {
    let mut lines = stdout.lines().map(str::trim);
    while let Some(line) = lines.next() {
        if line == "tests passed:" {
            return lines.next().and_then(|n| n.parse().ok());
        }
    }
    None
}

#[test]
fn wave2_all_stdlib_suites_pass_natively() {
    let rt_lib = find_or_build_runtime_lib();
    let root = workspace_root();
    let mut total = 0usize;

    for &(rel_path, min_tests) in WAVE2_STDLIB_FILES {
        let file = root.join(rel_path);
        assert!(file.is_file(), "missing {}", file.display());
        let out = Command::new(env!("CARGO_BIN_EXE_finchc"))
            .args([
                "test",
                file.to_str().unwrap(),
                "--runtime-lib",
                rt_lib.to_str().unwrap(),
                "--no-cache",
            ])
            .current_dir(&root)
            .output()
            .expect("run finchc test");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "`finchc test {rel_path}` failed ({:?}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
            out.status
        );
        let passed = passed_count(&stdout).unwrap_or_else(|| {
            panic!(
                "no `tests passed:` summary for {rel_path}:\nstdout:\n{stdout}\nstderr:\n{stderr}"
            )
        });
        assert!(
            passed >= min_tests,
            "expected at least {min_tests} passing @Tests in {rel_path}, got {passed}"
        );
        total += passed;
    }

    assert!(total >= 450, "expected >= 450 Wave 2 @Tests, got {total}");
}

const SHOWCASE_PROGRAM: &str = r#"import io
import tasks
import sync
import tls
import http
import sql
import sqlite
import postgres
import mysql
import redis
import process
import datetime
import fs
import tempfile
import hash
import crypto
import compress
import regex
import toml
import asn1
import encoding
import bytes
import bignum
import mem
import log
import trace
import json

func strBytes(_ s: String) -> [UInt8] {
    return s.utf8.toArray()
}

// ---- Generic cross-database Repository<DB: sql.SqlExecutor> ----

struct UserRecord: Equatable, Debug, Encode, Decode {
    let id: Int
    let name: String
}

func decodeUser(_ row: sql.SqlRow) -> Result<UserRecord, sql.SqlError> {
    let id = row.int("id")?
    let name = row.text("name")?
    return .ok(UserRecord(id: id, name: name))
}

struct Repository<DB: sql.SqlExecutor> {
    let db: DB
}

impl<DB: sql.SqlExecutor> Repository<DB> {
    func findById(_ id: Int) -> Result<UserRecord, sql.SqlError> {
        return sql.queryOne(
            self.db,
            "SELECT id, name FROM users WHERE id = $1",
            params: [.int(id)],
            decodeRow: decodeUser
        )
    }
}

// ---- Minimal Loopback PostgreSQL v3 Responder (STARTTLS + Extended Query) ----

func pgFrame(_ tag: UInt8, _ payload: [UInt8]) -> [UInt8] {
    let w = bytes.ByteWriter.empty()
    w.writeU8(tag)
    w.writeU32BE(UInt32(payload.count + 4))
    w.writeBytes(payload)
    return w.toBytes()
}

func pgReadStartup(_ stream: sql.WireStream) -> Result<[UInt8], IOError> {
    let hdr = stream.readExact(4)?
    let r = bytes.ByteReader.fromBytes(hdr)
    let len = match r.readU32BE() {
        case let .ok(v) => Int(v)
        case .err(_) => -1
    }
    if len < 4 {
        return .err(.other("short pg startup"))
    }
    return stream.readExact(len - 4)
}

func serveOnePgStartTls(_ initial: sql.WireStream, sslKey: UInt8) {
    var stream = initial
    var first: [UInt8] = []
    match pgReadStartup(stream) {
        case let .ok(b) => {
            first = b
        }
        case .err(_) => {
            stream.close()
            return
        }
    }
    // Check 8-byte SSLRequest magic (80877103 = 0x04D2162F)
    if first.count == 4 && first[0] == 4 && first[1] == 210 && first[2] == 22 && first[3] == 47 {
        _ = stream.writeAll([83]) // 'S' accept STARTTLS
        match sql.XorWireUpgrader(key: sslKey).upgradeStream(stream, serverName: "pg-host") {
            case let .ok(upgraded) => {
                stream = upgraded
            }
            case .err(_) => {
                stream.close()
                return
            }
        }
        match pgReadStartup(stream) {
            case .ok(_) => {}
            case .err(_) => {
                stream.close()
                return
            }
        }
    }
    // AuthenticationOk + ReadyForQuery
    _ = stream.writeAll(pgFrame(82, [0, 0, 0, 0]))
    _ = stream.writeAll(pgFrame(90, [73]))

    var running = true
    while running {
        match stream.readExact(5) {
            case let .ok(hdr) => {
                let tag = hdr[0]
                let lr = bytes.ByteReader.fromBytes(hdr.slice(1..<5))
                let len = match lr.readU32BE() {
                    case let .ok(v) => Int(v)
                    case .err(_) => 4
                }
                if len > 4 {
                    _ = stream.readExact(len - 4)
                }
                if tag == 88 { // 'X' Terminate
                    running = false
                } else if tag == 83 { // 'S' Sync
                    _ = stream.writeAll(pgFrame(49, [])) // '1'
                    _ = stream.writeAll(pgFrame(50, [])) // '2'
                    let rd = bytes.ByteWriter.empty()
                    rd.writeU16BE(2)
                    _ = rd.writeCString("id")
                    rd.writeU32BE(0)
                    rd.writeU16BE(0)
                    rd.writeU32BE(20)
                    rd.writeU16BE(8)
                    rd.writeU32BE(0)
                    rd.writeU16BE(0)
                    _ = rd.writeCString("name")
                    rd.writeU32BE(0)
                    rd.writeU16BE(0)
                    rd.writeU32BE(25)
                    rd.writeU16BE(0)
                    rd.writeU32BE(0)
                    rd.writeU16BE(0)
                    _ = stream.writeAll(pgFrame(84, rd.toBytes())) // 'T'
                    let dr = bytes.ByteWriter.empty()
                    dr.writeU16BE(2)
                    dr.writeU32BE(2)
                    dr.writeBytes(strBytes("42"))
                    dr.writeU32BE(6)
                    dr.writeBytes(strBytes("Ada-PG"))
                    _ = stream.writeAll(pgFrame(68, dr.toBytes())) // 'D'
                    let cc = bytes.ByteWriter.empty()
                    _ = cc.writeCString("SELECT 1")
                    _ = stream.writeAll(pgFrame(67, cc.toBytes())) // 'C'
                    _ = stream.writeAll(pgFrame(90, [73])) // 'Z' 'I'
                }
            }
            case .err(_) => {
                running = false
            }
        }
    }
    stream.close()
}

// ---- Minimal Loopback MySQL v10 Responder (Prepared Binary Protocol) ----

func myWritePacket(_ stream: sql.WireStream, seq: UInt8, payload: [UInt8]) -> Result<Void, IOError> {
    let n = payload.count
    let hdr: [UInt8] = [
        UInt8(n & 255),
        UInt8((n >> 8) & 255),
        UInt8((n >> 16) & 255),
        seq,
    ]
    stream.writeAll(hdr)?
    return stream.writeAll(payload)
}

func myReadPacket(_ stream: sql.WireStream) -> Result<(UInt8, [UInt8]), IOError> {
    let hdr = stream.readExact(4)?
    let len = Int(hdr[0]) | (Int(hdr[1]) << 8) | (Int(hdr[2]) << 16)
    let payload = stream.readExact(len)?
    return .ok((hdr[3], payload))
}

func myLenStr(_ w: bytes.ByteWriter, _ text: String) {
    let raw = strBytes(text)
    w.writeU8(UInt8(raw.count))
    w.writeBytes(raw)
}

func myColDef(_ name: String, colType: UInt8) -> [UInt8] {
    let w = bytes.ByteWriter.empty()
    myLenStr(w, "def")
    myLenStr(w, "")
    myLenStr(w, "users")
    myLenStr(w, "users")
    myLenStr(w, name)
    myLenStr(w, name)
    w.writeU8(0x0C)
    w.writeU16LE(45)
    w.writeU32LE(255)
    w.writeU8(colType)
    w.writeU16LE(0)
    w.writeU8(0)
    w.writeU16LE(0)
    return w.toBytes()
}

func serveOneMySql(_ stream: sql.WireStream) {
    let hs = bytes.ByteWriter.empty()
    hs.writeU8(10)
    _ = hs.writeCString("8.0.36-finch")
    hs.writeU32LE(1)
    hs.writeBytes([1, 2, 3, 4, 5, 6, 7, 8])
    hs.writeU8(0)
    hs.writeU16LE(0xF7FF)
    hs.writeU8(45)
    hs.writeU16LE(2)
    hs.writeU16LE(0x0108)
    hs.writeU8(21)
    hs.writeBytes([0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
    hs.writeBytes([9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 0])
    _ = hs.writeCString("mysql_native_password")
    _ = myWritePacket(stream, seq: 0, payload: hs.toBytes())
    _ = myReadPacket(stream)
    _ = myWritePacket(stream, seq: 2, payload: [0x00, 0, 0, 2, 0, 0, 0])

    var running = true
    while running {
        match myReadPacket(stream) {
            case let .ok(pkt) => {
                if pkt.1.isEmpty {
                    running = false
                } else {
                    let cmd = pkt.1[0]
                    if cmd == 0x01 {
                        running = false
                    } else if cmd == 0x16 {
                        let ok = bytes.ByteWriter.empty()
                        ok.writeU8(0x00)
                        ok.writeU32LE(1)
                        ok.writeU16LE(0)
                        ok.writeU16LE(1)
                        ok.writeU8(0)
                        ok.writeU16LE(0)
                        _ = myWritePacket(stream, seq: 1, payload: ok.toBytes())
                        _ = myWritePacket(stream, seq: 2, payload: myColDef("?", colType: 0xFD))
                    } else if cmd == 0x17 {
                        _ = myWritePacket(stream, seq: 1, payload: [2])
                        _ = myWritePacket(stream, seq: 2, payload: myColDef("id", colType: 0x08))
                        _ = myWritePacket(stream, seq: 3, payload: myColDef("name", colType: 0xFD))
                        let row = bytes.ByteWriter.empty()
                        row.writeU8(0x00)
                        row.writeU8(0x00)
                        row.writeI64LE(42)
                        myLenStr(row, "Ada-MySQL")
                        _ = myWritePacket(stream, seq: 4, payload: row.toBytes())
                        _ = myWritePacket(stream, seq: 5, payload: [0xFE, 0, 0, 2, 0])
                    } else if cmd == 0x19 {
                        // no reply
                    } else {
                        running = false
                    }
                }
            }
            case .err(_) => {
                running = false
            }
        }
    }
    stream.close()
}

// ---- Showcase Driver ----

func runTlsShowcase() -> String {
    var result = "tls-err"
    match tls.SelfSignedIdentity.generate(["localhost", "127.0.0.1"]) {
        case let .err(e) => {
            result = "tls cert: \(e)"
        }
        case let .ok(identity) => {
            let serverCfg = tls.TlsServerConfig.fromIdentity(identity).withAlpn(["h2", "http/1.1"])
            let clientCfg = tls.TlsClientConfig.defaultWebpki()
                .withoutWebpkiRoots()
                .withRootCaPem(identity.certPem)
                .withAlpn(["h2", "http/1.1"])
            let ioRes: Result<String, IOError> = io.withListener("127.0.0.1:0", body: { listener in
                let addr = "127.0.0.1:\(listener.localPort())"
                return withScope { scope in
                    scope.spawn {
                        match listener.accept() {
                            case let .ok(sock) => {
                                let acceptor = tls.TlsAcceptor(config: serverCfg)
                                match acceptor.accept(sock) {
                                    case let .ok(srv) => {
                                        match srv.readExact(11) {
                                            case let .ok(req) => {
                                                _ = srv.writeAll(req)
                                            }
                                            case .err(_) => {}
                                        }
                                        srv.close()
                                    }
                                    case .err(_) => sock.close()
                                }
                            }
                            case .err(_) => {}
                        }
                    }
                    let connector = tls.TlsConnector(config: clientCfg)
                    match connector.connect(addr, serverName: "localhost") {
                        case let .ok(client) => {
                            let ver = client.negotiatedVersion()
                            let alpn = client.negotiatedAlpn() ?? "none"
                            let reply: Result<[UInt8], IOError> = match client.writeString("hello-tls13") {
                                case .ok(_) => client.readExact(11)
                                case let .err(e) => .err(e)
                            }
                            client.close()
                            match reply {
                                case let .ok(echoed) => {
                                    let text = redis.utf8String(echoed) ?? "bad"
                                    return .ok("\(ver)/\(alpn)/\(text)")
                                }
                                case let .err(e) => {
                                    return .err(e)
                                }
                            }
                        }
                        case let .err(e) => {
                            return .err(.other("tls connect: \(e)"))
                        }
                    }
                }
            })
            result = ioRes.unwrapOr("tls-io-err")
        }
    }
    return result
}

func runCrossDbShowcase() -> String {
    // 1. SQLite (real libsqlite3 via SqlitePool)
    let sqliteRes: Result<String, fs.FsError> = tempfile.withTempDir(prefix: "finch-w2-sql-", body: { dir in
        let dbPath = dir.childPath("app.sqlite")
        var name = "sqlite-err"
        match sqlite.SqlitePool.open(path: dbPath, maxConnections: 4) {
            case let .ok(pool) => {
                _ = sql.exec(pool, "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL)")
                _ = sql.exec(pool, "INSERT INTO users (id, name) VALUES ($1, $2)", params: [.int(42), .text("Ada-SQLite")])
                let repo = Repository(db: pool)
                match repo.findById(42) {
                    case let .ok(u) => {
                        name = u.name
                    }
                    case .err(_) => {}
                }
                pool.close()
            }
            case .err(_) => {}
        }
        return .ok(name)
    })
    let sqliteName = sqliteRes.unwrapOr("sqlite-tmp-err")

    // 2. PostgreSQL (SOCKS5 proxy + STARTTLS upgrade + PostgresPool)
    let pgNet = sql.MemoryNetwork.create()
    let pgUpstreamListener: sql.WireListener = .memory(pgNet.listen("pg-host:5432"))
    let socksListener: sql.WireListener = .memory(pgNet.listen("socks:1080"))
    let pgUpgrader: any sql.WireUpgrader & Send = sql.XorWireUpgrader(key: 0x5A)
    let pgCfg = postgres.PostgresConfig.connect(
        host: "pg-host",
        port: 5432,
        user: "app",
        password: "",
        database: "app"
    )
        .withDialer(sql.WireDialer.socks5(proxyAddr: "socks:1080", inner: sql.WireDialer.memory(pgNet)))
        .withTls(sql.WireTlsPolicy.require(pgUpgrader, serverName: "pg-host"))
    let pgPool = postgres.PostgresPool.create(pgCfg, maxConnections: 2)
    let pgName = withScope { scope in
        scope.spawn {
            sql.runSocks5Proxy(socksListener, upstream: sql.WireDialer.memory(pgNet), count: 1)
        }
        scope.spawn {
            match pgUpstreamListener.accept() {
                case let .ok(conn) => serveOnePgStartTls(conn, sslKey: 0x5A)
                case .err(_) => {}
            }
        }
        let repo = Repository(db: pgPool)
        let out = match repo.findById(42) {
            case let .ok(u) => u.name
            case let .err(e) => "pg-err:\(e)"
        }
        pgPool.close()
        return out
    }

    // 3. MySQL (MySQL v10 prepared binary protocol + MySqlPool)
    let myNet = sql.MemoryNetwork.create()
    let myListener: sql.WireListener = .memory(myNet.listen("my-host:3306"))
    let myCfg = mysql.MySqlConfig.connect(
        host: "my-host",
        port: 3306,
        user: "app",
        password: "",
        database: "app"
    )
        .withDialer(sql.WireDialer.memory(myNet))
    let myPool = mysql.MySqlPool.create(myCfg, maxConnections: 2)
    let myName = withScope { scope in
        scope.spawn {
            match myListener.accept() {
                case let .ok(conn) => serveOneMySql(conn)
                case .err(_) => {}
            }
        }
        let repo = Repository(db: myPool)
        let out = match repo.findById(42) {
            case let .ok(u) => u.name
            case let .err(e) => "my-err:\(e)"
        }
        myPool.close()
        return out
    }

    return "\(sqliteName)|\(pgName)|\(myName)"
}

func runRedisShowcase() -> Int {
    let hub = redis.MemoryHub.create()
    let engine = redis.KvEngine.create()
    let pool = redis.RedisPool.create(
        "redis:6379",
        options: redis.RedisOptions.resp3(),
        dialer: redis.RedisDialer.memory(hub),
        maxConnections: 4
    )
    return withScope { scope in
        scope.spawn {
            withScope { srvScope in
                var accepting = true
                while accepting {
                    match hub.accept() {
                        case let .ok(stream) => {
                            srvScope.spawn {
                                redis.serveRedisSession(stream, engine: engine, password: nil)
                            }
                        }
                        case .err(_) => {
                            accepting = false
                        }
                    }
                }
            }
        }
        withScope { workers in
            var k = 0
            while k < 4 {
                workers.spawn {
                    _ = pool.incrBy("hits", by: 10)
                }
                k += 1
            }
        }
        var finalVal = -1
        match pool.get("hits") {
            case let .ok(opt) => {
                if let v = opt {
                    finalVal = redis.parseDecimal(v) ?? -1
                }
            }
            case .err(_) => {}
        }
        pool.close()
        hub.close()
        return finalVal
    }
}

func runHttpShowcase() -> String {
    var result = "http-err"
    match io.Listener.bind("127.0.0.1:0") {
        case let .err(e) => {
            result = "http bind: \(e)"
        }
        case let .ok(listener) => {
            let port = listener.localPort()
            let url = "http://127.0.0.1:\(port)/hello"
            result = scoped {
                withScope { scope in
                    scope.spawn {
                        _ = http.serveOnce(listener, handler: { req in
                            http.Response.ok("hi:\(req.url)")
                        })
                    }
                    let client = http.clientWithTransport(http.GreenHttp1Transport.direct())
                    return match client.get(url) {
                        case let .ok(resp) => "\(resp.status):\(resp.text().unwrapOr(""))"
                        case let .err(e) => "http get: \(e)"
                    }
                }
            } onExit: {
                listener.close()
            }
        }
    }
    return result
}

func main() {
    // 1. Real TLS 1.3 loopback + ALPN h2
    print(runTlsShowcase())

    // 2. Same generic Repository<DB: sql.SqlExecutor> on SQLite + Postgres (SOCKS5+STARTTLS) + MySQL
    print(runCrossDbShowcase())

    // 3. Concurrent green-thread RedisPool (RESP3)
    print(runRedisShowcase())

    // 4. Cross-platform process pipeline
    let pipeOut = match process.pipeline([
        process.Command.new("printf").arg("finch-wave2"),
        process.Command.new("tr").args(["a-z", "A-Z"]),
    ]) {
        case let .ok(out) => out.stdoutTrimmed().unwrapOr("bad")
        case .err(_) => "proc-err"
    }
    print(pipeOut)

    // 5. Jiff-style datetime (Instant -> Zoned America/New_York + RFC 9557)
    let inst = datetime.Instant.fromEpochSeconds(1797520607)
    let nyZone = datetime.TimeZone.iana("America/New_York").unwrapOr(datetime.TimeZone.utc())
    let zoned = inst.inZone(nyZone)
    let ix = zoned.toRfc9557()
    let parsedIx = match datetime.Zoned.parseRfc9557(ix) {
        case let .ok(z) => z.instant == inst
        case .err(_) => false
    }
    print("\(ix)|\(parsedIx)")

    // 6. Crypto (ChaCha20-Poly1305 + Ed25519) & Hash (BLAKE3 + SHA-256)
    var cryptoOk = false
    match crypto.SymmetricKey.generate() {
        case let .ok(k) => {
            let cipher = crypto.ChaCha20Poly1305()
            match cipher.seal(key: k, plaintext: strBytes("secret-msg")) {
                case let .ok(ct) => {
                    match cipher.open(key: k, sealed: ct) {
                        case let .ok(pt) => {
                            cryptoOk = redis.utf8String(pt) == .some("secret-msg")
                        }
                        case .err(_) => {}
                    }
                }
                case .err(_) => {}
            }
        }
        case .err(_) => {}
    }
    var sigOk = false
    match crypto.Ed25519SigningKey.generate() {
        case let .ok(sk) => {
            let vk = sk.publicKey()
            match sk.sign(strBytes("finch")) {
                case let .ok(sig) => {
                    sigOk = vk.verify(message: strBytes("finch"), signature: sig)
                }
                case .err(_) => {}
            }
        }
        case .err(_) => {}
    }
    let b3 = hash.blake3Hex(strBytes("abc")).count
    let s256 = hash.sha256Hex(strBytes("abc")).count
    print("\(cryptoOk)|\(sigOk)|\(b3)|\(s256)")

    // 7. Compress (gzip/gunzip) & Regex
    var gzOk = false
    let sample = "hello finch batteries hello finch batteries"
    match compress.gzip(strBytes(sample)) {
        case let .ok(gz) => {
            match compress.gunzip(gz) {
                case let .ok(raw) => {
                    gzOk = redis.utf8String(raw) == .some(sample)
                }
                case .err(_) => {}
            }
        }
        case .err(_) => {}
    }
    var reOk = false
    match regex.Regex.compile("([a-z]+)-([0-9]+)") {
        case let .ok(re) => {
            match re.captures("release-2026") {
                case let .some(caps) => {
                    let g1 = match caps.get(1) {
                        case let .some(c) => c.text
                        case .none => ""
                    }
                    let g2 = match caps.get(2) {
                        case let .some(c) => c.text
                        case .none => ""
                    }
                    reOk = g1 == "release" && g2 == "2026"
                }
                case .none => {}
            }
        }
        case .err(_) => {}
    }
    print("\(gzOk)|\(reOk)")

    // 8. FS (MemFs + OsFs) & Tempfile
    let memFs = fs.MemFs.empty()
    _ = memFs.createDirAll("/cfg")
    _ = memFs.writeString("/cfg/app.toml", "port = 9090\n")
    let memRead = memFs.readString("/cfg/app.toml").unwrapOr("")
    let osRes: Result<String, fs.FsError> = tempfile.withTempDir(prefix: "finch-w2-fs-", body: { dir in
        let osFs = fs.OsFs()
        let p = dir.childPath("hello.txt")
        osFs.writeString(p, "os-ok")?
        return osFs.readString(p)
    })
    let osRead = osRes.unwrapOr("fs-err")
    print("\(memRead == "port = 9090\n")|\(osRead)")

    // 9. HTTP Server + Client
    print(runHttpShowcase())

    // 10. TOML, ASN.1, Encoding, Bytes (native Float64 bits), Bignum (num-bigint), Mem, Log, Trace, JSON
    let tomlOk = match toml.parse("[app]\nname = \"finch\"\n") {
        case .ok(_) => true
        case .err(_) => false
    }
    let oid = match asn1.ObjectIdentifier.parse("1.3.101.112") {
        case let .ok(o) => o.toString()
        case .err(_) => "bad"
    }
    let hex = encoding.encodeHex([0xCA, 0xFE])
    let fbits = (1.5).toBits()
    let fround = Float64.fromBits(fbits) == 1.5
    let bigOk = match bignum.BigInt.parse("123456789012345678901234567890") {
        case let .ok(n) => n.mul(bignum.BigInt.fromInt(2)).toString() == "246913578024691357802469135780"
        case .err(_) => false
    }
    let ctOk = mem.constantTimeEq([1, 2, 3], [1, 2, 3])
    let sink = log.MemorySink.create()
    let logger = log.makeLogger(sink: sink, target: "showcase")
    logger.info("ready")
    let tpOk = match trace.SpanContext.parseTraceparent("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01") {
        case .ok(_) => true
        case .err(_) => false
    }
    let j = json.encode(UserRecord(id: 7, name: "Ada")).unwrapOr("")
    print("\(tomlOk)|\(oid)|\(hex)|\(fround)|\(bigOk)|\(ctOk)|\(sink.count())|\(tpOk)|\(j)")
}
"#;

#[test]
fn wave2_full_batteries_showcase_binary_e2e() {
    let rt_lib = find_or_build_runtime_lib();
    let tmp = TempDir::new().expect("tempdir");
    let src_path = tmp.path().join("wave2_showcase.finch");
    let bin_path = tmp.path().join("wave2_showcase");
    fs::write(&src_path, SHOWCASE_PROGRAM).expect("write showcase");

    let build = Command::new(env!("CARGO_BIN_EXE_finchc"))
        .args([
            "build",
            src_path.to_str().unwrap(),
            "-o",
            bin_path.to_str().unwrap(),
            "--runtime-lib",
            rt_lib.to_str().unwrap(),
        ])
        .current_dir(tmp.path())
        .output()
        .expect("run finchc build");
    assert!(
        build.status.success(),
        "showcase build failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    let run = Command::new(&bin_path).output().expect("run showcase");
    let stdout = String::from_utf8_lossy(&run.stdout);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        run.status.success(),
        "showcase run failed ({:?}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
        run.status
    );

    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines,
        vec![
            "TLSv1.3/h2/hello-tls13",
            "Ada-SQLite|Ada-PG|Ada-MySQL",
            "40",
            "FINCH-WAVE2",
            "2026-12-17T10:16:47-05:00[America/New_York]|true",
            "true|true|64|64",
            "true|true",
            "true|os-ok",
            "200:hi:/hello",
            r#"true|1.3.101.112|cafe|true|true|true|1|true|{"id":7,"name":"Ada"}"#,
        ]
    );
}
