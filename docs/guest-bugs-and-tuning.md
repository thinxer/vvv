# Guest Bugs and Performance Tuning Notes

Notes from running unmodified and tuned AArch64 desktop guests (Debian 13 GNOME Wayland / Arch KDE Wayland) under `crosvm` + `vvv-bridge` (`venus-renderer`) on an AArch64 NVIDIA GB10 host.

For host-side NVIDIA/Venus Vulkan quirks and [`patches/mesa/`](../patches/mesa/) summaries, see [`docs/venus-host-workarounds.md`](venus-host-workarounds.md).

---

## Part 1 — Guest Bugs & Workarounds

### 1. Firefox ESR (`153.8.0esr-1~deb13u1`) disables `HwDecodedVideoZeroCopy` on Zink

- **Symptom:** During hardware-decoded video playback in Firefox ESR under Debian GNOME Wayland, `vvv-bridge` CPU stays high (~40.9% `%sys`) because Firefox falls back to software readback of decoded DMABUF video frames instead of zero-copy GL/EGL texture import (`UseEGL=1 HwDecodedVideoZeroCopy=0`).
- **Root cause:** In `gfxPlatformGtk::InitPlatformHardwareVideoConfig` (`gfx/thebes/gfxPlatform.cpp`), Firefox ESR rejects hardware-decoded video zero-copy unless a narrow allowlist condition passes, blocking `zink Vulkan ...` even when VA-API/DMABUF import works.
- **Upstream status:** Fixed upstream in Mozilla **Bug 2045970** (`64a3caf21350`, 2026-08-13). Drop the guest workaround once Debian ESR picks up Bug 2045970 (or Firefox >= that fix is installed).
- **Temporary Debian guest workaround:** On `/usr/lib/firefox-esr/libxul.so` (`153.8.0esr-1~deb13u1`, original backup saved in guest at `/usr/lib/firefox-esr/libxul.so.orig`, SHA-256 `2809ab0f80f7249c246f946d894429351ec80c9a14f493f38eb060b2a07bbe47`), patch the zero-copy guard at file offset `0x42ef6c0` (ELF virtual address `0x42ff6c0` inside the `R E` segment at offset `0x3103ae0` / vaddr `0x3113ae0`):
  - Original instruction: `0x36000e20` (`tbz w0, #0, 0x42ff884`)
  - Patched instruction: `0xd503201f` (`nop`), resulting SHA-256 `a4404d479c7b945139e600b2a92acc1b70a22f0cd128edef38d85572cf9aac31`
- **Measured effect:** Enables `UseEGL=1 HwDecodedVideoZeroCopy=1` during 1080p60 playback and cuts `vvv-bridge` `%sys` roughly 3× (from `~40.9%` down to `~13.7–15.3%`).

### 2. Guest Mesa Zink / Venus Patches (`patches/mesa/`)

