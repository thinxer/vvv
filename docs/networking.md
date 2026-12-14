# Guest networking

Run `./build.sh` to build the supervisor and its network process. The supervisor looks for
`VVV_NET_BIN`, then `target/release/vvv-net`, `target/debug/vvv-net`, and finally
`vvv-net` on PATH. Networking is enabled by default. If the binary is missing,
startup fails with instructions for building it or explicitly booting offline.
The supervisor creates a private per-session `net.sock` and captures
output in `logs/net.log`. Linux guests use vhost-user. VMApple guests
use the same backend with the Ethernet datagram adapter below.

## Using the backend

```sh
vvv up demo -P kde --dev-login -p 127.0.0.1:2222:22
vvv ssh demo
vvv logs demo net
vvv stop demo

vvv up demo --net-proxy socks5://127.0.0.1:1080 --net-dns 192.0.2.53
vvv stop demo
vvv up demo --net-proxy direct
```

Replace the example DNS address with a resolver reachable from your proxy. The guest
performs DNS resolution. By default DHCP advertises `1.1.1.1` and the router advertises
`2606:4700:4700::1111`. Any `--net-dns` setting replaces both defaults. Supply the flag
once per desired family. DNS travels over ordinary UDP or TCP on the selected upstream.
There is no interception, hostname mapping, host resolver lookup or automatic TCP retry.
A SOCKS server that lacks UDP support will need a guest configured to use TCP for DNS.

* Direct mode uses ordinary host sockets with the host's available routes. Both guest
  families are configured even when only one can reach the Internet.
* SOCKS5 uses numeric proxy endpoints, including `socks5://[::1]:1080`. The proxy can
  reach a different destination family than the host. CONNECT and UDP ASSOCIATE are
  independent. The UDP relay address must be numeric and reachable. The backend
  rejects SOCKS fragments and accepts encapsulated packets only from the negotiated
  relay. It never retries proxy failures over direct sockets.
* For password authentication pass `--net-auth-file /path/to/private-file` with one
  `username:password` line. Only the file path is saved. SOCKS5 does not encrypt these
  credentials. Replacing the proxy clears the saved credential path.
* `--net-host-loopback` exposes host loopback services at gateway addresses, even in
  proxy mode. Disable this persistent exception with `--net-host-loopback=false`.
  Direct mode can still reach routable addresses on the host and LAN.
* `-p [IP:]HOST:GUEST[/tcp|/udp]` creates a local listener in either mode. An omitted
  address binds all IPv4 interfaces. Use an explicit address for local-only access or
  IPv6, for example `-p '[::1]:2222:22'`. Both families forward to the guest IPv4 lease.
  Guest services see the gateway and an allocated source port. Forwarded UDP replies
  use a separate mapping per listener and client. The backend also accepts comma-separated
  `--tcp-ports` and `--udp-ports` lists such as `127.0.0.1/8000-8002:80-82,9000`.
  Each entry uses `[IP/]HOST[:GUEST]`. Omitting the guest port keeps the host port.
  Ranges are inclusive and must have equal lengths. Use `none` alone to clear a list.
  `vvv-net` accepts up to 256 listeners per protocol, including repeated
  `-p` options. The CLI checks the combined list before starting the session.
  `vvv ssh` uses the first TCP mapping to guest port 22, including one inside a range.
* `--no-net` disables networking and clears published ports. Use `--net` to enable
  networking again with the saved proxy, DNS, MTU and loopback settings. Publish
  any needed ports again. Supplying another network option also enables networking.

## UDP reachability

Ordinary outbound UDP uses full-cone mappings by default. For example, if a game
sends from guest port 5000 to a discovery server and then to a player, both sends
share one mapping. A different player can send to that mapping first. The guest
sees each sender's original IP and port.

* Direct mode binds one wildcard host socket per guest IP and port. The host
  chooses the port. Machines on the LAN may reach it even if an upstream router
  blocks incoming Internet traffic.
* SOCKS5 mode shares one UDP association and its TCP control connection across
  destinations for each guest IP and port. The proxy and any other upstream NAT
  determine the public address, port and actual inbound reachability.
