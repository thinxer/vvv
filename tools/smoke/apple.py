"""Hold an Apple High Performance session open while an RDP client takes control."""
import hashlib
import os
import plistlib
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
SIZE = os.getenv("VVV_SMOKE_SIZE")
UHD = os.getenv("VVV_SMOKE_UHD") == "1"
VIDEO_PORT = int(os.getenv("VVV_SMOKE_MEDIA_PORT", "45992"))
TCP_PORT = int(os.getenv("VVV_SMOKE_VNC_PORT", "45990"))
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


def two_finger_gestures(sock):
    # Message 38, report 9. Two stable contacts spread, pinch, then pan.
    def report(points):
        data = bytearray(28)
        data[:3] = bytes([9, len(points), 5])
        for i, (x, y) in enumerate(points):
            struct.pack_into("<BHH", data, 3 + 5*i, 0xc0 | i, x, y)
        sock.sendall(struct.pack("<BBH10xIH", 38, 0, 44, 0, len(data)) + data)
        time.sleep(0.12)

    for span in (5000, 7500, 5000):
        report([(32000 - span, 30000), (32000 + span, 30000)])
    report([])
    for y in (30000, 32000):
        report([(27000, y), (37000, y)])
    report([])


def negotiate(sock):
    sock.sendall(struct.pack(">BBHiii", 2, 0, 3, 1010, -223, 1105))
    display = bytearray(Path("/smoke/msg29.bin").read_bytes())
    dims = (3840, 2160, 1920, 1080) if UHD else (1360, 900, 680, 450)
    if SIZE:
        w, h = map(int, SIZE.split("x"))
        dims = (w, h, w // 2, h // 2)
    struct.pack_into(">IIII", display, 12 + 0x9c, *dims)
    if HDR:
        preferred = struct.unpack_from(">H", display, 12 + 0x94)[0]
        struct.pack_into(">I", display, 12 + 0x9c + preferred * 0x1c + 24, 1)
    sock.sendall(display)
    video, audio = create_offers()
    if SIZE:
        offer = plistlib.loads(video)
        offer["avcMediaStreamNegotiatorMode"] = 5
        video = plistlib.dumps(offer, fmt=plistlib.FMT_BINARY)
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
    if UHD:
        # A wildcard server can own the media port on every local address.
        # Latch the ephemeral client port with authenticated receiver reports.
        udp.settimeout(0.15)
    deadline = time.monotonic() + 25
    while time.monotonic() < deadline:
        try:
            packet, source = udp.recvfrom(4096)
        except TimeoutError:
            if not UHD:
                raise
            udp.sendto(feedback.protect(report), (HOST, VIDEO_PORT))
            continue
        if time.monotonic() >= next_report:
            udp.sendto(feedback.protect(report), source)
            next_report = time.monotonic() + 0.15
        if 200 <= packet[1] <= 207:
            continue
        decoded_packet = decryptor.decrypt(packet)
        if decoded_packet is None:
            # Late packets from the previous size use the previous stream keys.
            continue
        header, payload = decoded_packet
        ssrc = int.from_bytes(header[8:12], "big")
        if SIZE:
            # Mode 5 omits the two-byte decoding order number expected by
            # the multi-strip reassembler. It follows the FU header, if any.
            pos = 3 if ((payload[0] >> 1) & 63) == 49 else 2
            payload = payload[:pos] + b"\0\0" + payload[pos:]
        groups[ssrc].append(payload)
        if header[1] & 128:
            nals = reassemble_group(groups.pop(ssrc))
            unit = b"".join(b"\0\0\0\1" + nal for nal in nals)
            for frame in decoder.decode(av.Packet(unit)):
                if SIZE:
                    actual = f"{frame.width}x{frame.height}"
                    assert actual == SIZE, f"requested {SIZE}, received {actual}"
                    print(f"Decoded low-bandwidth Apple HEVC at {actual}")
                    return
                expected = (3840, 544) if UHD else (1360, 240)
                assert (frame.width, frame.height) == expected, (frame.width, frame.height)
                if UHD and ssrc & 3 not in decoded:
                    rgb = frame.reformat(format="rgb24").planes[0]
                    data = bytes(rgb)
                    assert len(set(data[::311])) > 24, "empty HEVC strip"
                    print(f"HEVC strip {ssrc & 3}: {frame.width}x{frame.height}, {frame.format.name}")
                    if os.getenv("VVV_SMOKE_DUMP"):
                        Path(f"/out/strip{ssrc & 3}.rgb").write_bytes(data)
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
    udp.bind((CLIENT, 0 if UHD else VIDEO_PORT))
    udp.settimeout(10)
    udp.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4 << 20)
    with socket.create_connection((HOST, TCP_PORT), 10, (CLIENT, 0)) as sock:
        login(sock, sock.makefile("rb"))
        sock.settimeout(None)
        def drain_control():
            while sock.recv(65536):
                pass
        threading.Thread(target=drain_control, daemon=True).start()
        decode(udp, *negotiate(sock))
        if os.getenv("VVV_SMOKE_RESIZE") == "1":
            # Change the display and renegotiate media on this same RFB connection.
            SIZE = "1984x1344"
            decode(udp, *negotiate(sock))
            sock.shutdown(socket.SHUT_RDWR)
            time.sleep(0.5)
            subprocess.run(["rdp-probe"], env={**os.environ, "VVV_SMOKE_UHD": "0"},
                           check=True, timeout=45)
        if SIZE:
            raise SystemExit(0)
        print("Decoded all four Apple HEVC strips")
        if UHD and os.getenv("VVV_SMOKE_INPUT") == "1":
            for buttons in (0, 1, 0, 2, 0, 4, 0):
                sock.sendall(struct.pack(">BBHH", 5, buttons, 1800, 1080))
                time.sleep(0.06)
            for letter in "vnc":
                for down in (1, 0):
                    sock.sendall(struct.pack(">BBHI", 4, down, 0, ord(letter)))
                    time.sleep(0.04)
            two_finger_gestures(sock)
            time.sleep(0.4)
        subprocess.run(["rdp-probe"], check=True, timeout=45)
        if UHD:
            # Check the actual EGFX bitstream independently of FreeRDP's GDI
            # color conversion (3.15 on ARM can offset alternating rows).
            path = Path("/tmp/rdp.h264")
            with av.open(str(path), format="h264") as video:
                frame = next(video.decode(video=0))
                assert (frame.width, frame.height) == (3840, 2160)
                assert len(set(bytes(frame.planes[0])[::311])) > 24, "empty AVC420 frame"
                print("Decoded 3840x2160 RDP AVC420 payload independently")
            if os.getenv("VVV_SMOKE_DUMP"):
                Path("/out/rdp.h264").write_bytes(path.read_bytes())
