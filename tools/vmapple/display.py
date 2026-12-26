"""Read the latest completed BGRA scanouts. Each connection has one reader."""

import fcntl
import mmap
import os
import socket
import struct
import subprocess
import time


def frames():
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(30)
        sock.connect("display.sock")
        data = bytearray()
        with sock.makefile("rb") as stream:
            while header := stream.readline(128):
                fmt, w, h, seq, ns = header.split()
                w, h = int(w), int(h)
                if fmt != b"BGRA" or not (0 < w <= 7680 and 0 < h <= 4320):
                    raise ValueError(f"Unexpected display header {header!r}")
                if len(data) != w * h * 4:
                    data = bytearray(w * h * 4)
                if stream.readinto(data) != len(data):
                    raise EOFError("Incomplete display frame")
                # This storage is reused on the next iteration.
                yield w, h, int(seq), int(ns), data


def bridge_frames():
    """Subscribe to the primary scanout without joining the viewer seat."""
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(30)
        sock.connect("streamer.sock")
        # Avoid buffering over a header that carries SCM_RIGHTS.
        with sock.makefile("rb", buffering=0) as stream:
            yield from read_bridge(stream, sock)


def fill(stream, data):
    view = memoryview(data)
    while view:
        n = stream.readinto(view)
        if not n:
            raise EOFError("Incomplete bridge message")
        view = view[n:]


def bridge_headers(stream, peer):
    while True:
        first, fds, flags, _ = socket.recv_fds(peer, 8, 1)
        try:
            if flags & socket.MSG_CTRUNC or len(fds) > 1:
                raise ValueError("Invalid descriptor list")
            if not first:
                return
            header = bytearray(8)
            header[:len(first)] = first
            fill(stream, memoryview(header)[len(first):])
            yield (*struct.unpack("<BBHI", header), fds[0] if fds else None)
        finally:
            for fd in fds:
                os.close(fd)


def read_bridge(stream, peer):
    # Viewer subscription, no seat. The motion benchmark requires BGRA.
    peer.sendall(struct.pack("<BBHI", 26, 0, 2, 0))
    seq = last = 0
    for tag, flags, version, size, fd in bridge_headers(stream, peer):
        if version != 2 or size > 256 * 1024 * 1024:
            raise ValueError("Invalid bridge header")
        if tag in (1, 3):
            raise ValueError("Bridge benchmark requires SHM scanout")
        if tag != 8:
            while size:
                chunk = stream.read(min(size, 65536))
                if not chunk:
                    raise EOFError("Incomplete bridge message")
                size -= len(chunk)
            continue
        if size != 20 or flags not in (1, 3, 5, 7, 9) or fd is None:
            raise ValueError("Invalid SHM header")
        info = bytearray(20)
        fill(stream, info)
        if flags != 1:
            # The cached frame may precede this viewer's BGRA preference.
            continue
        display, w, h, ns = struct.unpack("<IIIQ", info)
        length = w * h * 4
        if display or not (0 < w <= 7680 and 0 < h <= 4320):
            raise ValueError("Invalid primary SHM frame")
        if not last < ns <= time.monotonic_ns():
            raise ValueError("Invalid bridge producer timestamp")
        last = ns
        seq += 1
        seals = fcntl.fcntl(fd, fcntl.F_GET_SEALS)
        if (fcntl.fcntl(fd, fcntl.F_GETFL) & os.O_ACCMODE != os.O_RDONLY
                or os.fstat(fd).st_size < length or not seals & fcntl.F_SEAL_SHRINK):
            raise ValueError("Invalid SHM lease")
        with mmap.mmap(fd, length, access=mmap.ACCESS_READ) as pixels:
            yield w, h, seq, ns, pixels


def save(path, width, height, data):
    subprocess.run(["ffmpeg", "-v", "error", "-n", "-f", "rawvideo",
                    "-pixel_format", "bgra", "-video_size", f"{width}x{height}",
                    "-i", "pipe:0", "-frames:v", "1", path], input=data, check=True)
