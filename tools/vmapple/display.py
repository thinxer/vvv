"""Read the latest completed BGRA scanouts. Each connection has one reader."""

import socket
import subprocess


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


def save(path, width, height, data):
    subprocess.run(["ffmpeg", "-v", "error", "-n", "-f", "rawvideo",
                    "-pixel_format", "bgra", "-video_size", f"{width}x{height}",
                    "-i", "pipe:0", "-frames:v", "1", path], input=data, check=True)
