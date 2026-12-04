"""Hold an Apple High Performance session open while an RDP client takes control."""
import hashlib
import os
import secrets
import socket
import struct
import subprocess
import threading
import time
from collections import defaultdict
from pathlib import Path

import av
from isharescreen.proxy.media.nalu import reassemble_group
from isharescreen.proxy.protocol.offers import create_offers
from isharescreen.proxy.protocol.srtp import SRTCPEncryptor, SRTPDecryptor

HOST = "127.0.0.1"
CLIENT = "127.0.0.2"
VIDEO_PORT = 45992
EXPECTED_FORMAT = os.getenv("VVV_SMOKE_APPLE_FORMAT", "")
HDR = EXPECTED_FORMAT in ("yuv420p10le", "yuv444p10le")


def read(stream, count):
    data = stream.read(count)
    if len(data) != count:
        raise EOFError("RFB connection closed")
    return data


def field(stream, size):
    return read(stream, int.from_bytes(read(stream, size), "big"))


def _sha512(*parts):
    h = hashlib.sha512()
    for part in parts:
        h.update(part)
    return h.digest()


def _srp_pack(fields):
    body = bytearray()
    for kind, val in fields:
        if kind == "c":
            body.append(val)
        elif kind == "o":
            assert len(val) <= 255
            body.append(len(val))
            body.extend(val)
        elif kind in ("m", "s"):
            raw = val.encode("utf-8") if kind == "s" else val
            body.extend(struct.pack(">H", len(raw)))
            body.extend(raw)
        elif kind == "u":
            body.extend(struct.pack(">I", val))
        elif kind == "q":
            body.extend(struct.pack(">Q", val))
        else:
            raise ValueError(f"unknown SRP field kind {kind!r}")
    return struct.pack(">I", len(body)) + bytes(body)


class _SrpReader:
    def __init__(self, buf):
        assert len(buf) >= 4
        inner_len = struct.unpack_from(">I", buf, 0)[0]
        assert inner_len == len(buf) - 4
        self.buf = memoryview(buf)[4:]

    def _take(self, n):
        assert len(self.buf) >= n
        head = bytes(self.buf[:n])
        self.buf = self.buf[n:]
        return head

    def c(self):
        return self._take(1)[0]

    def o(self):
        return self._take(self.c())

    def m(self):
        return self._take(struct.unpack(">H", self._take(2))[0])

    def s(self):
        return self.m().decode("utf-8")

    def u(self):
        return struct.unpack(">I", self._take(4))[0]

    def q(self):
        return struct.unpack(">Q", self._take(8))[0]

    def finish(self):
        assert len(self.buf) == 0


def _srp_write_msg(sock, fields):
    packed = _srp_pack(fields)
    sock.sendall(struct.pack(">I", len(packed)) + packed)


def _srp_read_msg(stream):
    buf = field(stream, 4)
    if len(buf) == 1:
        raise RuntimeError(f"SRP authentication rejected ({buf[0]})")
    return _SrpReader(buf)


