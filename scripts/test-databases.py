#!/usr/bin/env python3
"""Run the SQL and Redis drivers against real servers.

Starts pinned official images with Docker, runs stress/databases against each
one at the same time and removes everything it started. Nothing else is
touched: every container has this run's own prefix and listens on 127.0.0.1.

  test-databases.py                          every server, and SQLite
  test-databases.py --only postgres-19,redis
  test-databases.py --only sqlite            needs no Docker
  test-databases.py --server postgres=postgresql://user:pw@127.0.0.1:5432/scratch
  test-databases.py --filter cancel          only the checks with this name

A server given with --server must allow what the checks do: they create and
drop their own tables, change server settings and end other sessions. Use one
that holds nothing else. Checks that need the test accounts, a certificate or
an independent client are reported as skipped.

The exit status is 0 only if every requested server was tested and passed. It
is 1 after a failure and 77 if a server was skipped, for example because
Docker is missing.
"""

import argparse
import concurrent.futures
import io
import os
from pathlib import Path
import secrets
import shutil
import signal
import socket
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
from urllib.parse import unquote, urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parent))
from postgres_tls_proxy import Proxy  # noqa: E402

ROOT = Path(__file__).resolve().parents[1]
PACKAGE = ROOT / "stress/databases"
SKIPPED = 77
# A password for this run only. It never leaves the containers.
PASSWORD = "pw-" + secrets.token_hex(12)
PREFIX = f"finch-db-{secrets.token_hex(4)}"
RUN_LIMIT = 900
START_LIMIT = 240

PG_HBA = """\
local   all all                  trust
host    all trust_user    all    trust
host    all clear_user    all    password
host    all md5_user      all    md5
hostssl all tls_user      all    scram-sha-256
hostssl all cert_user     all    cert
hostnossl all tls_user    all    reject
hostnossl all cert_user   all    reject
host    all all           all    scram-sha-256
"""

PG_INIT = f"""\
-- A flag on the command line could not be changed again.
ALTER SYSTEM SET ssl = on;
ALTER SYSTEM SET ssl_cert_file = '/finch/server.crt';
ALTER SYSTEM SET ssl_key_file = '/finch/server.key';
CREATE ROLE trust_user LOGIN;
CREATE ROLE clear_user LOGIN PASSWORD '{PASSWORD}';
CREATE ROLE tls_user LOGIN PASSWORD '{PASSWORD}';
CREATE ROLE cert_user LOGIN;
CREATE ROLE limited_user LOGIN PASSWORD '{PASSWORD}' CONNECTION LIMIT 2;
CREATE ROLE plain_user LOGIN PASSWORD '{PASSWORD}';
CREATE ROLE accent_user LOGIN PASSWORD U&'{PASSWORD}-u\\0308\\00AA\\00A0x';
SET password_encryption = 'md5';
CREATE ROLE md5_user LOGIN PASSWORD '{PASSWORD}';
CREATE DATABASE raw_bytes ENCODING 'SQL_ASCII' LC_COLLATE 'C' LC_CTYPE 'C' TEMPLATE template0;
"""

MYSQL_INIT = f"""\
CREATE USER 'empty_user'@'%' IDENTIFIED BY '';
CREATE USER 'tls_user'@'%' IDENTIFIED BY '{PASSWORD}' REQUIRE SSL;
CREATE USER 'cert_user'@'%' IDENTIFIED BY '{PASSWORD}' REQUIRE X509;
CREATE USER 'limited_user'@'%' IDENTIFIED BY '{PASSWORD}' WITH MAX_USER_CONNECTIONS 2;
CREATE USER 'plain_user'@'%' IDENTIFIED BY '{PASSWORD}';
GRANT USAGE ON *.* TO 'plain_user'@'%';
CREATE TABLE app.secret_rows (id INT);
GRANT INSERT ON app.secret_rows TO 'plain_user'@'%';
GRANT ALL ON app.* TO 'empty_user'@'%', 'tls_user'@'%', 'cert_user'@'%', 'limited_user'@'%';
"""
MYSQL_84 = f"""\
CREATE USER 'native_user'@'%' IDENTIFIED WITH mysql_native_password BY '{PASSWORD}';
CREATE USER 'sha256_user'@'%' IDENTIFIED WITH sha256_password BY '{PASSWORD}';
GRANT ALL ON app.* TO 'native_user'@'%', 'sha256_user'@'%';
"""
MARIADB = f"""\
INSTALL SONAME 'auth_ed25519';
CREATE USER 'native_user'@'%' IDENTIFIED VIA mysql_native_password USING PASSWORD('{PASSWORD}');
CREATE USER 'ed25519_user'@'%' IDENTIFIED VIA ed25519 USING PASSWORD('{PASSWORD}');
GRANT ALL ON app.* TO 'native_user'@'%', 'ed25519_user'@'%';
"""


