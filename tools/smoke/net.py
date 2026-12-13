#!/usr/bin/env python3
"""Boot the workspace BusyBox image without a disk and check the real virtio path."""
import argparse
import contextlib
import functools
import hashlib
import http.server
import os
from pathlib import Path
import re
import shutil
import socket
import socketserver
import statistics
import subprocess
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parents[2]
CROSVM = os.getenv("CROSVM_BIN", ROOT / "crosvm/target/release/crosvm")
PASST = os.getenv("VVV_PASST_BIN", ROOT / ".local/bin/passt")
NET = os.getenv("VVV_NET_BIN", ROOT / "target/release/vvv-net")
MIB = 1024**2

INIT = """#!/bin/busybox sh
B=/bin/busybox
$B mount -t proc proc /proc
$B mount -t sysfs sysfs /sys
$B mount -t devtmpfs devtmpfs /dev
for m in virtio_pci virtio_net af_packet; do $B modprobe $m; done
$B ip link set lo up
$B ip link set eth0 up
$B udhcpc -n -q -i eth0 -s /dhcp -t 3 -T 1
$B ping -c 1 -W 1 10.0.2.2 && echo ipv4-ok
@V6@
$B wget -q -T 10 -O - http://10.0.2.2:@PORT@/verify | $B sha256sum
for i in @RUNS@; do
    read start rest < /proc/uptime
    @TRANSFER@
    read end rest < /proc/uptime
    echo "transfer $start $end"
done
echo ready-for-inbound
echo guest-ok | $B nc -l -p 8123 -w 4
$B poweroff -f
"""
DHCP = """#!/bin/busybox sh
if [ "$1" = bound ]; then
    echo "lease $ip $router $mtu $dns"
    /bin/busybox ip addr add "$ip/24" dev eth0
    /bin/busybox ip route add default via "$router"
fi
"""
V6 = """$B sleep 3
$B ip -6 addr
$B ip -6 route
$B ping6 -c 1 -W 1 fe80::1%eth0 && echo ipv6-ok"""


class Upload(socketserver.BaseRequestHandler):
    """Acknowledge only after the entire upload crossed the proxy."""

    def handle(self):
        self.request.settimeout(15)
        remaining = self.server.size
        while remaining:
            data = self.request.recv(min(remaining, 256 * 1024))
            if not data:
                return
            remaining -= len(data)
        self.request.sendall(b"received\n")


def counters(pid):
    """CPU seconds and context switches of the network process alone."""
    proc = Path(f"/proc/{pid}")
    stat = (proc / "stat").read_text().rsplit(")", 1)[1].split()
    hz = os.sysconf("SC_CLK_TCK")
    status = dict(line.split(":", 1) for line in (proc / "status").read_text().splitlines())
    return (int(stat[11]) / hz, int(stat[12]) / hz,
            int(status["voluntary_ctxt_switches"]), int(status["nonvoluntary_ctxt_switches"]))


@contextlib.contextmanager
def child(cmd, directory, log):
    with log.open("w") as output:
        proc = subprocess.Popen(cmd, cwd=directory, stdout=output, stderr=subprocess.STDOUT)
        try:
            yield proc
        finally:
            if proc.poll() is None:
                proc.kill()
            proc.wait()


def wait_for(proc, condition, seconds):
    end = time.monotonic() + seconds
    while not condition():
        if proc.poll() is not None or time.monotonic() > end:
            raise RuntimeError(f"timeout or premature exit from {proc.args[0]}")
        time.sleep(0.02)