* A successful guest send starts or renews a 120-second timer. Inbound traffic
  cannot extend it. The backend drops invalid sources, including loopback,
  link-local, multicast, synthetic subnet and wrong-family addresses. Gateway
  loopback connections and explicit UDP forwards use separate sockets or mappings.

Treat a mapped UDP port as reachable by unsolicited senders. Use the guest
firewall to restrict inbound traffic. Applications using unconnected UDP sockets
should validate their peers. Connected UDP sockets retain guest kernel filtering.

## Upgrading existing sessions

Remove `--net-backend` from launch scripts. The supervisor now always uses
`vvv-net` when networking is enabled. Existing `net.backend = "rust"` entries
are accepted. A saved `"passt"` selection produces a migration warning. The next
save drops the selector. Legacy `net.mode = "auto"` becomes `"on"`, and explicit
`"off"` remains disabled. Use `vvv logs SESSION net` for the network log.

Replace passt-specific rules such as interface selectors or port exclusions
with explicit address and port lists. The CLI checks the result after applying
your overrides. For example, `vvv up demo --tcp-ports 127.0.0.1/2222:22 --udp-ports none`
replaces both lists without having to edit the saved file by hand.

## Data path

`vvv-net-core` accepts Ethernet frames and explicit elapsed time. It supplies DHCPv4
(`10.0.2.15/24` via `10.0.2.2`), ARP, NDP, SLAAC on a per-session ULA /64, router
advertisements from `fe80::1`, and gateway echo replies. It accepts temporary IPv6
addresses inside that prefix. The virtual link MTU defaults to 1500 and accepts
`--net-mtu` from 1280 through 1500.

The backend binds all published ports before creating the device socket. The
dispatcher keys TCP flows by both endpoints. An outbound SYN starts an
upstream connection attempt with a 15-second timeout. On success the relay feeds
the SYN into an independent smoltcp endpoint. Rejected connections receive
a reset without allocating TCP rings. Port forwards use active opens towards the
guest. A handshake, transfer or shutdown that stalls for 120 seconds times out.
An established connection with empty queues can remain idle indefinitely.

The relay consumes only bytes successfully written
upstream and reads only into available send space. For established connections it
processes up to 32 already queued packets before sending cumulative acknowledgments
and writing to the host. It never waits to fill a batch. Host and guest TCP handle their own
MSS, retransmission and path MTU. The virtual link requires no TAP, namespace or raw socket.

UDP reassembly rejects overlapping fragments and expires incomplete datagrams after
30 seconds. Responses larger than the link MTU are fragmented at the virtual endpoint.
For direct UDP on Linux, the socket error queue identifies the affected destination
and supplies path MTU feedback. Each mapping retains the last four outgoing packet
quotes (up to 128 bytes each). Delayed ICMP errors use the latest quote for the
reported destination. Errors without a matching quote are discarded. An unreachable
peer does not close the mapping for other peers.

For SOCKS5, Linux queries the connected relay path and accounts for encapsulation
and IP header size differences. When MTU feedback is unavailable, including on
macOS, the backend assumes a 1280-byte path after a message-size error.
Remote ICMP echo and arbitrary IP protocols are outside the transport proxy.
A SOCKS server can silently lose packets on its onward path.

The default limit is 512 combined flows (`vvv-net --max-flows`), 128 pending outbound
TCP opens, 256 listeners per protocol, and 64 incomplete UDP datagrams. Each TCP
endpoint has a 128 KiB receive ring and at least 64 KiB for sending to the guest.
Successful outbound connections and inbound forwards share an additional 32 MiB.
As that pool fills, new sockets step down from 1 MiB of send space to 512, 256,
128 and finally 64 KiB. smoltcp fixes the size at creation. An idle socket
keeps its share until the endpoint is dropped. With the default flow limit the
TCP rings together use at most 128 MiB. Changing the limit changes that bound to
192 KiB per flow plus at most 32 MiB, excluding queues and kernel buffers.

The frame channels hold 256 packets per direction.
Per-flow input queues hold 128 TCP packets or four UDP messages. Full queues may
drop packets. TCP retransmits, while UDP remains best effort. Explicit UDP forward mappings
expire after 60 seconds idle. An outbound UDP mapping counts once regardless of
peer count. Host file descriptor limits also apply.