class Server:
    """One pinned image and what it takes to start it."""

    def __init__(self, kind, image, port, *, args=(), env=None, files=None, uid=0,
                 ready=(), client=(), tls_port=None, tls=True, user="", database=""):
        self.kind, self.image, self.port = kind, image, port
        self.args, self.env, self.files = list(args), env or {}, files or {}
        self.uid, self.ready, self.client = uid, ready, client
        self.tls_port, self.tls, self.user, self.database = tls_port, tls, user, database


def postgres(version):
    return Server(
        "postgres", f"postgres:{version}-alpine", 5432, uid=70, user="postgres", database="app",
        args=["-c", "ssl_ca_file=/finch/ca.crt", "-c", "hba_file=/finch/pg_hba.conf",
              "-c", "max_connections=40", "-c", "fsync=off"],
        env={"POSTGRES_PASSWORD": PASSWORD, "POSTGRES_DB": "app"},
        files={"/finch/pg_hba.conf": PG_HBA, "/docker-entrypoint-initdb.d/finch.sql": PG_INIT},
        ready=["pg_isready", "-h", "127.0.0.1", "-U", "postgres"],
        client=["psql", "-U", "postgres", "-d", "app", "-XAtq", "-v", "ON_ERROR_STOP=1", "-c"],
    )


def mysql(image, extra, args, tool, tls=True):
    name = "MARIADB" if "mariadb" in image else "MYSQL"
    certs = ["--ssl-ca=/finch/ca.crt", "--ssl-cert=/finch/server.crt", "--ssl-key=/finch/server.key"] if tls else []
    # The client of MariaDB 11.8 insists on TLS unless it is told otherwise.
    plain = [] if tls else ["--skip-ssl"]
    return Server(
        "mysql", image, 3306, uid=999, tls=tls, user="root", database="app",
        # Some checks break hundreds of connections in a few seconds, and a slow host
        # needs a moment to free each of them.
        args=[*certs, "--max-allowed-packet=256M", "--max-connections=400", *args],
        env={f"{name}_ROOT_PASSWORD": PASSWORD, f"{name}_DATABASE": "app"},
        files={"/docker-entrypoint-initdb.d/finch.sql": MYSQL_INIT + extra},
        ready=["mariadb-admin" if tool == "mariadb" else "mysqladmin", "ping", "-h", "127.0.0.1", "--protocol=tcp", "-uroot", f"-p{PASSWORD}", *plain],
        client=[tool, "-uroot", f"-p{PASSWORD}", *plain, "-N", "-B", "--default-character-set=utf8mb4", "app", "-e"],
    )


def redis(image, tool):
    return Server(
        "redis", image, 6379, uid=999, tls_port=6380, user="default", database="0",
        args=[f"{tool}-server", "--port", "6379", "--tls-port", "6380", "--tls-cert-file", "/finch/server.crt",
              "--tls-key-file", "/finch/server.key", "--tls-ca-cert-file", "/finch/ca.crt", "--tls-auth-clients", "no",
              "--save", "", "--maxclients", "60", "--enable-debug-command", "yes",
              "--user", "default", "on", f">{PASSWORD}", "~*", "&*", "+@all",
              "--user", "reader", "on", f">{PASSWORD}", "~r:*", "resetchannels", "-@all", "+@read", "+@connection"],
        ready=[f"{tool}-cli", "--no-auth-warning", "-a", PASSWORD, "ping"],
        client=[f"{tool}-cli", "--no-auth-warning", "-a", PASSWORD],
    )