- **Debian `trixie-backports` Zink (`26.1.6`):** Build `libgallium-26.1.6-1~bpo13+1.so` in Podman via [`tools/build-guest-zink.sh`](../tools/build-guest-zink.sh) from [`patches/mesa/zink-26.1.6-bpo13/`](../patches/mesa/zink-26.1.6-bpo13/) to fix `VkBufferView` cache-key leaks, VBO batch tracking at HiDPI scale `2.0`, RDD seccomp-blocked physical memory detection (`sysconf(_SC_PHYS_PAGES)`/`sysinfo()`), and `dri_drawable` damage-rect races in Firefox ESR.
- **Standalone Venus ICD (`26.2.7`):** Build `libvulkan_virtio.so` via [`tools/build-guest-venus-icd.sh`](../tools/build-guest-venus-icd.sh) from [`patches/mesa/venus-26.2.7/`](../patches/mesa/venus-26.2.7/) for guest Vulkan Video decode and [H.264/HEVC encode](verification.md#arch-gnome-video-encoding). On Debian 13, install under `/usr/lib/aarch64-linux-gnu/vvv/libvulkan_virtio.so` (inside `/usr/lib/` so Firefox's RDD seccomp policy permits `dlopen()`) and divert `/usr/share/vulkan/icd.d/virtio_icd.json` with `dpkg-divert --local --rename --add` so `apt upgrade mesa-vulkan-drivers` does not overwrite it.
- See [`docs/venus-host-workarounds.md`](venus-host-workarounds.md#guest-mesa-patches-patchesmesa) for the full patch table and drop conditions.

### 3. AArch64 `crosvm` Binary & GICv3 ITS (`crates/vmm`)

- [`crates/vmm`](../crates/vmm/src/provision.rs) prefers `crosvm/target/release/crosvm` over `target/debug/crosvm` when `CROSVM_BIN` is unset.
- On `aarch64`, [`crates/vmm`](../crates/vmm/src/supervisor.rs) defaults `--irqchip kernel[allow-vgic-its]` (overridable via `CROSVM_IRQCHIP`). GICv3 ITS switches virtio PCI devices from legacy level-triggered `INTx` to edge-triggered `ITS-PCI-MSIX-*` interrupts and allows routing individual MSI-X vectors via `/proc/irq/<n>/smp_affinity_list`.

### 4. Custom Guest Kernel Build Pitfalls (`7.3.7-vvv-virt`)

When building `7.3.7-vvv-virt` via [`tools/build-guest-kernel.sh`](../tools/build-guest-kernel.sh) inside `debian:trixie-slim`:

1. **`resolve_btfids` use-after-free (`CONFIG_DEBUG_INFO_BTF=y`):** Linux `7.3.7` hits a stale-pointer bug in `tools/bpf/resolve_btfids/main.c` when processing `DECL_TAG_KFUNC` (`KF_IMPLICIT_ARGS`). [`patches/kernel/7.3.7/0001-resolve_btfids-preserve-tag-and-parameter-names.patch`](../patches/kernel/7.3.7/0001-resolve_btfids-preserve-tag-and-parameter-names.patch) duplicates tag/parameter names with `strdup()` before modifying the BTF object.
2. **Uncompressed kernel modules (`# CONFIG_MODULE_COMPRESS is not set`):** Debian 13's `kmod` package in `trixie-slim` is built without zlib decompression, so `depmod` skips `.ko.gz` modules and leaves `modules.dep` / `modules.alias` incomplete. Keeping modules uncompressed in [`patches/kernel/7.3.7/vvv-virt.fragment`](../patches/kernel/7.3.7/vvv-virt.fragment) avoids empty dependency maps while the outer `gzip -9` initramfs still compresses them on disk.
3. **`scx_lavd` ftrace check:** `scx_lavd` requires `/proc/sys/kernel/ftrace_enabled`, which needs `CONFIG_FUNCTION_TRACER=y` and `CONFIG_DYNAMIC_FTRACE=y` in addition to `CONFIG_SCHED_CLASS_EXT=y`.

---

## Part 2 — Guest Performance Tuning (Reducing Host `crosvm` `%sys`)

### Root Cause of High Host `crosvm` `%sys`

With host KVM halt polling active (`/sys/module/kvm/parameters/halt_poll_ns` = `500000` ns), every guest vCPU waking out of `WFI` repeatedly spins/exits through host KVM in kernel mode (`%sys`). On an 8-vCPU Alpine `7.3.7-2-virt` (`CONFIG_HZ=1000`, EEVDF) guest playing 1080p60 video (~5% actual guest CPU usage), three factors amplified host `crosvm` `%sys` to **`145.7%`**:

1. **1000 Hz guest timer ticks:** `CONFIG_HZ=1000` generated `~3,660/s` `tick_nohz_handler` timer interrupts (`4,570/s` total `arch_timer`).
2. **Wakeup fanout across all 8 vCPUs:** Uncompacted EEVDF spread light Firefox/GNOME/audio threads across all 8 vCPUs, producing `~7,043/s` cross-CPU `IPI1` rescheduling/function-call wakes.
3. **Scattered virtio device IRQs:** Even with a compacting scheduler, `virtio6-control` (`~710–750/s` on `c2`) and `virtio8-virtsnd-tx` (`100/s` on `c6`) woke otherwise-idle vCPUs directly, triggered pinned per-CPU `kworker` threads, and generated `IPI5` (`irq_work`) kicks back into `scx_lavd`.

---

### 1. Custom Guest Kernel (`7.3.7-vvv-virt`)

[`tools/build-guest-kernel.sh`](../tools/build-guest-kernel.sh) builds Linux `7.3.7-vvv-virt` from Alpine's `virt` base config ([`patches/kernel/7.3.7/virt.aarch64.config`](../patches/kernel/7.3.7/virt.aarch64.config)) merged with [`patches/kernel/7.3.7/vvv-virt.fragment`](../patches/kernel/7.3.7/vvv-virt.fragment) and installs the image and initramfs into `.local/guest/` (referenced via `guest/vmlinux-virt.elf` -> `../.local/guest/vmlinux-virt.elf` and `guest/initramfs-arm64.img` -> `../.local/guest/initramfs-arm64.img`):

- `CONFIG_HZ_100=y` / `CONFIG_HZ=100` (cuts `tick_nohz_handler` ~4.9×: `3,660/s` → `747/s`)
- `CONFIG_NO_HZ_FULL=y`, `CONFIG_RCU_NOCB_CPU=y`, `CONFIG_RCU_NOCB_CPU_DEFAULT_ALL=y`, `CONFIG_RCU_LAZY=y`, `# CONFIG_RCU_LAZY_DEFAULT_OFF is not set`
- `CONFIG_SCHED_CLASS_EXT=y`, `CONFIG_BPF_SYSCALL=y`, `CONFIG_BPF_JIT=y`, `CONFIG_BPF_JIT_ALWAYS_ON=y`, `CONFIG_DEBUG_INFO_BTF=y`
- `CONFIG_FUNCTION_TRACER=y`, `CONFIG_DYNAMIC_FTRACE=y` (required by `scx_lavd`)
- `CONFIG_PARAVIRT=y`, `CONFIG_PARAVIRT_TIME_ACCOUNTING=y` (Arm64 PV stolen-time accounting in `/proc/stat` and scheduler `rq->clock_task`)
- `CONFIG_IKCONFIG=y`, `CONFIG_IKCONFIG_PROC=y`

---

### 2. Dynamic Core Compaction (`scx_lavd v1.1.5`)

Build the guest scheduler binary via [`tools/build-guest-scx.sh`](../tools/build-guest-scx.sh) (outputs `.local/guest/scx_lavd`), install it to `/usr/local/bin/scx_lavd`, and run it via `/etc/systemd/system/scx-lavd.service`:

```ini
[Unit]
Description=sched_ext LAVD scheduler with dynamic core compaction
After=local-fs.target

[Service]
Type=simple
ExecStart=/usr/local/bin/scx_lavd --autopilot --no-freq-scaling --no-ovrflw-extend
Restart=on-failure
RestartSec=2

[Install]
WantedBy=multi-user.target
```

Key flag findings from source inspection (`scx v1.1.5`) and live testing:

- **`--no-ovrflw-extend` is critical:** By default, `ops.select_cpu()` calls `find_cpu_for_ovrflw_extend()`, which proactively adds idle CPUs (`c3..c7`) to `ovrflw_cpumask` whenever brief Firefox/GNOME IPC bursts collide on the 1–2 active CPUs. Disabling overflow-set extension keeps `vcpu3–7` mostly asleep during video playback while `do_core_compaction()` / `calc_nr_active_cpus()` still scales cleanly up to all 8 vCPUs under sustained parallel load (verified with a 2s 6-worker CPU burst scaling `# ACT CPU` `1 → 8 → 1`).
- **`--autopilot` vs `--powersave`:** On 8 symmetric, non-SMT vCPUs with no kernel Energy Model, `powersave` and `balanced` build identical CPU preference orders (`primary CPUs: [0]`, `overflow CPUs: [1..7]`), and both use the same 50%-per-CPU compaction rule with 25% headroom. `--powersave` only matters above >50% total utilization (keeping core compaction on instead of switching to `performance`).
- **`--warm-cpu-us` is not needed:** Live tests with `0`, `500`, and `2000` µs all landed within playback jitter (`33.3–38.0%` `%sys`). In `scx_lavd`, the warm-CPU wait path skips latency-critical tasks (`lat_cri < thr_lat_cri`, while playback `LAT-CR%` is ~50–55%), and with `--no-ovrflw-extend` + IRQ pinning `# ACT CPU` is already `1` most of the time.

---

### 3. Persisting Virtio IRQ Co-Location on `CPU 0`

Co-locating high-rate non-block virtio IRQs onto `scx_lavd`'s primary CPU (`CPU 0`) stops `virtio6-control` (`~710–750/s` GPU), `virtio8-virtsnd-tx` (`100/s` audio), and `virtio9-*` (net) from waking idle vCPUs (`c2`, `c6`, `c1`), waking pinned `kworker` threads (which otherwise keep those CPUs in `ovrflw_cpumask`), and generating cross-CPU `IPI5` (`irq_work`) kicks.

Persisted in the `debian-gnome` guest via `/usr/local/sbin/vvv-pin-virtio-irqs` (`chmod 0755`) and `/etc/systemd/system/vvv-irq-affinity.service` (enabled on `multi-user.target`):

```sh
#!/bin/sh
set -eu
TARGET_CPU="${1:-0}"
for d in /sys/kernel/irq/*; do
    [ -r "$d/actions" ] || continue
    irq="${d##*/}"
    action="$(cat "$d/actions")"
    case "$action" in
        virtio*-control|virtio*-cursor|\
        virtio*-input.*|virtio*-output.*|\
        virtio*-virtsnd-*|\
        virtio*-requestq|\
        virtio*-events)
            if [ -w "/proc/irq/$irq/smp_affinity_list" ]; then
                printf '%s\n' "$TARGET_CPU" > "/proc/irq/$irq/smp_affinity_list" 2>/dev/null || true
            fi
            ;;
    esac
done
```

Matching by `/sys/kernel/irq/*/actions` avoids hardcoded IRQ numbers and intentionally leaves `blk-mq`-managed `virtio*-req.*` block queues untouched.

```ini
[Unit]
Description=Pin non-blk-mq virtio IRQs to CPU 0 for scx_lavd core compaction
After=local-fs.target systemd-udev-trigger.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/local/sbin/vvv-pin-virtio-irqs 0

[Install]
WantedBy=multi-user.target
```

---

### Measured Progression (1080p60 Bilibili Playback, Host `halt_poll_ns = 500000`)

All measurements below were taken after the Firefox zero-copy patch:

| Setup | Host `crosvm` `%sys` | Host `crosvm` total CPU | Guest IRQs/s | Notes |
|---|---:|---:|---:|---|
| Alpine `7.3.7-2-virt` (`HZ=1000`, EEVDF, 8 vCPUs) | 145.7% | 178.7% | 12,715 | `4,570/s arch_timer`, `7,043/s IPI1` |
| Static `taskset` 2 vCPUs (`0,2`, `HZ=1000`) | 58.1% | 86.1% | 7,230 | Reference cap (fixed 2 vCPUs) |
| Static `taskset` 1 vCPU (`2`, `HZ=1000`) | 28.0% | 50.7% | 3,118 | Reference cap (fixed 1 vCPU) |
| `7.3.7-vvv-virt` + `scx_lavd` (`--autopilot --no-freq-scaling`) | 90.0–94.0% | 143.7–150.7% | ~11,053–11,095 | `arch_timer` ~1,562–1,590/s; overflow extends to all 8 vCPUs |
| `+ --no-ovrflw-extend` (IRQs on `0-7`) | 76.3% | 121.0% | 9,861 | `vcpu3–7` drop to `0.00–1.00% %sys`; `c2`/`c6` kept awake by IRQs |
| `+ --no-ovrflw-extend` + virtio IRQs pinned to `CPU 0` | 37.0% | 71.7% | 5,056 | `1,970/s IPI0`, `1,069/s arch_timer` |
| `+ --warm-cpu-us 500` + IRQs on `CPU 0` (2 runs) | 33.3–38.0% | 70.3–75.0% | 4,960–5,427 | Within playback variance of `--warm-cpu-us 0` |
| Minimal `--no-ovrflw-extend` + `vvv-irq-affinity.service` sanity check | 43.0% | 81.3% | 6,336 | Caught an `# ACT CPU = 5` playback burst at sample start |

---

## Part 3 — Host Power & KVM `halt_poll_ns` Tuning (NVIDIA GB10)

### 1. GB10 CPPC Governor & `EPP` (`cppc_cpufreq`)

- **Host CPU complex (`7.0.0-1025-nvidia`):** 20 asymmetric cores on `cppc_cpufreq` (`acpi_idle` with `LPI-0` `CoreIdle-WFI` and `LPI-1` `CoreIdle-OFF`):
  - **10 × Cortex-A725:** `cpu0–4` and `cpu10–14`, `338 – 2,808 MHz` (`nominal_perf = 108`, `lowest_perf = 13`)
  - **10 × Cortex-X925:** `cpu5–9` and `cpu15–19`, `1,378 – 3,900 MHz` (`nominal_perf = 150`, `lowest_perf = 53`)
- **Stock lock at max clock:** `CONFIG_CPU_FREQ_DEFAULT_GOV_PERFORMANCE=y` plus `/usr/lib/systemd/system/nv-cpu-governor.service` sets `scaling_governor=performance`, `auto_select=1`, and `energy_performance_preference_val=0` on all 20 policies, holding delivered clocks near max (`~2,777 MHz` on A725 and `~3,900 MHz` on X925).
- **`EPP=0` ignores `schedutil`:** Switching to `schedutil` while leaving `EPP=0` lowered Linux's requested `scaling_cur_freq` (`338 MHz` / `1,601 MHz`), yet CPPC firmware with `auto_select=1` still delivered `2,780 MHz` (A725) and `3,891 MHz` (X925).
- **`EPP=1` is the sweet spot:** Raising `energy_performance_preference_val` from `0` to `1` allows CPPC firmware to clock down at low utilization (`447–473 MHz` A725 / `2,009–2,018 MHz` X925, cooling `thermal_zone0..6` avg from `55.7–56.3 °C` down to `52.0–52.2 °C` and GPU temp `53 -> 50 °C` while keeping `crosvm` at `152–153%`). Higher EPP (`64`, `128`) or `auto_select=0` (direct `schedutil`: `415 / 1,460 MHz`, boost up to `2,845 / 3,948 MHz`) only cools `~0.2–0.6 °C` further while clamping X925 lower under bursty VM load (`crosvm` `165–197%`).
- **Telemetry limits:** Linux exposes no CPU or total-system wattmeter on GB10 (`/sys/class/powercap` is empty; `hwmon` exposes temperatures only; `nvidia-smi` reports GPU power draw at `~17.6–18.5 W` in `P0`, while `Module Power Readings` and `GPU Memory Power Readings` report `N/A`). Use `acpi_cppc/feedback_ctrs` delivered MHz, `cpuidle` `LPI-1` residency, and `thermal_zone0..6` as proxies (or an external wall/PD meter for total watts).

Persisted via `/etc/systemd/system/nv-cpu-governor.service.d/override.conf` (`Type=oneshot` is needed so multiple `ExecStart=` lines override the vendor `Type=idle` unit):

```ini
[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=
ExecStart=/usr/bin/cpupower frequency-set -g schedutil
ExecStart=/bin/sh -c 'for f in /sys/devices/system/cpu/cpufreq/policy*/auto_select /sys/devices/system/cpu/cpufreq/policy*/energy_performance_preference_val; do [ -w "$f" ] && echo 1 > "$f"; done'
```

### 2. Host KVM `halt_poll_ns` (`500000` → `0`)

When a guest vCPU drains its pending work/interrupts and executes `WFI`, KVM's `kvm_vcpu_block()` busy-polls for up to `halt_poll_ns` nanoseconds in host kernel mode (`%sys`) before sleeping. Under `schedutil`, `auto_select=1`, `EPP=1` with 1080p60 Bilibili playback active in `debian-gnome`:

| `halt_poll_ns` | `crosvm` `%sys` / `%guest` / tot | A725 / X925 deliv MHz | `tz0..6` avg | `virtio6-ctrl` / `virtsnd-tx` | `100 µs` wake p50 / p95 | `5 ms` wake p50 / p95 |
|---:|---:|---:|---:|---:|---:|---:|
| `500000` | **80.60%** / 74.60% / 157.00% | 435 / 1,923 | 52.30 °C | 538.3 / 93.7 | +55.3 / +77.2 µs | +92.8 / +288.9 µs |
| `200000` | **24.40%** / 93.00% / 121.00% | 464 / 1,560 | 51.69 °C | 603.1 / 93.4 | +59.6 / +214.6 µs | +102.8 / +355.9 µs |
| `100000` | **17.60%** / 94.00% / 114.80% | 449 / 1,476 | 51.53 °C | 529.9 / 93.4 | +64.2 / +228.2 µs | +109.1 / +362.2 µs |
| `50000` | **15.00%** / 98.60% / 116.80% | 440 / 1,501 | 51.56 °C | 601.5 / 93.4 | +67.4 / +101.4 µs | +103.2 / +423.1 µs |
| `0` | **12.40%** / 90.20% / 107.00% | 443 / 1,470 | 51.46 °C | 621.9 / 94.4 | +69.1 / +123.3 µs | +102.8 / +408.9 µs |
| `0` (+15s) | **11.40%** / 100.80% / 115.80% | 436 / 1,513 | **51.16 °C** *(min 49.8)* | 634.3 / — | — | — |

- **Trade-off:** Active interrupt bursts are already drained back-to-back via vGICv3 ITS LPIs before the vCPU ever executes `WFI`. `halt_poll_ns = 0` avoids `500 µs` spin misses on millisecond-scale desktop/media idle gaps (cutting `crosvm` `%sys` nearly 7× and allowing X925 to settle down to `~1.47–1.51 GHz`), at a cost of only `~14 µs` median (`~46 µs` p95) on `100 µs` timer wakeups. If running QD=1 synchronous NVMe I/O or sub-`100 µs` RPC/futex ping-pong workloads in the VM, `50000` (`50 µs`) keeps short-wake polling while still eliminating most of the `500000` spin cost.
- **Persistence:** Because `CONFIG_KVM=y` is built-in on `7.0.0-1025-nvidia` (not a loadable module), `/etc/modprobe.d/` does not apply; persisted via `/etc/tmpfiles.d/kvm-halt-poll.conf`:

```text
w /sys/module/kvm/parameters/halt_poll_ns - - - - 0
```

### 3. Host Core Compaction (`scx_bpfland` via apt `scx`)

- **Why stock EEVDF cannot power down a cluster on GB10:** GB10 has two CPU `pm_genpd` power domains — Cluster 0 (`ACPI0010:256`, `cpu0–9`, 8 MiB L3, `A725 cap=718`, `X925 cap=997`) and Cluster 1 (`ACPI0010:257`, `cpu10–19`, 16 MiB L3, `A725 cap=731`, `X925 cap=1017–1024`) — plus Package (`ACPI0010:4096`). Because per-cluster core capacities differ slightly within the shared frequency domains, Linux `7.0.0-1025-nvidia` fails to build an Energy Model (`EM: CPUs of 0-4,10-14 must have the same capacity`; `EM: CPUs of 15-19 must have the same capacity`), leaving stock EEVDF without EAS so it scatters `crosvm_vcpu` and helper threads across both clusters (`0.0%` Cluster 0 and Cluster 1 power-down during playback).
- **Package & systemd setup:** Installed `scx` (`1.1.2-1ppa1~ubuntu24.04.1`) from the pre-configured Canonical/NVIDIA PPA (`canonical-nvidia/nvidia-desktop-edge`), which ships `/usr/lib/systemd/system/scx.service`, `/etc/default/scx`, `/usr/sbin/scx_bpfland` (`1.1.2`), and `/usr/sbin/scx_cosmos` (`1.1.5`). *(Note: apt `scx_lavd 1.1.2` fails the Linux `7.0.0-1025-nvidia` BPF verifier in `arena_init` / `sdt_alloc.bpf.c:114`.)*
- **Configuration (`/etc/default/scx`):**

```sh
SCX_SCHEDULER=scx_bpfland
SCX_FLAGS='-m 0xffc00 -f -P'
```

- Ordered after `nv-cpu-governor.service` via `/etc/systemd/system/scx.service.d/override.conf` and enabled with `sudo systemctl enable --now scx.service`:

```ini
[Unit]
After=nv-cpu-governor.service
```

- **Flag breakdown (`scx_bpfland` `1.1.2`):**
  - `-m 0xffc00` (`--primary-domain`): hex CPU bitmask for `cpu10–19` (Cluster 1 — 16 MiB L3, higher-binned cores, same cluster as host `IRQ 429 nvidia` on `cpu11`). Packs normal load into Cluster 1 so Cluster 0 can enter `pm_genpd` power-down, while overflowing seamlessly to `cpu0–9` when saturated.
  - `-f` (`--cpufreq`): enables `scx_bpfland`'s `scx_bpf_cpuperf_set()` updates to `schedutil`. Unlike `scx_cosmos 1.1.5` (which floors `<= 25%` CPUs up to `512/1024`, causing `scaling_cur_freq` / `htop` to report `~2,503 MHz` on idle cores), `scx_bpfland` passes `perf_lvl` directly so `scaling_cur_freq` drops to `338 MHz` (A725) / `1,378 MHz` (X925) on idle cores. *(Note: actual delivered silicon clocks are governed autonomously by CPPC `auto_select=1` + `EPP=1` regardless of `scaling_cur_freq`.)*
  - `-P` (`--preferred-idle-scan`): prefers higher-capacity idle cores (`[19, 15..18, 5..9, 10..14, 0..4]`) within the primary domain first, keeping all 8 `crosvm_vcpu` threads on `X925-C1` (`15–19`), letting A725 cores sleep `75.5%` in `LPI-1`, and preferring `X925-C0` (`5–9`) before `A725-C0` (`0–4`) on overflow.

#### Active 1080p60 Playback Comparison (Host `schedutil`, `auto_select=1`, `EPP=1`, `halt_poll_ns=0`)

| Scheduler / Flags | C0 (`0–9`) Power-Down | A725 `deliv` / `scaling_cur` (`htop`) / `LPI1` | X925 `deliv` / `scaling_cur` (`htop`) / `LPI1` | `crosvm_vcpu` (`A0/X0/A1/X1`) | `crosvm` CPU (`tot`) | `virtio6-ctrl` | `tz0..6` avg |
|---|---:|---|---|---|---:|---:|---:|
| Stock EEVDF *(heavier scene)* | `0.0%` | `438` / — / `39.0%` | `1,529` / — / `38.5%` | — | `110.6%` | `588/s` | `47.1 °C` |
| `scx_cosmos -m 10-19` *(earlier / 15:04 re-check)* | `79.6–82.9%` | `420–437` / `2,018–2,534` / `57.0–57.9%` | `1,500–1,506` / `2,101–2,185` / `53.1–53.7%` | `0/1/0/7` – `0/4/0/4` | `78.0–89.4%` | `452–576/s` | `48.49–48.64 °C` |
| `scx_bpfland -m 0xffc00 -f` | `83.7%` | `471.8` / `748.9` / `58.61%` | `1,514.4` / `1,899.5` / `54.67%` | `0/1/0/7` | `78.4%` | `483.4/s` | `48.17 °C` |
| `scx_bpfland -m 0xffc00 -f -P` | `80.9%` | `390.7` / `826.2` / `75.46%` | `1,528.5` / `1,859.4` / `50.77%` | `0/0/0/8` | `77.6%` | `505.1/s` | `48.19 °C` |

- **Burst spillover verified:** Under a 14-worker `1.5s` host CPU burst on `scx_bpfland -m 0xffc00 -f -P`, Cluster 1 (`10–19`) averaged `89.0%` (`10/10` CPUs `>30%`) and overflow spilled across all of Cluster 0 (`0–9`) at `71.4%` (`10/10` CPUs `>30%`); `2.0s` after the burst finished, Cluster 0 returned to `0.5%` avg (`0/10` CPUs `>30%`) while Cluster 1 carried `21.9%`.

---

### Verification Commands

Inside the guest:

```sh
cat /sys/kernel/sched_ext/state
cat /sys/kernel/sched_ext/root/ops
/usr/local/bin/scx_lavd --monitor 1

for d in /sys/kernel/irq/*; do
    [ -r "$d/actions" ] || continue
    irq="${d##*/}"
    action="$(cat "$d/actions")"
    case "$action" in
        virtio*)
            printf "%4s %-22s affinity=%-5s effective=%s\n" \
                "$irq" "$action" \
                "$(cat "/proc/irq/$irq/smp_affinity_list")" \
                "$(cat "/proc/irq/$irq/effective_affinity_list")"
            ;;
    esac
done | sort -n
```

On the host:

```sh
systemctl is-enabled scx.service && systemctl is-active scx.service
cat /sys/kernel/sched_ext/state
cat /sys/kernel/sched_ext/root/ops
sort -u /sys/devices/system/cpu/cpufreq/policy*/scaling_governor
sort -u /sys/devices/system/cpu/cpufreq/policy*/auto_select
sort -u /sys/devices/system/cpu/cpufreq/policy*/energy_performance_preference_val
cat /sys/module/kvm/parameters/halt_poll_ns
pidstat -u -t -p "$(pgrep -x crosvm)" 3 1
```

## Transparent huge pages for guest RAM

`vvv up demo --hugepages` passes `--hugepages` to crosvm or crosvm-vmapple, which advises the kernel to use transparent huge pages (THP) for the guest RAM memfd. On a 4 KiB GB10 host, eligible faults can allocate 2 MiB pages and fall back to 4 KiB pages. No reserved HugeTLB pool or guest kernel change is needed.

Both VMMs allocate RAM on demand. Linux balloon free-page reporting works as before. [VMApple](../crates/vmapple/README.md) aligns the RAM mapping and its file offset to 2 MiB while preserving the guest's 16 KiB page size. VMApple has no free-page reporting, so host memory usage can stay high after guest applications exit.

The host must allow THP for shared memory. Check the bracketed values before changing anything. The [optional systemd-tmpfiles example](../examples/host/vvv-thp.conf) sets the 2 MiB shmem policy to `advise` for all processes that request huge pages and leaves the top-level shmem policy unchanged. It also changes the **host-wide** THP defragmentation policy to `defer`, which moves compaction off the allocation path. Review both settings for other workloads on the host. `vvv` never writes sysfs.

```sh
thp=/sys/kernel/mm/transparent_hugepage
cat "$thp/shmem_enabled" "$thp/hugepages-2048kB/shmem_enabled" "$thp/defrag"
sudo install -m 0644 examples/host/vvv-thp.conf /etc/tmpfiles.d/vvv-thp.conf
sudo systemd-tmpfiles --create /etc/tmpfiles.d/vvv-thp.conf
```

To revert the host configuration, remove the installed file and restore the previous sysfs values or reboot.

`vvv status demo` shows the requested policy in `hugepages_requested`. To check actual coverage after the guest has touched RAM, use the reported `vm_pid` and compare `ShmemPmdMapped` with `Rss` for the `memfd:crosvm_guest` mapping in `/proc/<vm_pid>/smaps`. The `hg` flag in `VmFlags` confirms the advice even when coverage is zero.
