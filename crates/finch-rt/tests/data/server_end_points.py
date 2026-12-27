#!/usr/bin/env python3
"""Make server_end_points.txt, the certificates for the tests of `server_end_point.rs`.

Each line has a name, the value of tls-server-end-point in hex, and a certificate as
base64 of its DER. OpenSSL 3 signs, and hashlib computes the value with the hash that
RFC 5929 asks for. The keys are thrown away. An algorithm without a value has `-`.

  python3 -I crates/finch-rt/tests/data/server_end_points.py
"""

import base64
import hashlib
from pathlib import Path
import subprocess
import tempfile

RSA, EC, ED = "rsa", "ec", "ed25519"
PSS = ["-sigopt", "rsa_padding_mode:pss", "-sigopt", "rsa_pss_saltlen:-1"]
# Name, key of the authority, arguments that choose the signature, hash of RFC 5929.
CASES = [
    ("rsa-md5", RSA, ["-md5"], "sha256"),
    ("rsa-sha1", RSA, ["-sha1"], "sha256"),
    ("rsa-sha224", RSA, ["-sha224"], "sha224"),
    ("rsa-sha256", RSA, ["-sha256"], "sha256"),
    ("rsa-sha384", RSA, ["-sha384"], "sha384"),
    ("rsa-sha512", RSA, ["-sha512"], "sha512"),
    ("pss-sha1", RSA, ["-sha1", *PSS], "sha256"),
    ("pss-sha256", RSA, ["-sha256", *PSS], "sha256"),
    ("pss-sha384", RSA, ["-sha384", *PSS], "sha384"),
    ("pss-sha512", RSA, ["-sha512", *PSS], "sha512"),
    ("pss-mixed", RSA, ["-sha256", *PSS, "-sigopt", "rsa_mgf1_md:sha512"], None),
    ("ecdsa-sha1", EC, ["-sha1"], "sha256"),
    ("ecdsa-sha224", EC, ["-sha224"], "sha224"),
    ("ecdsa-sha256", EC, ["-sha256"], "sha256"),
    ("ecdsa-sha384", EC, ["-sha384"], "sha384"),
    ("ecdsa-sha512", EC, ["-sha512"], "sha512"),
    ("ed25519", ED, [], None),
]
KEYS = {
    RSA: ["-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048"],
    EC: ["-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256"],
    ED: ["-algorithm", "ED25519"],
}


def main():
    lines = []
    with tempfile.TemporaryDirectory() as folder:

        def openssl(*args):
            return subprocess.run(["openssl", *args], cwd=folder, check=True, capture_output=True).stdout

        for name, options in KEYS.items():
            openssl("genpkey", *options, "-out", f"{name}.key")
        for name, key, signature, digest in CASES:
            der = openssl("req", "-x509", "-new", "-key", f"{key}.key", "-subj", "/CN=db.example",
                          "-days", "36500", "-outform", "DER", *signature)
            value = hashlib.new(digest, der).hexdigest() if digest else "-"
            lines.append(f"{name} {value} {base64.b64encode(der).decode()}\n")
    Path(__file__).with_suffix(".txt").write_text("".join(lines))


if __name__ == "__main__":
    main()