SERVERS = {
    "postgres-19": postgres("19.0"),
    "postgres-15": postgres("15.20"),
    "mysql-8.4": mysql("mysql:8.4.13", MYSQL_84, ["--mysql-native-password=ON"], "mysql"),
    "mariadb-11.8": mysql("mariadb:11.8.10", MARIADB, [], "mariadb"),
    # Only the connection checks for a server without TLS run here.
    "mariadb-no-tls": mysql("mariadb:11.8.10", MARIADB, ["--skip-ssl"], "mariadb", tls=False),
    "redis-8.12": redis("redis:8.12.2-alpine", "redis"),
    "valkey-9.2": redis("valkey/valkey:9.2.2-alpine", "valkey"),
}

# For db.example, and only for these checks. The openssl of macOS cannot make one.
ED25519_CRT = """\
-----BEGIN CERTIFICATE-----
MIIBMzCB5qADAgECAhQHWuLoZJb0smCU0P3nYoZZuHgv2jAFBgMrZXAwFTETMBEG
A1UEAwwKZGIuZXhhbXBsZTAgFw0yNjEyMjcxMzQ4MDdaGA8yMTI2MTIwMzEzNDgw
N1owFTETMBEGA1UEAwwKZGIuZXhhbXBsZTAqMAUGAytlcAMhAPvPtg70yvA0baOV
+TFTFYpmzhpKbPRY5ysuf9Y3tuZFo0YwRDAdBgNVHQ4EFgQUb0ypELRrbe2Ja739
h+VHZZ6E7FkwDAYDVR0TAQH/BAIwADAVBgNVHREEDjAMggpkYi5leGFtcGxlMAUG
AytlcANBAGxXzGYWyPrlqe2UGqpAXv7YOXcuSi3f/+P4FL3FsSGBCCR0Pn+Y3nS+
4TSCu7oyq80bV3NKUZQd3NtpEgp8lQ0=
-----END CERTIFICATE-----
"""
ED25519_KEY = """\
-----BEGIN PRIVATE KEY-----
MC4CAQAwBQYDK2VwBCIEIA2O6XNLa2iGJ49Vc/34Qk7tBR9NR5+2eDb8hVsZEL+r
-----END PRIVATE KEY-----
"""

say_lock = threading.Lock()


def say(text):
    with say_lock:
        print(text, flush=True)


def make_certificates(folder):
    """A certificate authority, a server for 127.0.0.1 and localhost, and a client."""

    def openssl(*args):
        done = subprocess.run(["openssl", *args], cwd=folder, capture_output=True, text=True)
        if done.returncode:
            raise RuntimeError(f"openssl {args[0]} failed:\n{done.stderr}")

    for name in ("ca", "other-ca"):
        (folder / "ca.cnf").write_text(
            "[req]\ndistinguished_name=dn\nx509_extensions=ext\nprompt=no\n[dn]\nCN=Finch test " + name +
            "\n[ext]\nbasicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\n")
        openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "3", "-config", "ca.cnf",
                "-keyout", f"{name}.key", "-out", f"{name}.crt")
    for name, common, usage in (("server", "localhost", "serverAuth"), ("client", "cert_user", "clientAuth")):
        (folder / "leaf.ext").write_text(
            f"basicConstraints=CA:FALSE\nextendedKeyUsage={usage}\nsubjectAltName=DNS:localhost,IP:127.0.0.1\n")
        openssl("req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", f"/CN={common}",
                "-keyout", f"{name}.key", "-out", f"{name}.csr")
        openssl("x509", "-req", "-in", f"{name}.csr", "-CA", "ca.crt", "-CAkey", "ca.key", "-CAcreateserial",
                "-days", "3", "-extfile", "leaf.ext", "-out", f"{name}.crt")
    # Certificates of the server whose signatures name other hashes, or none.
    leaf = ("-days", "3", "-extfile", "server.ext")
    (folder / "server.ext").write_text(
        "basicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:localhost,IP:127.0.0.1\n")
    pss = ("-sigopt", "rsa_padding_mode:pss", "-sigopt", "rsa_pss_saltlen:-1")
    for name, signature in (("server-sha384", ("-sha384",)), ("server-pss", ("-sha256", *pss)), ("proxy", ())):
        shutil.copy(folder / "server.key", folder / f"{name}.key")
        openssl("x509", "-req", "-in", "server.csr", "-CA", "ca.crt", "-CAkey", "ca.key", "-CAcreateserial",
                *leaf, *signature, "-out", f"{name}.crt")
    openssl("genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256", "-out", "server-ecdsa.key")
    openssl("req", "-new", "-key", "server-ecdsa.key", "-subj", "/CN=localhost", "-out", "server-ecdsa.csr")
    openssl("x509", "-req", "-in", "server-ecdsa.csr", "-signkey", "server-ecdsa.key", *leaf, "-sha256", "-out", "server-ecdsa.crt")
    (folder / "server-ed25519.crt").write_text(ED25519_CRT)
    (folder / "server-ed25519.key").write_text(ED25519_KEY)


