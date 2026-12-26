#!/usr/bin/env python3
"""Compare the database drivers of Finch with those of Rust and Node. Linux only.

  run.py build   --work DIR                    build the three programs in DIR
  run.py measure --work DIR --server postgres  measure, and append to DIR/postgres.jsonl
  run.py table   --work DIR --server postgres  print the medians of that file

Every measurement is a process of its own, and the drivers take turns within a round. The
client gets the cores of --client-cpus and the server those of --server-cpus. The server runs
in a container that this script starts and removes. It listens only on 127.0.0.1, without the
address translation of Docker. Its data and the SQLite file are in memory, so that the disk does
not decide. A round starts only below a load of 1.

A core that is often idle runs at a low clock, so the same work costs it several times as much
CPU time. This makes the calls of few callers look alike. --steady keeps the clocks up with a
spinner at idle priority for each group of cores that share a clock.
"""

import argparse
import json
import os
from pathlib import Path
import secrets
import shutil
import socket
import sqlite3
import statistics
import subprocess
import sys
import tempfile
import time

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
PASSWORD = "pw" + secrets.token_hex(12)
NAME = f"finch-speed-{secrets.token_hex(4)}"
POOL = 16
ITEMS = 100_000

DRIVERS = {
    "postgres": ["finch", "tokio-postgres", "sqlx", "pg"],
    "mysql": ["finch", "mysql_async", "sqlx", "mysql2"],
    "sqlite": ["finch", "rusqlite", "sqlx", "better-sqlite3"],
    "redis": ["finch", "finch-one", "redis-rs", "redis-rs-pool", "ioredis"],
}
NODE = {"pg", "mysql2", "better-sqlite3", "ioredis"}
FINCH = {"finch", "finch-one"}
SQL_WORK = {
    "one": [1, 8, 64, 1000], "hundred": [1, 8, 64, 1000], "stream": [1, 8], "insert": [1, 8, 64, 1000],
    "transaction": [1, 8, 64, 1000], "batch": [1, 8, 64], "echo": [1, 8, 64], "connect": [1, 8, 64],
}
REDIS_WORK = {
    "get": [1, 8, 64, 1000], "set": [1, 8, 64, 1000], "incr": [64], "hgetall": [1, 8, 64], "pipeline": [1, 8, 64],
    "echo": [1, 8, 64], "connect": [1, 8, 64],
}
WRITES = {"insert", "transaction", "batch"}
# Exactly 500 connections for each driver and round.
CONNECTIONS = {1: 100, 8: 200, 64: 200}

TABLES = {
    "postgres": f"""
CREATE TABLE items (id BIGINT PRIMARY KEY, name TEXT NOT NULL, qty INT NOT NULL, price DOUBLE PRECISION NOT NULL, note TEXT NOT NULL);
INSERT INTO items SELECT g, 'item-' || lpad(g::text, 8, '0'), g * 7 % 1000, g * 0.25, lpad(to_hex(g), 32, '0') FROM generate_series(1, {ITEMS}) g;
CREATE TABLE sink (id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, n BIGINT NOT NULL, name TEXT NOT NULL, price DOUBLE PRECISION NOT NULL);
VACUUM ANALYZE items;""",
    "mysql": f"""
SET SESSION cte_max_recursion_depth = {ITEMS};
CREATE TABLE items (id BIGINT PRIMARY KEY, name VARCHAR(64) NOT NULL, qty INT NOT NULL, price DOUBLE NOT NULL, note VARCHAR(64) NOT NULL);
INSERT INTO items WITH RECURSIVE g (id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM g WHERE id < {ITEMS})
  SELECT id, concat('item-', lpad(id, 8, '0')), id * 7 % 1000, id * 0.25, lpad(lower(hex(id)), 32, '0') FROM g;
CREATE TABLE sink (id BIGINT AUTO_INCREMENT PRIMARY KEY, n BIGINT NOT NULL, name VARCHAR(64) NOT NULL, price DOUBLE NOT NULL);
ANALYZE TABLE items;""",
    "sqlite": f"""
PRAGMA journal_mode = WAL;
CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL, qty INTEGER NOT NULL, price REAL NOT NULL, note TEXT NOT NULL);
INSERT INTO items WITH RECURSIVE g (id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM g WHERE id < {ITEMS})
  SELECT id, printf('item-%08d', id), id * 7 % 1000, id * 0.25, printf('%032x', id) FROM g;
CREATE TABLE sink (id INTEGER PRIMARY KEY, n INTEGER NOT NULL, name TEXT NOT NULL, price REAL NOT NULL);
ANALYZE;""",
    "redis": """
for i = 0, 99 do
  redis.call('SET', 'k:' .. i, string.format('value-%010d', i))
  redis.call('HSET', 'hash', 'f' .. i, string.format('value-%010d', i))
end
return 'OK'""",
}


