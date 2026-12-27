"""Somebody between a PostgreSQL client and its server, who ends TLS on both sides.

`test-databases.py` starts these to check channel binding. A proxy with the certificate of
the server sees what the client sends and changes nothing. One with another certificate is
the attack that channel binding exists for, and must never see an accepted login.

Each login becomes one line in the record: the name of the proxy, the SASL mechanism, the
start of its first message up to `,,` and the last word of the server, `accepted` or `refused`.
"""

import select
import socket
import ssl
import struct
import threading

SSL_REQUEST = struct.pack(">II", 8, 80877103)
PLUS = b"SCRAM-SHA-256-PLUS\0"


def exactly(link, count):
    data = b""
    while len(data) < count:
        more = link.recv(count - len(data))
        if not more:
            raise EOFError
        data += more
    return data


def message(link):
    head = exactly(link, 5)
    return head[:1], exactly(link, struct.unpack(">I", head[1:])[0] - 4)


def framed(tag, body):
    return tag + struct.pack(">I", len(body) + 4) + body


class Proxy:
    def __init__(self, name, certificate, key, port, record, strips=False):
        self.name, self.port, self.record, self.strips = name, port, record, strips
        self.context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        self.context.load_cert_chain(certificate, key)
        self.listener = socket.create_server(("127.0.0.1", 0))
        self.address = self.listener.getsockname()[1]
        threading.Thread(target=self.serve, daemon=True).start()

    def serve(self):
        while True:
            try:
                client, _ = self.listener.accept()
            except OSError:
                return
            threading.Thread(target=self.relay, args=(client,), daemon=True).start()

    def close(self):
        self.listener.close()

    def relay(self, plain):
        try:
            with plain, socket.create_connection(("127.0.0.1", self.port)) as raw:
                if exactly(plain, 8) != SSL_REQUEST:
                    return
                plain.sendall(b"S")
                raw.sendall(SSL_REQUEST)
                if exactly(raw, 1) != b"S":
                    return
                # The proxy has no reason to be careful about the server.
                trust = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
                trust.check_hostname, trust.verify_mode = False, ssl.CERT_NONE
                with self.context.wrap_socket(plain, server_side=True) as client, trust.wrap_socket(raw) as server:
                    self.login(client, server)
                    self.pump(client, server)
        except (EOFError, OSError):
            pass

    def login(self, client, server):
        size = exactly(client, 4)
        server.sendall(size + exactly(client, struct.unpack(">I", size)[0] - 4))
        shown = "none -"
        while True:
            tag, body = message(server)
            code = struct.unpack(">I", body[:4])[0] if tag == b"R" else None
            if code == 10 and self.strips:
                body = body.replace(PLUS, b"")
            if code == 0 or tag == b"E":
                with open(self.record, "a") as record:
                    record.write(f"{self.name} {shown} {'accepted' if code == 0 else 'refused'}\n")
            client.sendall(framed(tag, body))
            if code == 0:
                return
            if code in (10, 11):
                tag, body = message(client)
                if code == 10:
                    mechanism, _, rest = body.partition(b"\0")
                    shown = f"{mechanism.decode()} {rest[4:].partition(b',,')[0].decode()},,"
                server.sendall(framed(tag, body))

    def pump(self, client, server):
        while True:
            for link, other in ((client, server), (server, client)):
                if link.pending() or select.select([link], [], [], 0.01)[0]:
                    data = link.recv(65536)
                    if not data:
                        return
                    other.sendall(data)
