"""A fake Minecraft client for testing Weld's handshake with Weld Client (design, phase2 §3,
"Weld Client v1", step 5c) against a real woven SteelMC server.

It logs in offline (the server needs `online_mode = false` and `encryption = false`), goes
through configuration up to `weld:hello` and the ping, then plays one scenario: a plain client,
Weld Client with and without the content, a client that cheats or misbehaves. Each scenario
checks how the server answers.

    python tests/companion/fake_client.py [host:port] [scenario ...]    (default: every scenario)

Standard library only.
"""

import hashlib
import socket
import struct
import sys
import time
import uuid
import zlib

PROTOCOL = 777  # Minecraft 26.3 (steel-registry's CURRENT_MC_PROTOCOL)

# Packet ids (steel-registry/src/generated/vanilla_packets.rs).
LOGIN_C_DISCONNECT, LOGIN_C_FINISHED, LOGIN_C_COMPRESSION = 0, 2, 3
LOGIN_S_HELLO, LOGIN_S_ACK = 0, 3
CFG_C_CUSTOM_PAYLOAD, CFG_C_DISCONNECT, CFG_C_FINISH, CFG_C_PING, CFG_C_KNOWN_PACKS = 1, 2, 3, 5, 15
CFG_S_CUSTOM_PAYLOAD, CFG_S_FINISH, CFG_S_PONG, CFG_S_KNOWN_PACKS = 2, 3, 5, 7

READY, CACHED, NEED, MISMATCH = 0, 1, 2, 3


def varint(n):
    n &= 0xFFFFFFFF
    out = bytearray()
    while True:
        b = n & 0x7F
        n >>= 7
        if n:
            out.append(b | 0x80)
        else:
            out.append(b)
            return bytes(out)


def string(s):
    b = s.encode()
    return varint(len(b)) + b


class Reader:
    def __init__(self, data):
        self.data, self.at = data, 0

    def varint(self):
        n = shift = 0
        while True:
            b = self.data[self.at]
            self.at += 1
            n |= (b & 0x7F) << shift
            if not b & 0x80:
                return n - (1 << 32) if n >= 1 << 31 else n
            shift += 7

    def bytes(self, n):
        out = self.data[self.at:self.at + n]
        self.at += n
        return out

    def string(self):
        return self.bytes(self.varint()).decode()

    def rest(self):
        return self.data[self.at:]


class Connection:
    def __init__(self, host, port):
        self.sock = socket.create_connection((host, port), timeout=15)
        self.buf = b""
        self.threshold = -1

    def send(self, packet_id, body=b""):
        data = varint(packet_id) + body
        if self.threshold >= 0:
            if len(data) >= self.threshold:
                data = varint(len(data)) + zlib.compress(data)
            else:
                data = varint(0) + data
        self.sock.sendall(varint(len(data)) + data)

    def _read_exact(self, n):
        while len(self.buf) < n:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise ConnectionError("closed by the server")
            self.buf += chunk
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def recv(self):
        """The next packet as (id, Reader over its body)."""
        n = shift = 0
        while True:
            b = self._read_exact(1)[0]
            n |= (b & 0x7F) << shift
            if not b & 0x80:
                break
            shift += 7
        data = self._read_exact(n)
        if self.threshold >= 0:
            r = Reader(data)
            size = r.varint()
            data = zlib.decompress(r.rest()) if size else r.rest()
        r = Reader(data)
        return r.varint(), r

    def close(self):
        self.sock.close()


def join_until_hello(host, port, name):
    """Logs in and configures up to the server's weld:hello and ping."""
    c = Connection(host, port)
    c.send(0, varint(PROTOCOL) + string(host) + struct.pack(">H", port) + varint(2))
    c.send(LOGIN_S_HELLO, string(name) + uuid.uuid4().bytes)
    while True:
        pid, r = c.recv()
        if pid == LOGIN_C_COMPRESSION:
            c.threshold = r.varint()
        elif pid == LOGIN_C_FINISHED:
            break
        elif pid == LOGIN_C_DISCONNECT:
            raise AssertionError(f"refused at login: {r.rest()!r}")
    c.send(LOGIN_S_ACK)
    hello = ping = None
    while hello is None or ping is None:
        pid, r = c.recv()
        if pid == CFG_C_KNOWN_PACKS:
            c.send(CFG_S_KNOWN_PACKS, r.rest())  # the same packs back
        elif pid == CFG_C_CUSTOM_PAYLOAD:
            channel = r.string()
            if channel == "weld:hello":
                hello = parse_hello(r)
        elif pid == CFG_C_PING:
            ping = struct.unpack(">i", r.bytes(4))[0]
        elif pid == CFG_C_FINISH:
            raise AssertionError("the server finished configuration without a handshake")
        elif pid == CFG_C_DISCONNECT:
            raise AssertionError(f"kicked before the handshake: {r.rest()!r}")
    return c, hello, ping


def parse_hello(r):
    return {
        "protocol": r.varint(),
        "bundle_format": r.varint(),
        "sha256": r.bytes(32),
        "size": r.varint(),
        "minecraft": r.string(),
    }


def reply(status, reason=None, protocol=1):
    body = varint(protocol) + string("fake-0.0.0") + varint(status)
    if status == MISMATCH:
        body += string(reason)
    return string("weld:hello_reply") + body


def next_outcome(c):
    """What the server does next: ('finish',), ('kick', text) or ('closed',)."""
    try:
        while True:
            pid, r = c.recv()
            if pid == CFG_C_FINISH:
                return ("finish",)
            if pid == CFG_C_DISCONNECT:
                return ("kick", r.rest().decode("utf-8", "replace"))
    except (ConnectionError, OSError):
        return ("closed",)