def check(directory, port, args, upload_port, legacy=False):
    runs = args.runs
    size = args.size_mib * MIB
    name = "passt" if legacy else "vvv-net"
    if upload_port is not None:
        transfer = (f"$B dd if=/dev/zero bs=65536 count={size // 65536} 2>/dev/null | "
                    f"$B nc -w 15 10.0.2.2 {upload_port} | $B grep -q received || break")
    else:
        transfer = "$B wget -q -T 15 -O /dev/null http://10.0.2.2:@PORT@/sample || break"
    init = INIT.replace("@TRANSFER@", transfer).replace("@PORT@", str(port))
    init = init.replace("@V6@", "" if legacy else V6)
    init = init.replace("@RUNS@", " ".join(map(str, range(runs))))
    for filename, content in [("init", init), ("dhcp", DHCP)]:
        script = directory / filename
        script.write_text(content)
        script.chmod(0o755)
    with (directory / "net.img").open("wb") as image:
        with (ROOT / "guest/initramfs-arm64.img").open("rb") as base:
            shutil.copyfileobj(base, image)
        subprocess.run(["cpio", "-o", "-H", "newc"], cwd=directory, input=b"init\ndhcp\n",
                       stdout=image, check=True)
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        address = probe.getsockname()
    rule = f"127.0.0.1/{address[1]}:8123"
    sock = f"{name}.sock"
    if legacy:
        cmd = [PASST, "--vhost-user", "-f", "-q", "-s", sock, "-P", "/dev/null", "-4",
               "-a", "10.0.2.15/24", "-g", "10.0.2.2", "-m", "1500", "-t", rule, "-u", "none"]
    else:
        cmd = [NET, "--socket", sock, "--host-loopback", "--tcp-ports", rule]
    vm = [CROSVM, "run", "--disable-sandbox", "--mem", "1024", "--cpus", "2",
          "--vhost-user", f"type=net,socket={sock},max-queue-size=1024",
          "-i", "net.img", "-p", "console=ttyS0 quiet panic=-1", ROOT / "guest/vmlinux-virt.elf"]
    if args.backend_cpu is not None:
        cmd = ["taskset", "-c", str(args.backend_cpu), *cmd]
    if args.vm_cpus:
        vm = ["taskset", "-c", args.vm_cpus, *vm]
    console = directory / "console"
    log = directory / "backend"
    console.write_text("")
    try:
        with child(cmd, directory, log) as proc:
            wait_for(proc, (directory / sock).exists, 5)
            if runs:
                initial = counters(proc.pid)
            with child(vm, directory, console) as guest:
                wait_for(guest, lambda: "ready-for-inbound" in console.read_text(), 30 + runs * 15)
                if runs:
                    final = counters(proc.pid)
                time.sleep(0.25)
                with socket.create_connection(address, timeout=5) as client:
                    assert client.makefile("rb").readline().strip() == b"guest-ok"
                assert guest.wait(timeout=10) == 0
        out = console.read_text()
        # Legacy passt needs host ping-socket permissions even for a gateway ping.
        assert "lease 10.0.2.15 10.0.2.2 1500" in out
        if not legacy:
            assert "ipv4-ok" in out
            assert "ipv6-ok" in out and "default via fe80::1" in out and "inet6 fd" in out
        assert hashlib.sha256((directory / "public" / "verify").read_bytes()).hexdigest() in out
        pairs = re.findall(r"transfer ([\d.]+) ([\d.]+)", out)
        assert len(pairs) == runs
        print(f"{name} guest networking passed")
        if runs:
            durations = [float(b) - float(a) for a, b in pairs]
            if min(durations) <= 0:
                raise RuntimeError("guest timer resolution exceeded, try --size-mib 1024")
            rates = [size * 8e-9 / elapsed for elapsed in durations]
            direction = "uploads" if upload_port is not None else "downloads"
            print(f"{args.size_mib} MiB {direction} (Gbit/s) {[round(x, 2) for x in rates]}, "
                  f"median {statistics.median(rates):.2f}, aggregate {runs * size * 8e-9 / sum(durations):.2f}")
            user, system, voluntary, preempted = (b - a for a, b in zip(initial, final))
            gib = runs * size / 1024**3
            print(f"Backend including boot and verification: {user:.2f}s user, {system:.2f}s system, "
                  f"{(user + system) / gib:.3f} CPU s/GiB, "
                  f"{voluntary} voluntary and {preempted} involuntary context switches")
    except Exception:
        print(log.read_text(), console.read_text())
        raise


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--compare", action="store_true", help="also boot passt and time both backends")
    parser.add_argument("--runs", type=int, help="transfers per backend (default 5 with --compare or --upload)")
    parser.add_argument("--size-mib", type=int, default=256, help="MiB per timed transfer (default 256)")
    parser.add_argument("--upload", action="store_true", help="time guest-to-host transfers instead")
    parser.add_argument("--backend-cpu", type=int, help="pin the backend to a CPU with taskset")
    parser.add_argument("--vm-cpus", help="crosvm CPU list for taskset, e.g. 6-8")
    args = parser.parse_args()
    if not 16 <= args.size_mib <= 1024:
        parser.error("--size-mib must be between 16 and 1024")
    if args.runs is None:
        args.runs = 5 if args.compare or args.upload else 0
    elif not 1 <= args.runs <= 1000:
        parser.error("--runs must be between 1 and 1000")
    (ROOT / "target").mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=ROOT / "target") as tmp:
        directory = Path(tmp)
        # Serve only test data over loopback, not the checkout or the initramfs.
        public = directory / "public"
        public.mkdir()
        (public / "verify").write_bytes(os.urandom(4 * 1024**2))
        with (public / "sample").open("wb") as sample:
            sample.truncate(args.size_mib * MIB)
        handler = functools.partial(http.server.SimpleHTTPRequestHandler, directory=public)
        with contextlib.ExitStack() as stack:
            def serve(server):
                stack.enter_context(server)
                threading.Thread(target=server.serve_forever, daemon=True).start()
                stack.callback(server.shutdown)
                return server.server_address[1]

            port = serve(http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler))
            upload_port = None
            if args.upload:
                sink = socketserver.ThreadingTCPServer(("127.0.0.1", 0), Upload)
                sink.size = args.size_mib * MIB
                upload_port = serve(sink)
            check(directory, port, args, upload_port)
            if args.compare:
                check(directory, port, args, upload_port, legacy=True)