def say(text):
    print(text, file=sys.stderr, flush=True)


def run(*command, **options):
    done = subprocess.run([str(part) for part in command], capture_output=True, text=True, **options)
    if done.returncode:
        raise SystemExit(f"{command[0]} {command[1]} failed:\n{done.stdout[-3000:]}{done.stderr[-3000:]}")
    return done.stdout


def free_port():
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


class Server:
    """A database with the test data, on some cores."""

    def __init__(self, kind, cpus):
        self.kind, self.port, self.file, self.folder = kind, 0, "", None
        if kind == "sqlite":
            self.folder = tempfile.mkdtemp(prefix="finch-speed-", dir="/dev/shm")
            self.file = f"{self.folder}/bench.db"
            with sqlite3.connect(self.file) as db:
                db.executescript(TABLES[kind])
            db.close()
            self.version = f"SQLite {sqlite3.sqlite_version} (the library of the system)"
            return
        self.port = free_port()
        image, environment, data, arguments = {
            "postgres": ("postgres:19.0-alpine", ["POSTGRES_USER=bench", "POSTGRES_DB=bench", f"POSTGRES_PASSWORD={PASSWORD}"],
                         "/var/lib/postgresql",
                         ["-c", "listen_addresses=127.0.0.1", "-c", f"port={self.port}", "-c", "max_connections=200",
                          "-c", "shared_buffers=512MB"]),
            "mysql": ("mysql:8.4.13", ["MYSQL_USER=bench", "MYSQL_DATABASE=bench", f"MYSQL_PASSWORD={PASSWORD}", f"MYSQL_ROOT_PASSWORD={PASSWORD}"],
                      "/var/lib/mysql",
                      ["--bind-address=127.0.0.1", f"--port={self.port}", "--mysqlx=OFF", "--max-connections=200",
                       "--max-allowed-packet=256M", "--innodb-buffer-pool-size=1G", "--skip-log-bin"]),
            "redis": ("redis:8.12.2-alpine", [], "/data",
                      ["redis-server", "--bind", "127.0.0.1", "--port", str(self.port), "--save", "", "--appendonly", "no",
                       "--maxclients", "2000", "--requirepass", PASSWORD]),
        }[kind]
        self.version = image
        command = ["docker", "run", "-d", "--name", NAME, "--network", "host", "--cpuset-cpus", cpus, "--tmpfs", data]
        for pair in environment:
            command += ["-e", pair]
        try:
            run(*command, image, *arguments)
            self.wait()
            if kind == "redis":
                self.ask("EVAL", TABLES[kind], "0")
            else:
                self.ask(TABLES[kind])
        except BaseException:
            self.remove()
            raise

    def client(self, *arguments):
        tool = {
            "postgres": ["psql", "-h", "127.0.0.1", "-p", self.port, "-U", "bench", "-XAtq", "-v", "ON_ERROR_STOP=1", "-c"],
            # Its login over TLS also lets the server remember the password, and the drivers need that.
            "mysql": ["mysql", "-h127.0.0.1", f"-P{self.port}", "-ubench", "bench", "-NB", "-e"],
            "redis": ["redis-cli", "--no-auth-warning", "-p", self.port],
        }[self.kind]
        secret = {"postgres": "PGPASSWORD", "mysql": "MYSQL_PWD", "redis": "REDISCLI_AUTH"}[self.kind]
        return ["docker", "exec", "-e", f"{secret}={PASSWORD}", NAME, *map(str, tool), *arguments]

    def ask(self, *arguments):
        if self.kind == "postgres":
            # VACUUM cannot be in a group of statements.
            for text in filter(str.strip, arguments[0].split(";")):
                run(*self.client(text))
        else:
            run(*self.client(*arguments))

    def wait(self):
        end = time.monotonic() + 120
        question = "PING" if self.kind == "redis" else "SELECT 1"
        while time.monotonic() < end:
            if subprocess.run(self.client(question), capture_output=True).returncode == 0:
                return
            time.sleep(0.5)
        raise SystemExit(f"{self.version} is not ready:\n{run('docker', 'logs', '--tail', '30', NAME)}")

    def clear(self):
        """Every measurement of writes starts with an empty table."""
        if self.kind == "sqlite":
            db = sqlite3.connect(self.file, isolation_level=None)
            db.execute("DELETE FROM sink")
            db.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchall()
            db.close()
        else:
            self.ask("TRUNCATE TABLE sink")

    def remove(self):
        if self.folder:
            shutil.rmtree(self.folder)
        else:
            # -v removes the volumes that the image declares and nobody else uses.
            subprocess.run(["docker", "rm", "-f", "-v", NAME], capture_output=True)