def free_port():
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


class Containers:
    """Everything this run started. `remove` is safe to call more than once."""

    def __init__(self, tool):
        self.tool, self.names, self.lock, self.stopping = tool, [], threading.Lock(), False

    def run(self, *args, **options):
        return subprocess.run([self.tool, *args], capture_output=True, text=True, **options)

    def start(self, name, server, certs):
        container = f"{PREFIX}-{name}"
        # Fixed host ports, so that a restart keeps the address.
        ports = {server.port: free_port()}
        if server.tls_port:
            ports[server.tls_port] = free_port()
        command = ["create", "--name", container, "--label", "finch-test-databases"]
        for inside, outside in ports.items():
            command += ["-p", f"127.0.0.1:{outside}:{inside}"]
        for key, value in server.env.items():
            command += ["-e", f"{key}={value}"]
        with self.lock:
            if self.stopping:
                raise RuntimeError("stopped")
            self.names.append(container)
        made = self.run(*command, server.image, *server.args)
        if made.returncode:
            raise RuntimeError(f"cannot create {server.image}: {made.stderr.strip()}")
        self.copy_files(container, server, certs)
        started = self.run("start", container)
        if started.returncode:
            raise RuntimeError(f"cannot start {server.image}: {started.stderr.strip()}")
        self.wait(container, server, ports[server.port])
        return container, ports

    def copy_files(self, container, server, certs):
        # A copied archive keeps the owner. PostgreSQL insists on it for its key.
        archive = io.BytesIO()
        with tarfile.open(fileobj=archive, mode="w") as tar:
            files = {path: text.encode() for path, text in server.files.items()}
            for path in [certs / "ca.crt", *certs.glob("server*.crt"), *certs.glob("server*.key")]:
                files[f"/finch/{path.name}"] = path.read_bytes()
            folder = tarfile.TarInfo("finch")
            folder.type, folder.mode = tarfile.DIRTYPE, 0o755
            tar.addfile(folder)
            for path, data in files.items():
                entry = tarfile.TarInfo(path.lstrip("/"))
                entry.size, entry.uid, entry.gid = len(data), server.uid, server.uid
                entry.mode = 0o600 if path.endswith(".key") else 0o644
                tar.addfile(entry, io.BytesIO(data))
        done = subprocess.run([self.tool, "cp", "-", f"{container}:/"], input=archive.getvalue(), capture_output=True)
        if done.returncode:
            raise RuntimeError(f"cannot copy files: {done.stderr.decode().strip()}")

    def wait(self, container, server, port):
        """Wait inside the container, then for the published port."""
        end = time.monotonic() + START_LIMIT
        problem = "it never answered"
        while time.monotonic() < end:
            if self.stopping:
                raise RuntimeError("stopped")
            state = self.run("inspect", "-f", "{{.State.Running}}", container).stdout.strip()
            if state != "true":
                break
            probe = self.run("exec", container, *server.ready)
            if probe.returncode == 0:
                try:
                    socket.create_connection(("127.0.0.1", port), timeout=1).close()
                    return
                except OSError as error:
                    problem = f"port {port}: {error}"
            else:
                problem = (probe.stdout + probe.stderr).strip()
            time.sleep(0.3)
        logs = self.run("logs", "--tail", "40", container)
        raise RuntimeError(f"{server.image} is not ready: {problem}\n{logs.stdout}{logs.stderr}")

    def remove(self):
        with self.lock:
            self.stopping = True
            names, self.names = self.names, []
        if names:
            # -v also removes the anonymous volumes that the images declare.
            self.run("rm", "-f", "-v", *names)


