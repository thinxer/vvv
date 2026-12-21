"""Round-trip synthetic UTF-8 text through an isolated xnulinux test session."""
from pathlib import Path
import base64
import hashlib
import secrets
import socket
import struct
import sys
import time


def check(session):
    text = "vvv-🌍-".encode() + secrets.token_hex(12).encode() + b"x" * (1024 * 1024)
    reply = "guest-✓-".encode() + secrets.token_hex(16).encode()
    user = "launchctl asuser 501 sudo -u xnu -H env LC_ALL=en_US.UTF-8"
    with socket.socket(socket.AF_UNIX) as s:
        s.connect(str(session / "streamer.sock"))
        s.settimeout(10)

        def send(tag, payload, flags=0):
            s.sendall(struct.pack("<BBHI", tag, flags, 2, len(payload)) + payload)

        def read_exact(length):
            data = bytearray()
            while len(data) < length:
                part = s.recv(length - len(data))
                if not part:
                    raise EOFError("bridge closed during transfer")
                data.extend(part)
            return bytes(data)

        def wait(tag):
            until = time.monotonic() + 15
            while time.monotonic() < until:
                hdr = read_exact(8)
                kind, _, version, length = struct.unpack("<BBHI", hdr)
                assert version == 2
                data = read_exact(length)
                if kind == tag:
                    return data
            raise TimeoutError(f"expected bridge message {tag}")

        send(26, b"")
        send(18, struct.pack("<Q", 42), 2)
        send(23, struct.pack("<QB", 42, 1))
        req = wait(14)
        assert struct.unpack("<QIB", req)[::2] == (42, 1)
        send(25, req + text)
        time.sleep(2)
        digest = hashlib.sha256(text).hexdigest()
        with socket.socket(socket.AF_UNIX) as uart:
            uart.connect(str(session / "uart.sock"))
            command = (f"{user} pbpaste | shasum -a 256 | grep -q ^{digest} && "
                       f"(printf %s {base64.b64encode(reply).decode()} | base64 -D; "
                       f"perl -e 'print \"y\" x 1048576') | {user} pbcopy; echo CLIPTEST=$?\n")
            uart.sendall(command.encode())
        assert wait(13) == struct.pack("<QB", 42, 1)
        request = struct.pack("<QIB", 42, 123, 1)
        send(24, request)
        received = wait(15)
        expected = request + reply + b"y" * (1024 * 1024)
        assert received == expected, (len(received), len(expected), received.startswith(request + reply))
        print("Viewer to guest and guest to viewer UTF-8 passed")


if __name__ == "__main__":
    check(Path(sys.argv[1]))
