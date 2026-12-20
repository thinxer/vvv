"""Read the latest completed BGRA scanouts. Each connection has one reader."""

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
    """Read the primary packed BGRA scanout without joining the viewer seat."""
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(30)
        sock.connect("streamer.sock")
        with sock.makefile("rb") as stream:
            yield from read_bridge(stream)


def read_bridge(stream):
    # vvv-bridge-proto v1. The SHM header carries a timestamp and no sequence.
    data = bytearray()
    seq = last = 0
    while header := stream.read(8):
        if len(header) != 8:
            raise EOFError("Incomplete bridge header")
        tag, flags, version, size = struct.unpack("<BBHI", header)
        if version != 1 or size > 256 * 1024 * 1024:
            raise ValueError("Invalid bridge header")
        if tag in (1, 3):
            raise ValueError("Bridge benchmark requires SHM scanout")
        if tag != 8:
            # Drain configuration, cursor and audio messages with bounded storage.
            while size:
                chunk = stream.read(min(size, 65536))
                if not chunk:
                    raise EOFError("Incomplete bridge message")
                size -= len(chunk)
            continue
        if flags or size < 20:
            raise ValueError("Invalid SHM header")
        info = stream.read(20)
        if len(info) != 20:
            raise EOFError("Incomplete SHM header")
        display, w, h, ns = struct.unpack("<IIIQ", info)
        if display or not (0 < w <= 7680 and 0 < h <= 4320) or size != 20 + w * h * 4:
            raise ValueError("Invalid primary SHM frame")
        if len(data) != size - 20:
            data = bytearray(size - 20)
        if stream.readinto(data) != len(data):
            raise EOFError("Incomplete SHM frame")
        if not last < ns <= time.monotonic_ns():
            raise ValueError("Invalid bridge producer timestamp")
        last = ns
        seq += 1
        yield w, h, seq, ns, data


def save(path, width, height, data):
    subprocess.run(["ffmpeg", "-v", "error", "-n", "-f", "rawvideo",
                    "-pixel_format", "bgra", "-video_size", f"{width}x{height}",
                    "-i", "pipe:0", "-frames:v", "1", path], input=data, check=True)
