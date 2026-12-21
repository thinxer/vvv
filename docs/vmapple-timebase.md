# Running VMApple with a 24 MHz Mach clock on GB10

**The guest can expose 24 million Mach ticks per second with stock Linux
KVM.** The experimental `--mach-24mhz` option works with the tested macOS
27.3 VMApple boot kernel collection, build 26C62. It leaves the Arm counter
and host timer at 1 GHz. Simply announcing 24 MHz would make 1 real second
appear to take 41.67 seconds and a 10 ms timer expire in 0.24 ms.

On the original guest, CoreAudio used a 24 MHz conversion while XNU
reported 1 GHz. With audio enabled, Safari sometimes jumped past 12,000
seconds on a 213-second video. [Swift deadlines](https://github.com/swiftlang/swift/blob/main/stdlib/public/Concurrency/DispatchGlobalExecutor.cpp#L243-L257)
also assume 125/3 ns per tick. The guest-side approach follows the
[clock conversion in Droid-VM](https://github.com/Droid-VM/macOS-DroidVM/blob/610ec4aeea0f2ffc0ef1becf9ada6935cae2a07f/patches/xnu-12377/0040-k27-a-24-MHz-timebase-for-userspace-over-the-host-s-.patch).
[KVM's counter offset](https://docs.kernel.org/virt/kvm/api.html#kvm-arm-set-counter-offset)
changes the origin of the counter. Its rate stays the same.

## Boot the prebuilt kernel in an isolated guest

Build [the VMApple binaries and firmware](../crates/vmapple/README.md).
Run `tools/vmapple/pvg/bootstrap` when changing the firmware profile.
A host renderer rebuild does not require new firmware. Keep existing
restore-specific configuration entries with their original guest.
Set `base` to the directory with the offline `disk`, `aux` and original
restore `config.cpio` from build 26C62. If the restore bundle is separate,
add `--restore-bundle PATH`. Preparation reads the original configuration
and appends the platform entries. The already merged configuration of
a prepared guest cannot serve as the original restore input.
Choose a fresh destination with space for
private copies of both images.

```sh
tools/vmapple/prepare .local/guests/mach24 --pvg "$PWD/.cache/pvg" \
    --disk "$base/disk" --aux "$base/aux" --mach-24mhz
target/release/vvv up mach24 --vmapple .local/guests/mach24 \
    --cpus 8 --mem 8G --net --streamers vnc --dev-login
```

This example starts loopback Screen Sharing with development credentials. Check the two lines in
`.local/sessions/mach24/logs/vm.log` showing the raw 1 GHz timer and
`VMApple Mach timebase 24 MHz over 1 GHz, 882 reads and 4 deadlines`.
Inside macOS, `sysctl hw.tbfrequency` should report `24000000`.

Preparation runs an offline kernel handoff with the generated bundle and
checks the timebase on four virtual CPUs. To repeat the read-only check
with the guest stopped, run

```sh
guest=.local/guests/mach24
.cache/pvg/ambrosia/target/debug/examples/pvg-preflight "$guest/disk" \
    --mach-24mhz "$guest/config.cpio"
```

**An OS update can prevent boot.** Firmware requires a real 1 GHz counter
and the exact SHA-384 of the unpacked 26C62 kernel collection. Preserve
the base image and use a separate guest directory without the option for
rollback. Do not combine this mode with `--gb10-clock` or `--swift-clock`.
The Swift and scheduler workarounds stay off. CoreAudio stays unmodified.

## How the clock works

[The Ambrosia hook](../tools/vmapple/pvg/ambrosia.patch) recognizes the
`vvv_mach24=1` boot argument. It publishes 24 MHz in the device tree and
runs [the rewriter](../tools/vmapple/pvg/mach24.rs) in guest memory before
the ordinary kernel patches. The kernel on disk is unchanged.

* Convert 882 value-producing reads to `floor(raw * 3 / 125)`. Nine
  discarded reads still serve as ordering barriers. The 843 sites with
  an immediately following suitable load share helpers. They use that
  load's destination for the return address. The remaining 39 use direct
  branches back. The helpers use reserved padding in the executable
  segment. The multiplication fits for over 194 years with a zero-based VM counter.
* At four positive decrementer writes, compute the Mach deadline using
  the current count, then program `CNTV_CVAL_EL0` with
  `ceil(deadline * 125 / 3)`. This preserves the current fractional tick
  and accommodates sleeps beyond the signed 32-bit relative timer limit.
* Publish `USER_TIMEBASE_NONE` so libsystem requests Mach time from XNU.
  This costs a kernel transition. Programs explicitly reading the Arm
  counter still see 1 GHz. The boot argument `wfe_events_sec=24000` keeps
  the event stream on the nominal 1,024 ns period of the raw counter.
  We did not directly measure the event rate or the syscall overhead.

## Validation on 27.3

The workspace Podman build produced the same firmware bytes as the
26C62 development guest. Its five platform entries matched the guest
bundle and each matched the unpacked collection exactly once. Preserving
the seven entries from the original restore produced an identical bundle.
A disposable boot reached 4K scanout with the new worker and reported
882 reads and four deadlines. These checks cover this build only.
Use the original guest firmware for existing installations of 26B123.

## Historical guest validation

Before the removal of the guest video device, two isolated boots used 16 vCPUs, 8 GiB RAM, an NVIDIA GB10 and the
VideoToolbox backend. Both reported 24 MHz. The second boot converted
24,000,000 audio ticks to 1,000,000,000 ns and back with unmodified system
libraries. A 3.1 s sleep took 3.191 s by the guest wall clock. Mach
absolute, continuous and audio host clocks advanced by 76.626, 76.625
and 76.624 million ticks. Wake latency includes guest scheduling.

The second boot played [Big Buck Bunny](https://www.youtube.com/watch?v=aqz-KE-bpKQ)
and [Bilibili BV1GJ411x7h7](https://www.bilibili.com/video/BV1GJ411x7h7/)
with audio enabled. Safari WebDriver and Chrome DevTools sampled
`currentTime`, browser wall time, resolution and `getVideoPlaybackQuality()`
roughly twice a second. The GPU log recorded NVIDIA AV1 decoding in all
four windows with zero decoder failures. Chrome later switched to HEVC
on Bilibili. Chrome also reported `VideoToolboxVideoDecoder`. Each row
shows a continuous playing interval, the cumulative browser counters at
its end and a separate overlapping host audio capture.

| Browser and site | Video | Media / wall seconds | Dropped / total | Non-silent PCM / capture seconds |
| --- | --- | ---: | ---: | ---: |
| Safari YouTube | 1080p60 | 51.061 / 51.034 | 58 / 3,072 | 39.851 / 40.009 |
| Safari Bilibili | 360p25 | 60.155 / 60.168 | 3 / 1,523 | 36.011 / 36.005 |
| Chrome YouTube | 1080p60 | 54.403 / 54.371 | 160 / 3,302 | 36.011 / 36.009 |
| Chrome Bilibili | 360p25 | 55.420 / 55.420 | 16 / 1,370 | 40.021 / 40.001 |

Both YouTube runs requested 1080p. Safari accumulated all 58 drops by
7.03 s and Chrome accumulated 149 by 4.26 s. Safari's YouTube element
later reset, and Bilibili paused around 61 s in both browsers with data
buffered. A WebDriver click resumed Safari. It advanced from 60.923 to
79.744 s in 18.821 s with no further drops and 14.933 s of non-silent
audio in a 15.006 s capture. These intervals show real-time progress during
playback. Full-length streaming remains unverified. The initial
Safari YouTube run also buffered and changed resolution on automatic
quality. On the first boot a local 48 s H.264 clip finished with 2 of
1,440 frames dropped. Its 43.001 s capture contained 43.008 s of audio.

The host counted stereo frames in non-silent 48 kHz packets from the
session streamer socket. Packet timing includes batching. This measures
audio delivery and clock agreement. Listening quality and lip sync need
a separate check.
