"""Opt-in remote input test for the logged-in 4K macOS test image."""
import os
from pathlib import Path
import shlex
import socket
import subprocess
import sys
import time


# Only report matches in this temporary window. Never print arbitrary keys.
# seq uses the expected x position for left clicks and NSEvent types for
# other buttons and scrolling. Key codes are offset by 100, or 200 with Cmd.
SCRIPT = """
ObjC.import("AppKit");
var a=$.NSApplication.sharedApplication;
a.setActivationPolicy(0);
var w=$.NSWindow.alloc.initWithContentRectStyleMaskBackingDefer(
    $.NSMakeRect(460,240,1000,600),1,2,false);
w.title="vvv input check";
w.level=8;
a.activateIgnoringOtherApps(true);
w.makeKeyAndOrderFront(null);
var start=Date.now(), n=0, seq=[900,3,4,25,26,109,145,108,1015,3,4,25,26,115,102,135];
console.log("VVV-INPUT-READY");
while(Date.now()-start<30000 && n<seq.length){
    var e=a.nextEventMatchingMaskUntilDateInModeDequeue(4294967295,
        $.NSDate.dateWithTimeIntervalSinceNow(0.03),$.NSDefaultRunLoopMode,true);
    if(e.isNil()) continue;
    if(e.type==1){
        var p=$.NSEvent.mouseLocation;
        if(Math.abs(p.x-seq[n])<2 && Math.abs(p.y-540)<2) n++;
    }
    if(e.type==10 && ((e.modifierFlags&1048576)?200:100)+Number(e.keyCode)==seq[n]) n++;
    if(e.type==seq[n]) n++;
    a.sendEvent(e);
}
w.orderOut(null);
console.log("VVV-INPUT-MATCHES "+n);
"""


def wait_for(log, prefix, timeout):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        line = log.readline()
        if line.startswith(prefix):
            return line.strip()
        if not line:
            time.sleep(0.02)
    raise SystemExit(f"Guest did not report {prefix!r}")


def main():
    session = Path(sys.argv[1]).resolve()
    probe = Path(__file__).resolve().with_name("remote-smoke")
    command = "osascript -l JavaScript -e " + shlex.quote(" ".join(SCRIPT.split()))
    os.chdir(session)
    log_path = Path("logs/vm.log") if Path("logs/vm.log").is_file() else Path("serial.log")
    with open(log_path, "rb") as log:
        log.seek(0, os.SEEK_END)
        with socket.socket(socket.AF_UNIX) as uart:
            uart.connect("uart.sock")
            uart.sendall((command + "\n").encode())
        wait_for(log, b"VVV-INPUT-READY", 8)
        subprocess.run([probe, "--probe-input"], check=True)
        result = wait_for(log, b"VVV-INPUT-MATCHES ", 31)
        if result != b"VVV-INPUT-MATCHES 16":
            raise SystemExit(f"Only {result.split()[-1].decode()} of 16 input events matched")
        print("Guest confirmed left/right/middle clicks and both keyboards")


if __name__ == "__main__":
    main()