Linux uses `vhost-core` with one split RX/TX queue pair and batched notifications.
With checksum offload and `HOST_TSO4` or `HOST_TSO6` negotiated, a guest can upload
many TCP segments as one logical packet. The device checks the IP family, TCP
headers, checksum offsets and segment size against the link MTU, then completes
the partial checksum. The guest-facing smoltcp endpoint consumes the data directly.
The host TCP connection uses its own segmentation. The guest MTU is unchanged.

For TCP downloads the backend requires `GUEST_CSUM` and the offload feature
for the connection's IP family (`GUEST_TSO4` or `GUEST_TSO6`). It delivers up to
16 KiB per IP packet, with the segment size derived from the guest MSS and link
MTU. The guest receives a partial TCP checksum and segmentation metadata. Each
packet fits into one receive buffer chain, which may span several writable
descriptors. Mergeable RX buffers remain disabled. Connections without the
required features use ordinary MTU-sized packets.

`vvv-net-core` pins [smoltcp 0.14.0 with the IPv6 transmit fix](https://github.com/thinxer/smoltcp/commit/538ee4b8de3c6075ebe957e16c71702d5740789d).
The fix lets packets carrying segmentation metadata exceed the MTU and
passes the segment size to the device. Cargo fetches the pinned Git revision
on first use. Run `cargo fetch --locked` before building offline.

When a published release includes both changes, switch `crates/net-core/Cargo.toml`
back to the registry, update `Cargo.lock` and rerun the dual-stack TCP tests and
both KVM download checks below.

The guest-to-backend frame channel can hold 256 frames of up to 65,589 bytes each
(14 bytes of Ethernet, 40 bytes of IPv6 and up to 65,535 bytes of payload).
Oversized TCP packets waiting in flow mailboxes share a separate 8 MiB budget.
The reverse channel holds up to 256 frames. Each offloaded TCP connection can
produce up to eight 16 KiB IP packets per output batch.

For a VMApple session the supervisor starts `vvv-net --ethernet --socket net.sock`
before the VM. The VM binds `net.nic` beside it and sends the eight bytes
`VVV-NET1`. The backend replies with the six-byte guest MAC and a little-endian
16-bit MTU. The VM repeats this handshake when the link is idle. If the
backend exits, the supervisor restarts it and the NIC reconnects through
the same path. Link changes are signaled to the guest. Existing connections
may need to be reopened. Each data datagram contains one Ethernet frame without a
virtio header. This path does not negotiate checksum or segmentation offload.

The portable executable accepts ordinary MTU-sized frames. Use
`--socket LOCAL --peer REMOTE --id 17` for a connected Unix datagram adapter. Bind
REMOTE first and exchange one Ethernet frame per datagram. Use the guest MAC printed
by the backend. The portable path builds for macOS. A native Virtualization.framework
launcher and MASQUE are outside this stage.

## Verification

```sh
cargo test --locked -p vvv-net-config -p vvv-net-core -p vvv-net-upstream -p vhost-net -p vvv-net -p vvv
cargo run --locked --release -p vvv-net-core --example tcp
cargo build --locked --release -p vvv-net
python3 tools/smoke/net.py --require-tso
python3 tools/smoke/net.py --require-tso --ipv6 --runs 5 --size-mib 1024
python3 tools/smoke/net.py --upload --runs 7
```

The Rust tests exercise frames, real loopback sockets, local SOCKS5 peers and in-memory
virtqueues. The example measures a pair of in-memory TCP endpoints without host I/O.
The smoke test requires Linux KVM, crosvm, cpio and the workspace AArch64 BusyBox
initramfs and kernel used by the KDE profile. It boots without a disk, checks the lease,
SLAAC, gateway pings and TCP port forwarding. It verifies a 4 MiB download and
uploads the same random file over IPv4 and IPv6, checking all three SHA-256 hashes.
Both host loopback families must be available for the smoke test. The script also
prints the guest's negotiated segmentation and mergeable buffer features when
available through sysfs. Use `--require-tso` to fail if the guest does not report
the checksum and TCP segmentation features for both directions and IP families.
Omit it for baseline comparisons.

### Profiling

Use `--runs N` for timed downloads or `--upload` for uploads (five by default).
Timed transfers and the verification download use IPv4 by default. Add `--ipv6`
to use the guest's IPv6 gateway and a host listener bound to `::1`. The verification
uploads always exercise both families. Transfers default to 256 MiB over direct
host loopback at MTU 1500 with two guest CPUs.
The upload test streams zeroes from BusyBox through TCP and waits for the host to confirm the
entire byte count. Both tests include the guest tools and the VM data path. Neither uses SOCKS5.
Use `VVV_NET_BIN` to compare release candidates without replacing a running binary.

The script reports individual rates, median rate and aggregate bytes divided by total
transfer time. Guest uptime has 10 ms resolution. Prefer larger transfers for high
rates. The backend CPU and context switch counters come from Linux procfs between
socket readiness and the inbound test. They include the VM boot and verification
traffic. CPU seconds per GiB uses only the timed bytes as its denominator.

On heterogeneous CPUs, record the affinity alongside results. By default the OS
schedules all processes normally. For a controlled run choose distinct CPU IDs from
`lscpu -e` and the allowed affinity mask. For example, on a machine with CPUs 5–9
available, this places the host server on 9, the backend on 5 and crosvm on 6–8.

```sh
taskset -c 9 python3 tools/smoke/net.py --ipv6 --runs 15 --size-mib 1024 --backend-cpu 5 --vm-cpus 6-8
taskset -c 9 python3 tools/smoke/net.py --ipv6 --upload --runs 15 --size-mib 1024 --backend-cpu 5 --vm-cpus 6-8
```

### TCP offload measurements

On an AArch64 Linux KVM host, the release builds below used the same BusyBox
guest and direct loopback test with 15 transfers of 1 GiB in each direction.
The host server ran on CPU 9, the backend on 5 and crosvm on 6–8. The guest
used MTU 1500. Both TSO builds negotiated IPv4 and IPv6 uploads. The IPv4-only
download experiment negotiated `GUEST_TSO4`. The dual-stack build
also negotiated `GUEST_TSO6` with the pinned smoltcp fix.

| Guest traffic | Build | Median Gbit/s | Aggregate Gbit/s | Backend CPU s/GiB |
| --- | --- | ---: | ---: | ---: |
| IPv4 upload | Before TSO (022195f) | 9.14 | 8.06 | 0.773 |
| IPv4 upload | Dual-stack TSO | 13.42 | 10.92 | 0.691 |
| IPv4 download | Before TSO | 20.95 | 20.62 | 0.407 |
| IPv4 download | IPv4 download TSO | 33.04 | 33.04 | 0.218 |
| IPv4 download | Dual-stack TSO | 37.35 | 34.36 | 0.218 |
| IPv6 upload | Before TSO | 7.95 | 7.44 | 0.817 |
| IPv6 upload | Dual-stack TSO | 15.34 | 11.91 | 0.620 |
| IPv6 download | Before TSO | 19.98 | 19.70 | 0.420 |
| IPv6 download | IPv4 download TSO | 4.41 | 4.54 | 1.021 |
| IPv6 download | Dual-stack TSO | 34.36 | 30.03 | 0.234 |

Negotiating only `GUEST_TSO4` affected the entire RX queue while IPv6 downloads
still used MTU-sized packets. In separate instrumented runs, the Linux guest
supplied 18 writable descriptors (69,612 bytes) for a 1,514-byte IPv6 frame with
`GUEST_TSO4` enabled and one descriptor (1,530 bytes) with it disabled.
Disabling that feature restored IPv6 downloads to 19.52 Gbit/s median in a
control run. Dual-stack TSO lets both families use those large receive buffers.

Individual rates varied substantially. Repeating the download tests with the
integrated build gave medians of 25.26 Gbit/s for IPv6 and 30.68 Gbit/s for
IPv4. Backend CPU time was 0.254 and 0.235 seconds per GiB respectively.

The 16 KiB limit was selected in a separate nine-transfer IPv4 download
comparison. Both 8 and 16 KiB achieved a
median 30.68 Gbit/s, with lower backend CPU time at 16 KiB. The 32 KiB and
65,535-byte limits measured 20.95 and 16.21 Gbit/s respectively.