def login(sock, stream):
    banner = read(stream, 12)
    assert banner == b"RFB 003.889\n"
    sock.sendall(banner)
    assert 36 in field(stream, 1)
    sock.sendall(bytes([36]))

    _srp_write_msg(sock, [("s", ""), ("s", "user"), ("s", ""), ("o", b"")])

    r = _srp_read_msg(stream)
    assert r.c() == 0
    n_bytes = r.m()
    g_bytes = r.m()
    salt = r.o()
    b_bytes = r.m()
    iterations = r.q()
    _server_options = r.s()
    r.finish()

    n_len = len(n_bytes)
    n_int = int.from_bytes(n_bytes, "big")
    g_int = int.from_bytes(g_bytes, "big")
    b_int = int.from_bytes(b_bytes, "big")

    a_int = int.from_bytes(secrets.token_bytes(64), "big")
    a_pub = pow(g_int, a_int, n_int)
    a_pub_bytes = a_pub.to_bytes(max(1, (a_pub.bit_length() + 7) // 8), "big")
    pa = a_pub.to_bytes(n_len, "big")
    pb = b_int.to_bytes(n_len, "big")
    pg = g_int.to_bytes(n_len, "big")

    dk = hashlib.pbkdf2_hmac("sha512", b"pass", salt, iterations, dklen=128)
    x = int.from_bytes(_sha512(salt, _sha512(b":", dk)), "big")
    k = int.from_bytes(_sha512(n_bytes, pg), "big")
    u = int.from_bytes(_sha512(pa, pb), "big")
    gx = (k * pow(g_int, x, n_int)) % n_int
    s_int = pow((b_int - gx) % n_int, a_int + u * x, n_int)
    key = _sha512(s_int.to_bytes(n_len, "big"))

    hng = bytes(x ^ y for x, y in zip(_sha512(n_bytes), _sha512(pg)))
    m1 = _sha512(hng, _sha512(b""), salt, pa, pb, key)

    _srp_write_msg(
        sock,
        [("m", a_pub_bytes), ("o", m1), ("s", "mda=SHA-512"), ("o", secrets.token_bytes(16))],
    )

    r = _srp_read_msg(stream)
    m2 = r.o()
    siv = r.o()
    _opts = r.s()
    _flags = r.u()
    r.finish()
    assert len(siv) == 16
    assert m2 == _sha512(pa, m1, key)

    assert read(stream, 4) == bytes(4)
    sock.sendall(b"\x81")
    read(stream, 20)
    assert b"vvv" in field(stream, 4)


def negotiate(sock):
    sock.sendall(struct.pack(">BBHiii", 2, 0, 3, 1010, -223, 1105))
    display = bytearray(Path("/smoke/msg29.bin").read_bytes())
    struct.pack_into(">IIII", display, 12 + 0x9c, 1360, 900, 680, 450)
    if HDR:
        preferred = struct.unpack_from(">H", display, 12 + 0x94)[0]
        struct.pack_into(">I", display, 12 + 0x9c + preferred * 0x1c + 24, 1)
    sock.sendall(display)
    video, audio = create_offers()
    if HDR:
        video = Path("/smoke/offer7.bin").read_bytes()
    audio_keys = os.urandom(92)
    client_key, server_key = os.urandom(46), os.urandom(46)
    message = (struct.pack(">HI5H", 3, 3, len(audio), len(video), 0, 0, 0)
               + os.urandom(16) + audio_keys + audio + client_key + server_key + video)
    sock.sendall(b"\x1c\0" + struct.pack(">H", len(message)) + message)
    return SRTPDecryptor.from_blob(server_key), SRTCPEncryptor.from_blob(client_key)


def decode(udp, decryptor, feedback):
    decoder = av.CodecContext.create("hevc", "r")
    decoder.thread_count = 1
    groups = defaultdict(list)
    decoded = set()
    report = struct.pack(">BBHI", 128, 201, 1, 12345)
    next_report = 0
    deadline = time.monotonic() + 25
    while time.monotonic() < deadline:
        packet, source = udp.recvfrom(4096)
        if time.monotonic() >= next_report:
            udp.sendto(feedback.protect(report), source)
            next_report = time.monotonic() + 0.15
        if 200 <= packet[1] <= 207:
            continue
        header, payload = decryptor.decrypt(packet)
        ssrc = int.from_bytes(header[8:12], "big")
        groups[ssrc].append(payload)
        if header[1] & 128:
            nals = reassemble_group(groups.pop(ssrc))
            unit = b"".join(b"\0\0\0\1" + nal for nal in nals)
            for frame in decoder.decode(av.Packet(unit)):
                assert (frame.width, frame.height) == (1360, 240)
                if EXPECTED_FORMAT:
                    actual = frame.format.name.replace("yuvj", "yuv")
                    assert actual == EXPECTED_FORMAT, (actual, EXPECTED_FORMAT)
                if HDR:
                    assert (frame.color_trc, frame.color_primaries, frame.colorspace) == (16, 12, 1)
                decoded.add(ssrc & 3)
            if len(decoded) == 4:
                return
    raise TimeoutError("did not decode four HEVC strips")


with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as udp:
    udp.bind((CLIENT, VIDEO_PORT))
    udp.settimeout(10)
    udp.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4 << 20)
    with socket.create_connection((HOST, 45990), 10, (CLIENT, 0)) as sock:
        login(sock, sock.makefile("rb"))
        sock.settimeout(None)
        def drain_control():
            while sock.recv(65536):
                pass
        threading.Thread(target=drain_control, daemon=True).start()
        decode(udp, *negotiate(sock))
        print("Decoded all four Apple HEVC strips")
        subprocess.run(["rdp-probe"], check=True, timeout=45)