def program(work, driver):
    if driver in NODE:
        return ["node", str(work / "node/main.mjs")]
    return [str(work / ("finch" if driver in FINCH else "rust"))]


def measure_one(options, server, driver, work, callers):
    if work in WRITES:
        server.clear()
    settings = {
        "SERVER": server.kind, "DRIVER": driver, "WORK": work, "CALLERS": callers, "POOL": POOL,
        "MILLIS": options.millis, "CALLS": CONNECTIONS[callers] if work == "connect" else 0,
        "HOST": "127.0.0.1", "PORT": server.port, "PASSWORD": PASSWORD, "FILE": server.file,
    }
    environment = {**os.environ, **{f"BENCH_{key}": str(value) for key, value in settings.items()}}
    result = {"driver": driver, "work": work, "callers": callers}
    try:
        done = subprocess.run(["taskset", "-c", options.client_cpus, *options.before.split(), *program(options.work, driver)],
                              env=environment, capture_output=True, text=True, timeout=60)
    except subprocess.TimeoutExpired as slow:
        return {**result, "error": f"no answer after 60 s: {(slow.stderr or b'')[-300:]!r}"}
    lines = [line for line in done.stdout.splitlines() if line.startswith("result ")]
    if done.returncode or len(lines) != 1:
        return {**result, "error": f"status {done.returncode}: {(done.stdout + done.stderr)[-600:]}"}
    if options.before:
        say(done.stderr)
    result.update((key, int(value)) for key, value in (pair.split("=") for pair in lines[0].split()[1:]))
    return result


def cpu_list(text):
    parts = [[int(end) for end in part.split("-")] for part in text.replace(" ", ",").split(",") if part.strip()]
    return {cpu for part in parts for cpu in range(part[0], part[-1] + 1)}


def spinners(cpus):
    """Keeps up the clock of every group of cores that share one. Real work goes first."""
    groups = [cpu_list(file.read_text()) & cpus for file in Path("/sys/devices/system/cpu/cpufreq").glob("policy*/related_cpus")]
    return [subprocess.Popen(["chrt", "-i", "0", "taskset", "-c", str(max(group)), sys.executable, "-c", "while True: pass"])
            for group in groups if group]


def wait_until_quiet(limit):
    begin = time.monotonic()
    while os.getloadavg()[0] >= limit:
        if time.monotonic() - begin > 1800:
            raise SystemExit("the machine stays busy")
        time.sleep(5)
    return os.getloadavg()[0]


def measure(options):
    drivers = [d for d in DRIVERS[options.server] if not options.drivers or d in options.drivers.split(",")]
    table = REDIS_WORK if options.server == "redis" else SQL_WORK
    cells = [(work, callers) for work, counts in table.items() for callers in counts
             if (not options.only or work in options.only.split(","))
             and (not options.callers or str(callers) in options.callers.split(","))]
    server = Server(options.server, options.server_cpus)
    say(server.version)
    spinning = spinners(cpu_list(options.client_cpus) | cpu_list(options.server_cpus)) if options.steady else []
    try:
        with open(options.output or options.work / f"{options.server}.jsonl", "a") as out:
            for number in range(options.rounds):
                before = wait_until_quiet(1 + len(spinning)) if not options.now else os.getloadavg()[0]
                begin, failed = time.monotonic(), 0
                for at, (work, callers) in enumerate(cells):
                    turn = (number + at) % len(drivers)
                    for driver in drivers[turn:] + drivers[:turn]:
                        # It is synchronous, so more callers would only be a loop.
                        if driver == "better-sqlite3" and callers > 1:
                            continue
                        result = measure_one(options, server, driver, work, callers)
                        if "error" in result:
                            failed += 1
                            say(f"FAILED {driver} {work} {callers}: {result['error']}")
                        out.write(json.dumps({"round": number, **result}) + "\n")
                        out.flush()
                say(f"round {number + 1}: {time.monotonic() - begin:.0f} s, load {before:.2f} before and "
                    f"{os.getloadavg()[0]:.2f} after, {failed} failed")
    finally:
        for spinner in spinning:
            spinner.kill()
        server.remove()