def expect_kick(c, *words):
    outcome = next_outcome(c)
    assert outcome[0] == "kick", f"expected a kick, got {outcome}"
    for w in words:
        assert w in outcome[1], f"kick message {outcome[1]!r} lacks {w!r}"
    return outcome[1]


# ---- Scenarios ----

def plain_client(host, port):
    """A client without Weld Client drops weld:hello and answers the ping: kicked, told to install."""
    c, hello, ping = join_until_hello(host, port, "Plain")
    assert hello["protocol"] == 1 and hello["bundle_format"] == 1, hello
    c.send(CFG_S_PONG, struct.pack(">i", ping))
    expect_kick(c, "Weld Client", "https://")


def ready(host, port):
    """Weld Client with the server's content: configuration finishes."""
    c, _, ping = join_until_hello(host, port, "Ready")
    c.send(CFG_S_CUSTOM_PAYLOAD, reply(READY))
    c.send(CFG_S_PONG, struct.pack(">i", ping))
    assert next_outcome(c) == ("finish",)


def need_downloads_the_bundle(host, port):
    """Weld Client without the content: gets the whole bundle, matching the hash in hello."""
    c, hello, ping = join_until_hello(host, port, "Need")
    c.send(CFG_S_CUSTOM_PAYLOAD, reply(NEED))
    c.send(CFG_S_PONG, struct.pack(">i", ping))
    data = bytearray()
    while True:
        pid, r = c.recv()
        assert pid == CFG_C_CUSTOM_PAYLOAD, f"unexpected packet {pid} during the download"
        channel = r.string()
        if channel == "weld:bundle_end":
            break
        assert channel == "weld:bundle", channel
        assert r.varint() == len(data), "chunks arrive in order, each at its offset"
        data += r.rest()
    assert len(data) == hello["size"], (len(data), hello["size"])
    assert hashlib.sha256(data).digest() == hello["sha256"], "the bundle matches its hash"
    assert data[:4] == b"PK\x03\x04", "a zip"
    c.close()


def early_finish(host, port):
    """A modified client sends the finish acknowledgement without the handshake: kicked."""
    c, _, _ = join_until_hello(host, port, "Early")
    c.send(CFG_S_FINISH)
    expect_kick(c, "too early")


def wrong_pong(host, port):
    """A pong for a ping the server didn't send: kicked."""
    c, _, ping = join_until_hello(host, port, "Pong")
    c.send(CFG_S_PONG, struct.pack(">i", ping + 2))
    expect_kick(c, "Unexpected pong")


def second_reply(host, port):
    """A second reply (asking for the bundle again and again): kicked."""
    c, _, _ = join_until_hello(host, port, "Twice")
    c.send(CFG_S_CUSTOM_PAYLOAD, reply(CACHED))
    c.send(CFG_S_CUSTOM_PAYLOAD, reply(NEED))
    expect_kick(c, "Unexpected weld:hello_reply")


def mismatch(host, port):
    """Weld Client can't use the content: kicked with its reason."""
    c, _, _ = join_until_hello(host, port, "Mismatch")
    c.send(CFG_S_CUSTOM_PAYLOAD, reply(MISMATCH, "another content mod shifted the ids"))
    expect_kick(c, "another content mod shifted the ids")


def old_protocol(host, port):
    """An old Weld Client: told to update."""
    c, _, _ = join_until_hello(host, port, "Old")
    c.send(CFG_S_CUSTOM_PAYLOAD, reply(READY, protocol=0))
    expect_kick(c, "Update it")


def malformed_reply(host, port):
    """A reply that doesn't parse: kicked."""
    c, _, _ = join_until_hello(host, port, "Bad")
    c.send(CFG_S_CUSTOM_PAYLOAD, string("weld:hello_reply") + b"\x01")
    expect_kick(c, "Malformed")


def stays_after_download(host, port):
    """A client that doesn't leave after the download is dropped once the fresh deadline passes
    (30 seconds), instead of holding its connection forever."""
    c, _, _ = join_until_hello(host, port, "Stays")
    c.send(CFG_S_CUSTOM_PAYLOAD, reply(NEED))
    c.sock.settimeout(60)
    start = time.monotonic()
    while True:
        pid, r = c.recv()
        if pid == CFG_C_CUSTOM_PAYLOAD and r.string() == "weld:bundle_end":
            break
    outcome = next_outcome(c)
    waited = time.monotonic() - start
    assert outcome[0] in ("kick", "closed"), outcome
    assert 25 < waited < 45, f"dropped after {waited:.0f} s"


SCENARIOS = [
    plain_client, ready, need_downloads_the_bundle, early_finish, wrong_pong, second_reply, mismatch,
    old_protocol, malformed_reply, stays_after_download,
]


def main(argv):
    target = "localhost:25566"
    names = []
    for a in argv:
        if ":" in a:
            target = a
        else:
            names.append(a)
    host, port = target.rsplit(":", 1)
    chosen = [s for s in SCENARIOS if not names or s.__name__ in names]
    failed = 0
    for s in chosen:
        try:
            s(host, int(port))
            print(f"ok      {s.__name__}")
        except Exception as e:  # noqa: BLE001 (report every scenario)
            failed += 1
            print(f"FAILED  {s.__name__}: {e}")
    print(f"{len(chosen) - failed} passed, {failed} failed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