def test(binary, name, settings, processes):
    env = {key: value for key, value in os.environ.items() if not key.startswith("FINCH_DB_") or key == "FINCH_DB_FILTER"}
    env.update({f"FINCH_DB_{key}": str(value) for key, value in settings.items()})
    begin = time.monotonic()
    child = subprocess.Popen([binary], env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                             text=True, errors="replace")
    processes.append(child)
    timer = threading.Timer(RUN_LIMIT, child.kill)
    timer.start()
    counts, finished = {}, False
    try:
        for line in child.stdout:
            line = line.rstrip("\n")
            word = line.split(" ", 1)[0]
            if word in ("ok", "FAIL", "gap", "skip"):
                counts[word] = counts.get(word, 0) + 1
            finished = finished or word == "done"
            say(f"[{name}] {line}")
        code = child.wait()
    finally:
        timer.cancel()
    seconds = time.monotonic() - begin
    # The program ends with a summary. Without it, it died before the end.
    if not finished:
        say(f"[{name}] FAIL the program stopped early with status {code}")
        counts["FAIL"] = counts.get("FAIL", 0) + 1
    elif code and not counts.get("FAIL"):
        counts["FAIL"] = 1
    return counts, seconds


def parse_server(text):
    kind, _, address = text.partition("=")
    if kind not in ("postgres", "mysql", "redis") or not address:
        raise SystemExit(f"--server needs postgres=, mysql= or redis= and an address: {text}")
    url = urlsplit(address)
    port = url.port or {"postgres": 5432, "mysql": 3306, "redis": 6379}[kind]
    return f"{kind} at {url.hostname}:{port}", {
        "KIND": kind, "HOST": url.hostname or "127.0.0.1", "PORT": port,
        "USER": unquote(url.username or ""), "PASSWORD": unquote(url.password or ""),
        "NAME": url.path.lstrip("/"), "FULL": "",
    }


