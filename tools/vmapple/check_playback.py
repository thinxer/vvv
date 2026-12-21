"""Exercise AppleVirtIOSound and hold one scanout past a full ring rotation."""

import array
import os
from pathlib import Path
import socket
import struct
import sys
import time


def check(session):
    held = None
    frames = audio = 0
    with socket.socket(socket.AF_UNIX) as stream, socket.socket(socket.AF_UNIX) as uart:
        stream.connect(str(session / "streamer.sock"))
        stream.settimeout(18)
        stream.sendall(struct.pack("<BBHI", 26, 0, 2, 0))
        uart.connect(str(session / "uart.sock"))
        uart.sendall(b"launchctl asuser 501 sudo -u xnu -H afplay /System/Library/Sounds/Glass.aiff; echo PLAYRESULT=$?\n")
        deadline = time.monotonic() + 50
        try:
            while time.monotonic() < deadline:
                header, rights, _, _ = stream.recvmsg(8, socket.CMSG_SPACE(4), socket.MSG_WAITALL)
                if len(header) < 8:
                    header += stream.recv(8 - len(header), socket.MSG_WAITALL)
                tag, _, version, size = struct.unpack("<BBHI", header)
                assert version == 2
                data = stream.recv(size, socket.MSG_WAITALL)
                fds = [fd for level, kind, raw in rights
                       if level == socket.SOL_SOCKET and kind == socket.SCM_RIGHTS
                       for fd in array.array("i", raw)]
                try:
                    if tag == 3:
                        assert len(fds) == 1, "missing release descriptor"
                        current = struct.unpack_from("<Q", data, 4)[0]
                        if held is None:
                            held = (current, fds.pop())
                        elif current == held[0]:
                            raise RuntimeError("reused a frame still in use")
                        frames += 1
                    elif tag == 10:
                        assert struct.unpack_from("<IH", data) == (48000, 2)
                        if any(data[8:]):
                            audio += (size - 8) // 4
                finally:
                    for fd in fds:
                        os.close(fd)
                if frames >= 10 and audio >= 4800:
                    break
        finally:
            if held:
                os.close(held[1])
            print(f"{frames} presents, {audio} stereo samples in non-silent packets")
    if frames < 10 or audio < 4800:
        raise SystemExit("insufficient scanout or PCM data")


if __name__ == "__main__":
    check(Path(sys.argv[1]))
