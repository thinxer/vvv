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
- **Standalone Venus ICD (`26.2.7`):** Build `libvulkan_virtio.so` via [`tools/build-guest-venus-icd.sh`](../tools/build-guest-venus-icd.sh) from [`patches/mesa/venus-26.2.7/`](../patches/mesa/venus-26.2.7/) for guest Vulkan Video decode (`VK_VVV_venus_video_decode`). On Debian 13, install under `/usr/lib/aarch64-linux-gnu/vvv/libvulkan_virtio.so` (inside `/usr/lib/` so Firefox's RDD seccomp policy permits `dlopen()`) and divert `/usr/share/vulkan/icd.d/virtio_icd.json` with `dpkg-divert --local --rename --add` so `apt upgrade mesa-vulkan-drivers` does not overwrite it.
- See [`docs/venus-host-workarounds.md`](venus-host-workarounds.md#guest-mesa-patches-patchesmesa) for the full patch table and drop conditions.

### 3. AArch64 `crosvm` Binary & GICv3 ITS (`guest/run-crosvm.sh`)

- [`guest/run-crosvm.sh`](../guest/run-crosvm.sh) and [`guest/start-session.sh`](../guest/start-session.sh) prefer `crosvm/target/release/crosvm` over `target/debug/crosvm` when `CROSVM_BIN` is unset.
- On `aarch64`, [`guest/run-crosvm.sh`](../guest/run-crosvm.sh) defaults `CROSVM_IRQCHIP="kernel[allow-vgic-its]"` (overridable via `CROSVM_IRQCHIP`). GICv3 ITS switches virtio PCI devices from legacy level-triggered `INTx` to edge-triggered `ITS-PCI-MSIX-*` interrupts and allows routing individual MSI-X vectors via `/proc/irq/<n>/smp_affinity_list`.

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
cat /sys/module/kvm/parameters/halt_poll_ns
pidstat -u -t -p "$(pgrep -x crosvm)" 3 1
```