def build(options):
    finch = options.finch or ROOT / "target/release/finch"
    runtime = options.runtime_lib or Path(finch).with_name("libfinch_rt.a")
    if not Path(finch).is_file():
        raise SystemExit(f"{finch} is missing. Build it first:\n"
                         "cargo build --release --locked -p finch-pkg -p finchc -p finch-rt")
    command = [str(finch), "build", "--release", "--manifest-path", str(PACKAGE / "finch.toml"),
               "--runtime-lib", str(runtime)]
    done = subprocess.run(command, capture_output=True, text=True)
    if done.returncode:
        raise SystemExit(f"cannot build {PACKAGE}:\n{done.stdout}{done.stderr}")
    return PACKAGE / "target/release/databases"


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--only", help="comma-separated names: sqlite, " + ", ".join(SERVERS))
    parser.add_argument("--server", action="append", default=[], metavar="KIND=URL", help="test a running server")
    parser.add_argument("--filter", default="", help="run the checks whose name contains this text")
    parser.add_argument("--docker", default="docker", help="docker or podman")
    parser.add_argument("--finch", type=Path, help="the finch command to build with")
    parser.add_argument("--runtime-lib", type=Path)
    options = parser.parse_args()

    known = ["sqlite", *SERVERS]
    names = known if not options.only and not options.server else [n for n in (options.only or "").split(",") if n]
    # `redis` stands for `redis-8.12`, and `postgres` for both versions.
    chosen = []
    for name in names:
        found = [n for n in known if n == name or n.startswith(name + "-")]
        if not found:
            parser.error(f"unknown server {name}. Choose from {', '.join(known)}")
        chosen += [n for n in found if n not in chosen]

    begin = time.monotonic()
    binary = build(options)
    os.environ["FINCH_DB_FILTER"] = options.filter
    results, skipped, processes = {}, {}, []
    containers = Containers(options.docker)

    def stop(signum, _frame):
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGHUP, stop)

    with tempfile.TemporaryDirectory(prefix="finch-db-") as folder:
        certs = Path(folder)
        wanted = [n for n in chosen if n != "sqlite"]
        if wanted:
            reason = None
            if shutil.which(options.docker) is None:
                reason = f"{options.docker} is not installed"
            else:
                info = containers.run("info")
                if info.returncode:
                    reason = f"{options.docker} is not running: {info.stderr.strip().splitlines()[-1:]}"
            if reason:
                skipped = {name: reason for name in wanted}
                wanted = []
            else:
                make_certificates(certs)

        def run_container(name):
            server = SERVERS[name]
            if containers.run("image", "inspect", server.image).returncode:
                say(f"[{name}] pulling {server.image}")
                pulled = containers.run("pull", "-q", server.image)
                if pulled.returncode:
                    raise RuntimeError(f"cannot pull {server.image}: {pulled.stderr.strip()}")
            container, ports = containers.start(name, server, certs)
            settings = {
                "KIND": server.kind, "HOST": "127.0.0.1", "PORT": ports[server.port],
                "USER": server.user, "PASSWORD": PASSWORD, "NAME": server.database,
                "FULL": "yes" if server.tls else "no-tls", "CERTS": certs,
                "TLS_PORT": ports.get(server.tls_port, ports[server.port]),
                "DOCKER": options.docker, "CONTAINER": container,
                "CLIENT": "\n".join(server.client),
            }
            if server.kind != "postgres":
                return test(binary, name, settings, processes)
            own = certs / name
            own.mkdir()
            for path in certs.glob("*.crt"):
                shutil.copy(path, own)
            shutil.copy(certs / "client.key", own)
            settings["CERTS"] = own
            port, record = ports[server.port], own / "proxies.txt"
            proxies = [
                Proxy("OWN", certs / "server.crt", certs / "server.key", port, record),
                Proxy("OTHER", certs / "proxy.crt", certs / "proxy.key", port, record),
                Proxy("STRIP", certs / "proxy.crt", certs / "proxy.key", port, record, strips=True),
            ]
            settings.update({f"PROXY_{proxy.name}": proxy.address for proxy in proxies})
            try:
                return test(binary, name, settings, processes)
            finally:
                for proxy in proxies:
                    proxy.close()

        try:
            with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
                jobs = {}
                if "sqlite" in chosen:
                    jobs[pool.submit(test, binary, "sqlite", {"KIND": "sqlite", "FOLDER": folder}, processes)] = "sqlite"
                for text in options.server:
                    label, settings = parse_server(text)
                    jobs[pool.submit(test, binary, label, settings, processes)] = label
                for name in wanted:
                    jobs[pool.submit(run_container, name)] = name
                try:
                    for job in concurrent.futures.as_completed(jobs):
                        name = jobs[job]
                        try:
                            results[name] = job.result()
                        except RuntimeError as error:
                            say(f"[{name}] FAIL {error}")
                            results[name] = ({"FAIL": 1}, 0.0)
                except KeyboardInterrupt:
                    # Unblock the workers, which wait for these.
                    for child in processes:
                        child.kill()
                    containers.remove()
                    raise
        except KeyboardInterrupt:
            print("stopped", file=sys.stderr)
            return 130
        finally:
            containers.remove()

    print(f"\n{'server':<24}{'ok':>5}{'failed':>8}{'gaps':>6}{'skipped':>9}{'seconds':>9}")
    for name, (counts, seconds) in sorted(results.items()):
        print(f"{name:<24}{counts.get('ok', 0):>5}{counts.get('FAIL', 0):>8}{counts.get('gap', 0):>6}"
              f"{counts.get('skip', 0):>9}{seconds:>9.1f}")
    for name, reason in skipped.items():
        print(f"SKIPPED {name}: {reason}")
    print(f"{time.monotonic() - begin:.0f} seconds in all")
    if any(counts.get("FAIL") for counts, _ in results.values()):
        return 1
    if skipped or not results:
        print("Not every server was tested.")
        return SKIPPED
    if not any(counts.get("ok") for counts, _ in results.values()):
        print("No check ran.")
        return SKIPPED
    return 0


if __name__ == "__main__":
    sys.exit(main())