def build(options):
    work = options.work
    work.mkdir(parents=True, exist_ok=True)
    finch = options.finch or ROOT / "target/release/finch"
    say("Finch")
    run(finch, "build", "--release", "--manifest-path", HERE / "finch.toml", "--runtime-lib", finch.with_name("libfinch_rt.a"))
    shutil.copy2(HERE / "target/release/drivers", work / "finch")
    say("Rust")
    run("cargo", "build", "--release", "--locked", "--manifest-path", HERE / "rust/Cargo.toml", "--target-dir", work / "rust-target")
    shutil.copy2(work / "rust-target/release/drivers", work / "rust")
    say("Node")
    (work / "node").mkdir(exist_ok=True)
    for file in (HERE / "node").iterdir():
        if file.is_file():
            shutil.copy2(file, work / "node")
    run("npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund", cwd=work / "node")


def middle(rows, value):
    values = sorted(value(row) for row in rows)
    return statistics.median(values), values[0], values[-1]


def table(options):
    cells = {}
    for line in (options.output or options.work / f"{options.server}.jsonl").read_text().splitlines():
        row = json.loads(line)
        cells.setdefault((row["work"], row["callers"]), {}).setdefault(row["driver"], []).append(row)
    print("| Work | Callers | Driver | Calls/s | low to high | p50 µs | p99 µs | CPU µs/call | low to high | Peak MiB |")
    print("| --- | ---: | --- | ---: | --- | ---: | ---: | ---: | --- | ---: |")
    for (work, callers), drivers in cells.items():
        for driver in DRIVERS[options.server]:
            rows = [row for row in drivers.get(driver, []) if "error" not in row]
            wrong = len(drivers.get(driver, [])) - len(rows)
            if wrong:
                print(f"| {work} | {callers} | {driver} | {wrong} runs failed |")
            if not rows:
                continue
            rate = middle(rows, lambda row: row["calls"] * 1e6 / row["wall"])
            cpu = middle(rows, lambda row: row["cpu"] / row["calls"])
            print(f"| {work} | {callers} | {driver} | {show(rate[0])} | {show(rate[1])} to {show(rate[2])} | "
                  f"{show(middle(rows, lambda r: r['p50'])[0])} | {show(middle(rows, lambda r: r['p99'])[0])} | "
                  f"{show(cpu[0])} | {show(cpu[1])} to {show(cpu[2])} | {middle(rows, lambda r: r['peak'])[0] / 1024:.0f} |")


def show(number):
    return f"{number:,.0f}" if number >= 100 else f"{number:.1f}"


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("action", choices=["build", "measure", "table"])
    parser.add_argument("--work", type=Path, required=True, help="a folder for programs, packages and results")
    parser.add_argument("--server", choices=DRIVERS)
    parser.add_argument("--finch", type=Path, help="the finch command, with its runtime beside it")
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--millis", type=int, default=600, help="how long one measurement takes")
    parser.add_argument("--only", help="comma-separated kinds of work")
    parser.add_argument("--drivers", help="comma-separated drivers")
    parser.add_argument("--callers", help="comma-separated numbers of callers")
    parser.add_argument("--client-cpus", default="6-9")
    parser.add_argument("--server-cpus", default="2-5")
    parser.add_argument("--output", type=Path, help="a file for the results")
    parser.add_argument("--steady", action="store_true", help="keep the clocks of the cores up")
    parser.add_argument("--now", action="store_true", help="start also when the machine is busy, for a first look")
    parser.add_argument("--before", default="", help="a command around each program, such as 'strace -c -f'")
    options = parser.parse_args()
    if options.action != "build" and not options.server:
        parser.error("choose a --server")
    options.work = options.work.resolve()
    {"build": build, "measure": measure, "table": table}[options.action](options)


if __name__ == "__main__":
    main()
