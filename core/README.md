# scrctl Rust core

The RFB crates were imported from scrctl/scrctl-gui at
`a8a21fa8f43654254ed387f0eafccd7bc9f76aee`. The existing `rfb-ffi` UniFFI
surface and bindgen crate remain the entry points for VNC and Mac Screen Sharing.

```sh
cargo test --manifest-path core/Cargo.toml --workspace --locked
```

The separate `xdb-engine` crate has an opt-in `xdb` feature. It links the
XDeviceBridge client shared library and uses the existing local XDB Server.
Set `XDB_LIB_DIR` to the directory containing that library at build time and
make it visible to the platform loader at runtime. For example, on macOS with
the Homebrew XDB package:

```sh
export XDB_LIB_DIR="$(brew --prefix scrctl/tap/xdb)/lib"
cargo build --manifest-path core/Cargo.toml -p scrctl-cli --bin scrctl-rs --features xdb --locked
DYLD_LIBRARY_PATH="$XDB_LIB_DIR" core/target/debug/scrctl-rs --transport wifi
```

This development CLI opens a device session and prints the first decoded BGRA
frame's dimensions. The Rust session also exposes touch and keyboard methods.
The iOS crate currently has no UniFFI exports.

## Experimental Linux SPICE viewer

See [SPICE.md](SPICE.md) for the optional Linux CLI, the local QEMU smoke
test and the remaining guest and platform checks.

## Remote resolution over RFB

A non-Apple session can offer remote resolution once the server reports
[ExtendedDesktopSize](https://github.com/rfbproto/rfbproto/blob/master/rfbproto.rst#extendeddesktopsize-pseudo-encoding)
with one screen covering the entire framebuffer. Local scaling and viewport
subscription are independent. The default keeps the server's current size.
An explicit request uses SetDesktopSize (251), preserves the output ID and
flags, and waits for the applied layout. The rectangle origin carries the
reason and result, never the dimensions. A rejection leaves the previous
framebuffer intact. Result 4 only acknowledges forwarding. Wait up to six
seconds for a matching layout before stopping automatic requests. A timeout
cannot revoke an already forwarded change.

The initial UI limits are 320–8192 px wide, 200–8192 px tall and at most
16,777,216 pixels. These limits apply to outgoing requests, not the RFB
specification. The clients debounce window changes for 450 ms and limit
automatic sizes to 4096 per axis. They do not persist automatic resizing.
Multiple heads are read-only for layout changes until we can preserve their
topology.

### RFB resize checks

On 2026-12-15, with a private, loopback-only TigerVNC desktop initially at 1024×768, call
`Session::set_desktop_size` for 1280×720, 1920×1080 and 1024×768, waiting
for each result. The Core framebuffer and the X server's `xrandr --current`
matched each request. The temporary desktop was then stopped. This exercise
used the Rust client directly. See the session tests for unsupported, refused,
forwarded, timed-out and multi-screen cases.

On 2026-12-16 the TigerVNC sequence passed again. A separate x11vnc
desktop on Xvfb advertised the extension but prohibited resizing. On a
real QEMU 10.0.13 Windows QXL guest with VNC clipboard support, open
Display Settings → Remote Resolution in macOS build 440. Both 1280×720
and 1920×1080 failed to obtain confirmation. The framebuffer stayed at
1024×768. An isolated diskless QEMU QXL fixture returned ExtendedDesktopSize
reason 1, result 3 and retained 720×400. Only the isolated run captured
the numeric result. See [SPICE transport notes](SPICE.md#follow-up-verification-on-2026-12-16)
for a successful resize on a different Windows guest over native SPICE.

## RFB text clipboard

Ordinary VNC sessions advertise Extended Clipboard (`0xc0a1e5ce`) in
SetEncodings. Until the server advertises text in CAPS, the session uses
Latin-1 ClientCutText and ServerCutText. Text that cannot be represented is
rejected before sending. Apple pasteboard integration stays on its own path.

When the peer advertises zero unsolicited bytes, the sender offers text with
NOTIFY and supplies it on REQUEST. The extension transports UTF-8 text over
the existing VNC connection. Compressed and expanded payloads are limited
to 1 MiB each. Turning off automatic sharing revokes outstanding offers.
Explicit user sends remain available. Images and files are out of scope.

### Interoperability checks (2026-12-15)

For a manual check, run a private loopback-only VNC server on an isolated
X display. Enable clipboard sharing on a Core session. Send distinct ASCII,
Latin-1 and Unicode samples in turn via `Session::send_clipboard`, reading
each back from X11 CLIPBOARD. For the reverse direction, keep a selection
owner alive until the session receives the matching `Event::Clipboard`.
Use fresh text in each direction to avoid the echo guard.

- TigerVNC 1.15.0. At `e2e64be`, ASCII and Latin-1 worked both ways and
  sending Chinese failed locally. At `c446ed8`, the server sent CAPS
  `0x1f000001` with a zero text limit. ASCII, Latin-1, Chinese and emoji
  passed in both directions in one session.
- x11vnc 0.9.17 on Xvfb. Standard CutText carried ASCII in both directions.
  The first reverse check timed out. Waiting for the first framebuffer and
  the server's `created selwin` log entry, then waiting another three seconds,
  yielded two matching events for two successive X11 selections. This does
  not establish a required delay. Sending Chinese and emoji failed locally
  on this fallback path as expected.
- QEMU. The in-memory test `extended_clipboard_qemu_notify_request_and_privacy`
  exercises the QEMU-style zero limit without PEEK. Separately, macOS GUI
  build 423 connected over VNC to QEMU 10.0.13 with a Windows guest. With
  only the QEMU Guest Agent connected, the host received no test text.
  After hot-adding the qemu-vdagent channel (clipboard enabled, virtio
  target `com.redhat.spice.0`) and starting Windows SPICE VDAgent, the
  channel opened without a reboot. ASCII copied from Windows to macOS.
  Text containing Chinese, an emoji and an accented Latin letter pasted
  into Notepad, and a Windows edit copied back with identical UTF-8 bytes.
  This checks the live session only. Cold boot was not exercised.

## CLI structure

The `scrctl-cli` crate owns the `scrctl` executable, target dispatch,
and SDL frontend. It uses `xdb-engine` for iPhone sessions and `rfb-engine`
for remote desktops. The CMake build enables SDL3 for both. The default Cargo
build supports `--probe` for RFB connection checks,
and the `scrctl-rs` first-frame probe remains a separate development command.

Run the iOS session regression against the XDB loopback fixture without a phone.
On macOS, reuse the library path from the example above:

```sh
cargo build --manifest-path core/Cargo.toml -p xdb-engine --features xdb --example session_fixture --locked
DYLD_LIBRARY_PATH="$XDB_LIB_DIR" python3 core/tests/ios_session.py core/target/debug/examples/session_fixture
```

## Select a target type

Put the optional selector first. Existing iOS commands keep their arguments
and behavior, with or without an explicit iOS selector.

```sh
scrctl --target-type ios --wifi auto
scrctl --target-type vnc 192.0.2.10 --port 5900
scrctl --target-type mac mac.example
```

Both desktop targets open a resizable SDL3 window with live updates and
forward mouse, wheel, and keyboard input. Use `--view-only` (alias
`--no-control`) to block input, or `--probe` to verify the first frame and
disconnect without a window. `mac` enables Apple Screen Sharing extensions.
For servers that require authentication, provide `SCRCTL_USERNAME` and
`SCRCTL_PASSWORD` in the environment.

The loopback CLI test checks RFB 3.8 and Apple RFB 3.889 negotiation, first
frame, and clean disconnect. To also test interactive startup, resize, and
view-only mode, run it against an installed SDL3 build with `--interactive`.
The CLI contract test checks the installed iOS frontend.

```sh
cargo build --manifest-path core/Cargo.toml -p scrctl-cli --bin scrctl --locked
python3 core/tests/cli_targets.py core/target/debug/scrctl
python3 core/tests/cli_contract.py /path/to/installed/scrctl
```

## ContinuousUpdates backlog validation

The 2026-11-30 loopback test used a synthetic 640 × 480 Hextile source sending
approximately 20 updates/s and a consumer waiting 100 ms after each delivery.
Both paths decoded the same numbered pixels. Across two runs per path, the
P90 growth in the age of the visible marker after its initial sample was
2.09–2.10 s with FIFO delivery and 36–38 ms when consecutive queued frame
notifications were coalesced. The measured interval was seconds 2–8. A
non-frame event remains a delivery boundary. Compressed data still decodes in
wire order.

A 3840 × 2160 numbered Hextile source exercised standard ContinuousUpdates on
ROCK 5 with only one test client. Manual Live Streaming was selected. Seven
screenshots per run bracketed the visible marker timestamp, with capture
windows of about 0.5–0.9 s. The figures below are midpoint estimates, so use
them to compare shifts on the order of seconds, not fine timing.

| Test APK and source rate | Median marker age | Largest observed marker age |
| --- | ---: | ---: |
| 105, original FIFO, 60 updates/s target | 2.83 s | 3.12 s |
| 106, coalesced display delivery, 60 updates/s target | 3.19 s | 3.27 s |
| 106, coalesced display delivery, 20 updates/s target | 0.22 s | 0.27 s |
| 107, prototype continuous drain and resume, 60 updates/s target | 0.49 s | 0.86 s |
| 108, final continuous drain and resume, 60 updates/s target | 0.76 s | 1.42 s |

Coalescing clears the display-consumer backlog in the isolated loopback test.
It does not clear a receive backlog under the ROCK 5 load. Pausing and
re-enabling the negotiated push subscription reduced the age of the frames
under that load. The source observed disable/enable pairs on the same session.
A 12-second follow-up with build 108 at 20 updates/s saw one enable and
no automatic pauses. The GUI's displayed setting stayed on Live Streaming.
This validation used a standard RFB fixture and does not measure the Mac
Screen Sharing server's Apple-specific push or Adaptive DCT pacing.

## Adaptive DCT sparse refinement replay

A macOS arm64 release-mode replay compared `8c19bfb` with `b6fa101` through
`Session::connect_stream` on a local in-memory Apple RFB stream. Each run
seeded one 8 × 8 tile with a type-0 DCT update, then sent the same 120
type-1 updates covering a 4112 × 2570 canvas. The first tile refined its
base in each update. The other tiles carried the skip kind. The sender waited
for each individual frame event before sending the next update. There were
19,860,960 tile entries examined and no display event coalescing. Both runs
produced the same final BGRA FNV-1a checksum, `9f4f84a928d3b025`.

The median timed interval across three runs per revision was 241 ms before
and 25 ms after. An additional timed run used 0.30 s and 0.08 s of process
CPU time (user plus system), respectively. This process measurement includes
setup and the final framebuffer read. The timed interval covers stream
parsing, decoding, framebuffer writes, and event publication. It excludes
GUI rendering. This workload isolates sparse refinements and leaves base
frame, dense refinement and real-video throughput to separate tests.

### Fragmented Hextile and ARM64 colour conversion

The Core candidates are `f613c2f` (Hextile) and `b35cdc1` (Apple type-0 DCT).
The Hextile fixture sent a 3840 × 2160 rectangle with 32,400 solid-colour
tiles and a changing sequence marker. On M2 Max, a 24-update release replay
through the engine with a 4 KiB in-memory transport took a median of 511 ms
before and 56 ms after (three runs each). With a 64 KiB transport the same
input took 82 and 51 ms. Both produced final BGRA checksum
`1396f418e9f3c325`. A second replay scheduled 120 updates at 60/s over the
4 KiB transport, with the client's request pacing disabled in both versions.
It delivered every numbered event and checked the final framebuffer. On M2
Max the median of three per-run P90s for scheduled time to Core publication
fell from 433 to 4.7 ms. This includes producer scheduling and transport
backpressure. The fixture excludes physical networking and GUI rendering.

The Apple type-0 benchmark ran 327,680 inverse transforms and BGRA
conversions with varying AC luma and per-tile constant chroma in each run.
The final output block sequence hashed to `6e56973d9760b021` in every run.
Five interleaved release runs per revision gave the following median times.

| CPU target | Original | Updated |
| --- | ---: | ---: |
| M2 Max, native arm64 | 40.08 ms | 20.44 ms |
| Xiaomi 13 Ultra, native arm64 | 95.02 ms | 45.97 ms |
| ROCK5, native arm64 | 162.69 ms | 101.70 ms |
| x86-64 macOS under Rosetta on M2 Max | 41.82 ms | 27.47 ms |

ARM64 Android release code contained NEON saturating narrowing instructions.
Both 32-bit x86 and x86-64 Android artifacts used XMM instructions. Native
Intel hardware throughput was not measured. The DCT benchmark isolates
reconstruction from coefficient parsing, protocol and rendering. A colour
conversion-only probe on M2 Max (4,096 tiles, preallocated CPU-visible
buffers) took 27 µs on the CPU and 177 µs with Metal including dispatch and
wait for CPU-visible results. GPU-only rendering and asynchronous pipelines
have a different transfer contract.

The equivalent offscreen OpenGL ES 3.1 compute experiment on Android
processed the same varying luma and chroma, waited for a CPU-readable
mapped result, and verified every output pixel. At 4,096 tiles the
Adreno 740 took 1,344 µs versus 123 µs in the CPU routine. The Mali-G57
MC2 took 1,669 µs versus 105 µs. Buffers were preallocated. Each result
is the median of 30 samples after five warmups. This measures the current
CPU-output boundary, not a GPU-resident presentation pipeline.

On the Android devices the scheduled 4 KiB Hextile replay ran through the
Core locally. Every run delivered 120 events and had final framebuffer
checksum `e9ced7cfdfe7bf25`. Two runs per device and candidate:

| Device | Original P90 | Resume only P90 | Resume, full-buffer swap and fixed-width fills P90 | Last candidate rate |
| --- | ---: | ---: | ---: | ---: |
| Xiaomi 13 Ultra | 1.93–2.74 s | 41.8–41.9 ms | 14.1–15.7 ms | 60.1–60.2 updates/s |
| ROCK5 | 27.8–29.5 s | 330–358 ms | 22.2–24.6 ms | 60.0–60.1 updates/s |

A separate interleaved run isolated the ROCK5 bandwidth cost: resuming alone
gave 51.9–52.2 updates/s, swapping full-frame buffers raised this to 60.0/s,
and fixed-width row fills further reduced the P90. The figures above refer
to the Android candidate before final checked row-offset arithmetic in
`657620a`. The devices went offline before the final native rerun. On M2 Max, the final build
delivered 60.2–60.4 updates/s with a 4.0–8.1 ms P90 in three runs. This
fixture exercises all tiles every update; it does not sample Wi-Fi, Android
presentation, or an Apple server streaming a live video.

## Android live decoding and ZRLE latency

On 2026-11-30 a Xiaomi 13 Ultra was the sole client of an M2 Max serving a
3008 × 1692 display. A full-screen animation scheduled at 60 Hz numbered
each source image. Select High and manual Live Streaming, record the phone
locally for 31 seconds, and count distinct source numbers in the recording.
Verify the actual pixel encoding separately for every connection. Sample
the phone's TCP receive queue during playback. MB below uses decimal units.

| Android build and observed encoding | Distinct images/s | P90 interval | Median TCP receive queue |
| --- | ---: | ---: | ---: |
| 109, Adaptive DCT | 18.2 | 108 ms | 12.15 MB |
| 110, Adaptive DCT with paged coefficient history | 25.0 | 70 ms | 1.77 MB |
| 111, ZRLE | 1.3 | 1,423 ms | — |

Each DCT row is one live run. The ZRLE rate covers 26.28 seconds of
recognizable markers. Nine separately timed screenshots on that connection
put median source-to-screen age at 3.1 seconds (range 1.3–5.3 seconds,
roughly half a second of uncertainty per sample). An update-replacement
counter cannot measure the time spent waiting for the next complete image.

Seven full-screen ZRLE rectangles each carried 9.96–10.05 MB. At Mac egress,
396–514 ms elapsed between the first and last payload bytes of each rectangle.
For two complete rectangles, all 1,269 tiles in each used the ZRLE raw tile
subencoding. Fixed-input replay on the Xiaomi took a median of 70.5 ms per
rectangle for inflate and 6.2 ms for tile conversion. These intervals do not
account for all end-to-end latency. On the slow connection both Balanced and
the subsequent High SetEncodings omitted Adaptive DCT (1011). The trace
started after fallback, so the trigger (first-pixel timeout or decoder error)
remains unknown.

Build 113 (Core `c4be928`) also exercised recovery over a live phone
connection. The first observed pixels were ZRLE. Switching Balanced to High
on that same connection changed the advertised preference from
`7, 16, …` to `1011, 16, 7, …`. The phone reported Adaptive DCT in all
nine samples during the subsequent numbered animation. Median source image
age was 1.19 s. In a separate 40-second run with the same workload and
manual Apple live mode, 136 TCP receive queue samples after warmup measured
8.02 MB median, 12.77 MB P90 and 13.53 MB maximum. Manual Apple live mode
does not suspend the server push at a queue threshold. The manual pause and
drain mechanism applies to negotiated standard ContinuousUpdates sessions.

To isolate the DCT change in `1b18d50`, replay 49 full-screen type-0 base
rectangles with identical initial tables and dictionary on each revision.
Across three alternating runs per revision, median elapsed time fell from
2,116 to 1,588 ms on Xiaomi and from 1,496 to 990 ms on M2 Max. All output
bytes contributed to the same checksum, `7a5a3921fed9b97f`. This replay
excludes refinement messages and presentation. Its seeded dictionary enables
a before/after comparison of a mid-session capture, rather than an independent
reconstruction of the original desktop.

On the same 49-rectangle fixture, `ee26118` was compared with baseline
`6c29fe1` and a write-only variant. Each binary timed three passes per
invocation, with three invocations per device rotating the order. Median
milliseconds per 49 rectangles (baseline / write-only / read and write)
were 1458 / 1409 / 1396 on Xiaomi 13 Ultra and 1045 / 933 / 998 on M2 Max.
All output checksums matched. The M2 combined timings ranged from 906 to
1266 ms; this run does not establish a separate read-path gain on M2.
These are base-rectangle CPU replay times, excluding network and display.

Mobile GUI live comparison for `ee26118`: one M2 Max, the same
3008 × 1692 numbered animation, manual Live, High, one client at a time.
The Xiaomi builds were 115/116 (Core `c4be928`/`ee26118`); iPhone 13 mini
builds 375/376 used the same Swift frame bridge and Core `6c29fe1`/`ee26118`.
All nine screenshots per included run showed Adaptive DCT. An iPhone run
which initially received ZRLE was excluded; reselecting High after Balanced
enabled DCT. The number visible on the phone was compared with the source
clock using the midpoint of each screenshot request.

| Client | Median TCP queue before / after (decimal MB) | Largest sampled queue (MB) | Median displayed image age (s) |
| --- | ---: | ---: | ---: |
| Xiaomi 13 Ultra | 10.84 / 8.50 | 13.09 / 13.16 | 1.110 / 0.996 |
| iPhone 13 mini | 0.54 / 2.90 | 2.70 / 4.10 | 0.570 / 0.168 |

Android socket samples covered seconds 3–37 at about 0.26 s intervals.
Nearest-rank P90 was 11.97 / 12.17 MB. iPhone queue readings were rounded
values from the nine diagnostics screenshots in each run. Acquisition
half-width was typically 0.35–0.36 s on Xiaomi and ranged from 0.29 to
0.82 s on iPhone. A single replay per build and those capture windows cannot
establish a repeatable end-to-end latency improvement.

### Mobile pixel export and presentation

Core `bd2bdb4` adds a bulk pixel return path. Both accessors use the same decoded BGRA bytes and the same optional byte-sequence wire format. The old accessors remain available. On Xiaomi 13 Ultra and iPhone 13 mini, compare the old UniFFI converter to the committed return implementation with identical input and byte-for-byte output checks. Alternate both orders; discard 8 warm-ups and time 40 samples. For a 10,567,840-byte region:

| Device | Packing P50, old → bulk | Packing P90, old → bulk | Effective output at P50 |
|---|---:|---:|---:|
| Xiaomi 13 Ultra | 15.970 → 4.714 ms | 16.241 → 4.955 ms | 0.66 → 2.24 GB/s |
| iPhone 13 mini | 5.484 → 1.250 ms | 5.734 → 1.297 ms | 1.93 → 8.46 GB/s |

Rates use decimal bytes. These figures isolate return-buffer construction. Framebuffer locking, downsampling, codec work, network waits and presentation are outside this timer.

For the live comparison, use a single mobile client, manual Live, High and the same numbered animation on the Mac's built-in 2056 × 1285-point Retina display. Verify Adaptive DCT during the run. On Xiaomi, compare complete viewport updates only. Median time inside the region accessor (including locking, sampling, packing and buffer release) fell from 29.83 to 7.64 ms. Median GUI processing through frame-event submission fell from 30.91 to 9.06 ms. Each build provided a separate instrumented run with per-frame logging. No source rectangles or source timings were forced in these live runs.

On iPhone compare build 376 with build 378. To measure displayed age, match a numbered pixel marker in the Metal drawable with its presented-time callback. Both validation builds use the same one-row readback. Match the device and source clocks by timed round trips. Restrict the second comparison to source seconds 3–34, excluding host compilation near the end. At 100 ms observation intervals, visible image age P50 was 379 ms before and 339–356 ms after; P90 was 461–462 ms before and 406–407 ms after. Bounds reflect clock uncertainty. Distinct presentations were 20.45 and 22.00 per second, with a 50 ms P90 interval on both and a longest complete interval of about 167 ms on both. A second shorter comparison again found fresher frames, but the presentation rate moved in the opposite direction. Normal builds were also measured without readback: two baseline runs had sampled receive-queue P90 of 3.2 and 2.6 MB; two bulk runs had 3.0 and 3.0 MB. Queue readings are rounded diagnostics samples from each independent connection.

On Xiaomi, also replay 49 captured 3008 × 1692 Adaptive DCT rectangles in their original order, reinitializing the decoder with the same cache seed every pass. Export the complete rectangle at 2× subsampling using two bands. Compare alternating old/bulk paths in ABBAAB order. Time decode, sample and pack separately, outside socket I/O and JNI/Bitmap rendering. Exclude checksum time. All six passes produced 249,387,264 pixel bytes with FNV-1a checksum `3ff1a1c1dd047913`.

| Median of three passes (ms for 49 rectangles) | Old | Bulk |
|---|---:|---:|
| Adaptive DCT decode | 1539.16 | 1542.83 |
| Sample framebuffer | 173.48 | 173.35 |
| Pack returned bytes | 356.81 | 116.67 |
| Total timed processing | 2075.73 | 1833.87 |

Total output throughput increased from 120.1 to 136.0 MB/s (+13.2%). The stage medians are independent. Median per-pass P90 processing time per rectangle fell from 43.55 to 38.53 ms. This replay measures the fixed workload; source output rate and socket queue depth are separate live measurements.

Replay the same SHA-256-verified input and identical CPU pipeline on iPhone 13 mini. Load input files before timing and use the same decoder seed on both phones. All twelve handset passes matched the output hash above. The following rates use the **original rectangle pixel area** (49 × 3008 × 1692) and exclude the display pipeline.

| Three-pass median, old → bulk | Xiaomi 13 Ultra | iPhone 13 mini |
|---|---:|---:|
| Decode, ms | 1539.16 → 1542.83 | 888.59 → 883.62 |
| Sample framebuffer, ms | 173.48 → 173.35 | 49.67 → 49.62 |
| Return-buffer packing, ms | 356.81 → 116.67 | 140.29 → 37.11 |
| Timed total, ms | 2075.73 → 1833.87 | 1078.55 → 970.20 |
| Source MP/s | 120.14 → 135.99 | 231.22 → 257.05 |

The captured rectangles begin mid-session, so both devices replay a deterministic seeded dictionary; equivalence is relative to that common initial state. This corpus exercises Adaptive DCT base rectangles, not TCP fragmentation, server pacing, ZRLE or final presentation.

### Adaptive DCT coefficient decode on mobile

Core `899f028` replaces per-bit reads with a buffered MSB-first reader and two eight-bit AC prefix tables. Compare the preceding decoder and the optimized decoder within the same release auxiliary binary on each phone. Use the same 49 captured 3008 × 1692 base rectangles and the same synthetic initial dictionary described above. Load the inputs before timing, initialize a fresh decoder per pass, and run old/new in ABBAAB order. Time only `decode_message` through the write to the decoder's full-resolution framebuffer. Each reported number is the median of the three corresponding passes.

| Device | 49 rectangles, old → new | Source MP/s, old → new | Per-rectangle P90, old → new |
|---|---:|---:|---:|
| Xiaomi 13 Ultra | 1542.94 → 1400.09 ms | 161.63 → 178.12 | 31.17 → 28.08 ms |
| iPhone 13 mini | 886.08 → 758.12 ms | 281.45 → 328.96 | 18.58 → 15.37 ms |

In a separate untimed verification pass, compare the complete BGRA framebuffers byte for byte immediately after **each** rectangle. Both devices matched across all 997,549,056 bytes and produced cumulative FNV-1a hash `7a5a3921fed9b97f`. The corpus exercises the base-update workload. End-to-end streaming latency and the performance of refinement updates require separate measurements.

### Fixed-input decoder acceptance on Apple M2 Max

On macOS 27.2.1 (arm64, Rust 1.100.0, Release), compile the decoder sources from `bb4f0af` and `899f028` into one executable. Load and verify the same 49 captured base rectangles before measurement. Run the two implementations in repeating ABBA order, 12 passes each with the same fresh decoder state and cache seed. Exclude file reads, seeding, output verification, scaling, serialization and presentation from decode timing. Screen sharing was idle. In a separate verification pass, compare the complete framebuffer after every rectangle: 49 matches, 997,549,056 bytes, cumulative FNV-1a `7a5a3921fed9b97f`.

| Median | Baseline | Optimized |
|---|---:|---:|
| Wall time per 49 rectangles | 873.88 ms | 777.16 ms |
| Throughput (source MP/s) | 285.38 | 320.90 |
| Single-rectangle P90 (median of pass P90s) | 18.37 ms | 16.37 ms |
| Decode-loop thread CPU time per 49 rectangles, independent repeat | 889.75 ms | 791.89 ms |

The optimized decoder finished first in 11 of 12 adjacent wall-time pairs. Thread CPU time measures execution on the decoding thread and includes loop timing overhead. These results describe this captured base-rectangle corpus.

The Android and Apple GUI pins were separately updated to `899f028` and installed with their normal app data preserved (Xiaomi build 117, version name `core899`; iPhone build 381). The Xiaomi pre-update live comparison preceded charging, while the updated runs occurred on external power with different initial receive queues. No matched-power live latency delta was established; no new iPhone live measurement was run.

### Reusing type-0 coefficients on Apple M2 Max

Compare `899f028` with `39c0584` using the same decoder-only workload above. The 49 rectangles contain 3,905,888 tiles, of which 3,498,070 use command 5. In a separate instrumented run, sample 54,675 such tiles with a rotating sampling offset. Within the four timed stages of that command, coefficient parsing and preparing its planes accounted for 47.3% of sampled time, storing the refinement base 14.0%, inverse transform and color conversion 29.6%, and framebuffer writeback 9.0%. These are within-command proportions, with instrumentation overhead. After optimization the first stage remained the largest (42.3%), followed by transform and conversion (35.2%).

Reuse a single coefficient array throughout the rectangle and preserve the three DC predictors. Reset the 63 luma AC slots for each new coefficient tile. Store refinement luma in natural order and apply the zigzag index when the refinement stream visits a coefficient. A unit test checks that a new block clears prior ACs while the previous block retains its independently refinable base.

Two separate runs of the same Release comparison executable used repeating ABBA order, with 12 passes per implementation in each comparison. Pooled medians over the 24 passes per version:

| Metric | `899f028` | `39c0584` |
|---|---:|---:|
| Decode wall time, 49 rectangles | 867.54 ms | 749.81 ms |
| Decode-thread CPU time | 816.01 ms | 684.39 ms |
| Source pixel throughput | 287.46 MP/s | 332.60 MP/s |
| Single-rectangle P90 (median of pass P90s) | 20.44 ms | 18.83 ms |

Both runs checked every complete framebuffer against the reference after each rectangle. All 997,549,056 bytes matched, cumulative FNV-1a `7a5a3921fed9b97f`. Wall-time improvement was 16.5% and 11.8% in the two comparisons separately. Measurements cover base rectangles on this fixed corpus.

### Adaptive DCT coefficient decode on Mac

Compare `39c0584` and `bd76c58` on the same 49 base rectangles with the preceding replay procedure. On the baseline, a separate timing probe sampled 54,675 command-5 tiles. Reading AC symbols through coefficient placement took 3.363 ms in aggregate, DC prediction and Rice decoding 1.897 ms, and clearing luma AC plus reading the two flags 1.193 ms. The three intervals each include one timer pair per tile (empty-pair total 1.050 ms). AC was the largest interval. A separate counting pass found that 489,075 of 492,937 AC symbols (99.22%) used the eight-bit prefix table.

Four-byte AC table entries and unconditional coefficient stores reduced median total decode CPU time by 5.3% in an isolated six-pass-per-version comparison. Adding the eight-bit Rice table for short signed DC differences reduced it by a further 5.5% in a separate comparison. Both paths retain their general decoders for long codes and input tails.

Two independent release runs alternated the baseline and combined implementation in ABBA order (12 passes per version per run). Pooled medians across 24 passes per version:

| Decoder metric | `39c0584` | `bd76c58` |
| --- | ---: | ---: |
| Wall time for 49 rectangles | 637.55 ms | 577.46 ms |
| Thread CPU time for 49 rectangles | 636.00 ms | 575.01 ms |
| Per-rectangle P90, median across passes | 13.14 ms | 11.81 ms |

The independent wall-time reductions were 8.15% and 10.22%. Both verification passes compared every byte of the full BGRA framebuffer after each rectangle: 997,549,056 bytes matched per pass, cumulative FNV-1a `7a5a3921fed9b97f`. This measures decoder processing on the fixed Mac workload.

### Adaptive DCT inverse transform on Mac

Compared `bd76c58` and `a9ecdab` on the same 49 base rectangles. In the baseline command-5 sample, 130 of 54,675 luma blocks used the pure DC path. Among the remaining 54,545 blocks, 301,347 of 436,360 columns (69.06%) had only zero coefficients below their first entry after dequantisation. In 44,721 blocks (81.99%) all four higher-frequency rows were zero.

Timed the baseline stages in a separate instrumented release binary. Median accumulated times from three passes: pure-DC check 1.069 ms, dequantisation 1.059 ms, column transform 1.993 ms, row transform 1.379 ms, constant-chroma conversion and BGRA packing 1.199 ms. The middle three stages skip pure DC blocks. Each stage includes a clock pair per sampled block; the empty-pair control was 0.983 ms for the full sample. Use these figures for ranking, not absolute decoder stage costs.

The new column pass selects four or eight input rows once per block, allowing the compiler to process adjacent columns in parallel. The inspected arm64 release build used four-lane integer multiply and multiply-add instructions. Both paths use the same fixed-point transform and rounding. The row transform and color conversion are unchanged.

| Full decoder, pooled medians (24 passes per version) | `bd76c58` | `a9ecdab` |
| --- | ---: | ---: |
| Wall time for 49 rectangles | 578.60 ms | 505.02 ms |
| Thread CPU time for 49 rectangles | 576.25 ms | 503.88 ms |
| Per-rectangle P90, median across passes | 11.90 ms | 10.48 ms |

Two independent release runs each alternated implementations in ABBA order, 12 passes per version per run. The wall-time reductions within the two runs were 11.79% and 11.86%. In each run, a separate check compared every complete BGRA framebuffer after each rectangle. All 997,549,056 bytes matched, cumulative FNV-1a `7a5a3921fed9b97f`. These timings cover the decoder on this Mac and input corpus.

### Adaptive DCT paired short AC symbols on Mac

For `a9ecdab`, three independent sampled runs on the same 49 base rectangles put coefficient decoding/preparation at 42.7–44.7%, inverse transform plus color conversion at 28.1–29.5%, saving the refinement base at 12.9–13.7%, and writing the tile to the framebuffer at 14.3–14.4%. Each run sampled 54,675 command-5 tiles. The percentages describe timed command-5 stages and include instrumentation overhead. Command 5 occurred in 3,498,070 of 3,905,888 tiles.

Core `1bc852e` uses two 11-bit lookup tables (16 KiB combined) to consume up to two adjacent short AC symbols when both fit in the lookahead and share the same grammar. Quantisation is applied separately at each coefficient position. In a separate counting pass, 12,975,097 paired lookups consumed 25,950,194 of 31,556,386 AC symbols (82.23%). The remaining symbols used single-symbol entries or the general decoder.

| Full decoder, pooled medians (24 passes per version) | `a9ecdab` | `1bc852e` |
| --- | ---: | ---: |
| Wall time for 49 rectangles | 516.70 ms | 480.15 ms |
| Decode thread CPU time | 513.75 ms | 478.42 ms |
| Per-rectangle P90, median across passes | 11.06 ms | 10.05 ms |

Two independent uninstrumented release runs alternated versions in ABBA order, 12 passes per version per run. Median wall time fell by 9.59% and 5.20% respectively, and decode-thread CPU time fell by 8.27% and 5.97%. Each run checked complete BGRA output after every rectangle: 997,549,056 bytes matched, cumulative FNV-1a `7a5a3921fed9b97f`. A separate three-run profile of the paired implementation still ranked coefficient decoding first in each run (40.3%, 47.2%, 40.6%).

### Experimental GPU replay on M2 Max and Adreno 740

Against Core `1bc852e`, keep the CPU bitstream reader, predictors and refinement history. For each full-desktop rectangle gather command-5 dequantised coefficients, then submit one integer inverse-transform and constant-chroma kernel. The direct-output variant writes clipped BGRA pixels at screen coordinates into a CPU/GPU-shared framebuffer. CPU-dependent repeat/above copies execute in stream order after the fence. Both prototypes are standalone benchmarks for the fixed corpus. They do not implement a production GPU session backend or app presentation.

Compare baseline and candidate in one release binary, alternating ABBA 12 passes per implementation per run. Every independent run checks the entire framebuffer after each of the 49 rectangles (997,549,056 bytes, FNV-1a `7a5a3921fed9b97f`). Device setup and file I/O are excluded; input staging, queue submission, waiting, and completing CPU framebuffer operations are included. Wall times are pooled medians, and thread CPU covers the calling decoder thread.

| Direct framebuffer | M2 Max CPU → Metal | Xiaomi 13 Ultra CPU → Vulkan |
| --- | ---: | ---: |
| Independent runs | 3 | 2 |
| Full decoder wall time (ms) | 561.64 → 427.74 | 769.61 → 796.28 |
| Decode thread CPU (ms) | 506.96 → 325.37 | 765.36 → 626.65 |
| Per-rectangle P90 (ms) | 14.87 → 12.99 | 15.49 → 17.05 |
| GPU command time / host submit through completion (ms per 49) | 20.03 / 60.96 | 117.72 / 172.55 |

On the Mac, per-run wall time reductions were 20.6%, 40.9% and 24.3%, with considerable baseline scheduling variation. An earlier Metal variant wrote linear tiles into a shared buffer and copied them into the framebuffer on CPU; its own paired run improved wall time by 9.6%. On Xiaomi both direct-output Vulkan runs regressed in wall time (3.4% and 3.6%) despite lower thread CPU time.

Separately, an on-device Vulkan stage replay on Xiaomi checked 3,498,070 command-5 tiles from all 49 rectangles (895,505,920 BGRA bytes). Across rectangles the median GPU-only duration was 2.46 ms, and the median with mapped upload, fence and host readback was 5.63 ms. In three large rectangles the CPU-only reference stage took 5.18–5.31 ms. The direct framebuffer removes the tile readback step, but still waits once per rectangle to return a CPU-readable image. Final display texture, compositor, network latency, other rectangle mixes and iPhone GPU performance were not measured. Reproduction sources and raw summaries are stored locally in `build/codec-replay-ee26118/handoff/gpu-1bc852e`.

### Adaptive DCT short AC pairs and block endings on M2 Max

Use the 49 base rectangles, initial dictionary, per-rectangle verification,
and uninstrumented release ABBA procedure described above. The reference is
`05f8063`. In two runs of 12 passes per implementation, compare the existing
11-bit pair lookup with a 12-bit lookup that can also consume a following
four-bit end marker. Precompute the two sets of per-position scaling steps
once per rectangle. At the block boundary the decoder consumes the remaining
symbols individually. Longer codes and the end of the input retain the
general decoding path.

| Median, 24 passes per implementation | Reference | Candidate |
| --- | ---: | ---: |
| Full decode, 49 rectangles | 482.53 ms | 454.91 ms |
| Decode-thread CPU time | 475.77 ms | 452.13 ms |
| Per-rectangle P90, median across passes | 10.59 ms | 9.79 ms |

Wall time fell by 6.31% and 4.08% in the two independent runs. Full-frame
comparison after each rectangle matched all 997,549,056 BGRA bytes (FNV-1a
`7a5a3921fed9b97f`). A separate counting pass observed 1,480,432 instances
where a pair and its end marker were consumed together. Expanding the lookup
alone, without folding the marker or precomputing steps, measured 467.64 to
468.97 ms in an exploratory run. The two group tables occupy 32 KiB in
total, up from 16 KiB. No mobile or x86 timing was collected in this round.

To find the hot path, instrument every 64th fresh command-5 tile on the
reference. Across 54,657 sampled tiles, 249,457 loop iterations used the group
table, 37,395 used the single-symbol table and 3,891 fell through to the
general grammar. The lookup and bit consumption/coefficient writes dominate
the sampled AC work. Individual symbol timings approach the clock resolution;
use the counts to interpret branch frequency and uninstrumented replay to
judge speed.

### Metal framebuffer synchronization costs on M2 Max

Replay the same 49 full desktop base rectangles using Core’s full-frame GPU backend and
the production Metal decoder. Instrument only the CPU spans between the GPU
fence and Core accepting its complete framebuffer. Six interleaved passes per
implementation compare the existing full-frame merge with an Apple-only
prototype that gathers GPU tiles into Core's canonical desktop. Both paths
matched all 997,549,056 BGRA bytes (FNV-1a `7a5a3921fed9b97f`).

| Existing path, median total per 49 rectangles | ms |
| --- | ---: |
| Fill gaps between GPU tiles from the software framebuffer | 46.79 |
| Resolve protocol-specified tile copies | 9.78 |
| Copy the completed shared desktop back to Core | 25.01 |

The last copy alone measured 0.494 ms per rectangle (median) and 5.2% of
total decode time. The three operations together accounted for 17.1%.
Gathering only GPU tiles reduced median total time from 475.69 to 447.42 ms,
but per-rectangle P90 rose from 10.60 to 12.27 ms. The prototype does not
produce the complete shared surface required for Android direct presentation.
The production ownership and synchronization policy remains as measured above.

## Apple RFB video and quality validation

The 2026-11-30 comparison used an iPhone 13 mini running instrumented
Scrctl build 354 (Apple GUI `1028d6f`, RFB Core `a1cfc4f`) and one Mac
screen-sharing source. All quality runs used the 4112 × 2570 desktop, manual
Live Streaming, and the same [Sintel test clip](https://media.w3.org/2010/05/sintel/trailer.mp4).
A numbered marker identified each source image. Sample only the same 432
consecutive source frames at 24 fps, count distinct markers in received
updates, Core publications and Metal presentation callbacks, and record
the encoder IDs seen by the Core decoder. Sample the server's established
TCP sessions and counters before and throughout each run. The iPhone was
the only active client in the quality runs.

| Connection and quality | Stable pixel encoding | Distinct images presented/s | Server TX | Peak TCP Send-Q |
| --- | --- | ---: | ---: | ---: |
| Fresh high | Apple Adaptive DCT | 11.69 | 3.88 MB/s | 1.26 MB |
| Fresh low | ZRLE | 3.90 | 16.74 MB/s | 4.19 MB |
| High → low, same connection, after settling | ZRLE | 4.45 | 19.51 MB/s | 4.19 MB |
| Low → balanced, same connection | ZRLE | 3.29 | 13.22 MB/s | 4.19 MB |
| Balanced → high, same connection | ZRLE | 2.90 | 12.20 MB/s | 2.62 MB |

For fresh low, save Low and Live Streaming in Edit Connection before
connecting. Initial Apple negotiation offers Adaptive DCT with the saved
Tight quality hint. The first sampled codec counter contained one
Adaptive DCT rectangle before the movie interval. All 134 counted movie
rectangles were ZRLE. The trace does not identify the specific startup
fallback condition. For the dynamic test, start a fresh high session, verify
Adaptive DCT during a baseline replay, and switch to Low during the next
replay. The dynamic quality setter withdraws Adaptive DCT and prefers
Tight with hint `-29`. This server selected ZRLE, a lossless encoding that
does not use the Tight hint. Settled playback stayed slow. Returning to High
sent hint `-23` and left Adaptive DCT withdrawn on that connection. The
same output rate loss could be reproduced without a midstream switch.

The fresh-low replay had 70 distinct received, Core-published and
Metal-presented markers. Source-to-present latency was 616 ms median and
811 ms P90. The same sequence exposes both poor cadence and transmit
queueing. Its measured images do not identify which missing source frames
were skipped by server capture, server encoding, transport or client
parsing before publication.

An earlier two-mode iPhone comparison had the same source but no
single-client confirmation. Manual On-Demand Frames presented 32 of 432
distinct images (1.78/s), and manual Live Streaming presented 50 (2.78/s).
The respective Core publications were 33 and 51. For the markers obtained
in each run, Core publication to Swift upload took about 6 ms median, and
upload to Metal presentation about 24–25 ms. This run can locate the
observed stage at which markers are already missing. It does not establish
the relative throughput of the two modes under exclusive load.

A macOS test build from Apple GUI `585f2e9` used the same Mac as both server
and client. Connect via the local loopback interface with one active session
and verify that Display Settings reports Live Streaming. Keep the same
resolution and test clip. The desktop client published 276 distinct markers,
uploaded 273 to the texture and presented 271 (15.09/s). Source-to-present
latency was 235 ms median and 310 ms P90. The server transmitted 6.09 MB/s
with a 246 KB peak TCP Send-Q. The Core event channel reached its capacity of
32 in sampled intervals. The desktop run did not record the selected
encoder ID. Even with one connected client, the captured desktop contains
part of the test client window, and the two processes share the host CPU.
The path does not include the iPhone's Wi-Fi hop. Use the run to validate
the local path and its stage timings; these differences prevent attributing
the entire desktop/mobile gap to client performance.

### Static verification on macOS 27.2.1

This analysis covers macOS 27.2.1 (26B131), Screen Sharing 3.9.8
(766.12), and the installed `arm64e` slice. The launchd job
`com.apple.screensharing` names
`/System/Library/CoreServices/RemoteManagement/screensharingd.bundle/Contents/MacOS/screensharingd`
as the executable for the VNC listener. Its slice UUID is
`C8AD81A4-CC65-357E-89FE-D3D2B28ADD32`. The standard RFB parser and local
MVS (Adaptive DCT) and ZRLE encoders are in this executable. The screen
rectangle sender can also call the per-user `ScreensharingAgent` via
`SSAgent_SendUnscaledScreenMVS_rpc`. That agent is version 766.12, UUID
`4095B66E-DC85-344B-874D-12AB31FE99CE`, with references to
`Agent_EncodeMVSCL` (for example at `+0x3ad90`). Its imports include
ScreenCaptureKit 1.0.0, SkyLight 600.0.0 and VideoToolbox 3385.14.5.
The codec selector's call sites below are in the daemon. The separately installed `AppleVNCServer` bundle also
contains RFB code. The listener's launchd configuration identifies
`screensharingd` for the path examined here.

Offsets below are relative to the Mach-O preferred `__TEXT` address
`0x100000000`. Function names are identified
by diagnostic-string references where the installed binary has no symbol.

| Offset in `screensharingd` | Evidence in the installed binary |
| --- | --- |
| `+0x36af8`, `+0x38950`, `+0x38bd0`, `+0x3d3b8` | The viewer command table sends RFB message 2 to `HandleSetEncodingsMessage`. The handler scans the advertised list in order. Its primary-codec comparisons accept `6`, `16`, and `1000 + n` for bits set in mask `0xc07` (1000, 1001, 1002, 1010, 1011). The first match is written to the primary slot. If nothing matches, it writes `0` (Raw). |
| `+0x3d4ac` to `+0x3db18` | A second pass handles capabilities and a separate slot logged as `lossless codec`. That slot can record 6, 16, or 1000–1002. Tight `7` does not match the primary scan, and the searched handler has no branch for the Tight JPEG hints `-32…-23`. The separate lossless slot by itself does not establish when the server uses it. |
| `+0x3dba8`, `+0x23d94`–`+0x23e30` | The handler saves the old primary and compares it with the newly selected primary on each message. A different value marks a codec change. The framebuffer sender consumes that flag and calls `AllocateMultiVariantCodecMemoryBuffers` at `+0x42974` when the new primary is 1011. An unchanged primary skips this change path. |
| `+0x26560`–`+0x26624` | The local send path dispatches 1011 to `EncodeMVS` at `+0x44618`, and 16 to `EncodeZRLE` at `+0x4a9dc`. |
| `+0x444b4`, `+0x44378`, `+0x2a2cc` | MVS has its own parameter and quantization-table machinery. `DetermineEncodingParameters` reads session flags and the field populated by `TCPSend` after logging an estimated byte rate. `EncodeMVSQuantizationTables` emits a type-2 table update with encoding 1011. It is distinct from a pixel update. |
| `+0x391a8`–`+0x39288`, `+0x3cd14` | RFB message 9 has a separate Apple auto-update branch that stores the interval and rectangle and can request screen-change monitoring from the user agent. It does not perform the primary-codec selection. |

The dynamic high → low → high result matches these branches. In the
measured build, Scrctl's `set_quality` withdrew 1011 for all manual quality
presets and moved Tight to the front. This server skips Tight and selects the next accepted
codec, 16 in Scrctl's list. Sending another Tight hint without 1011 does
not put MVS back in the list. The parser can select 1011 on a later
`SetEncodings` in the same session, and the sender has a corresponding
codec-change path. Whether a real Scrctl session recovers pixels after
explicitly re-advertising 1011 was not tested in this static investigation.

Core now places 1011 first when selecting High in an eligible Apple session.
A duplex RFB test confirms that the same connection can publish an Adaptive
DCT frame after that change. If the first image times out, Scrctl requests
standard pixels. After the first image arrives, selecting High can offer
1011 again. An actual decoder failure keeps the fallback in effect for the
rest of that connection to avoid reusing an inconsistent dictionary.

A real-server retest used a Core `6124d75` probe on the same Mac. One
4112 × 2570 Apple RFB 3.889 loopback session stayed in Live Streaming while
replaying the same 480-frame clip at High, Low, and High again. The three
windows decoded 2,229 Adaptive DCT base rectangles, 155 ZRLE rectangles,
and 2,039 Adaptive DCT base rectangles, respectively. The final window also
decoded 4,051 DCT refinement rectangles with zero DCT errors. The last
`SetEncodings` put 1011 first, and all 88 TCP samples showed the same
sole client. This verifies a real server returning to DCT on the same
connection through the Core API.

The fresh-low video count from the earlier measurement cannot say
whether the initial 1011 rectangle carried pixels or only tables.
Scrctl can withdraw 1011 itself after its three-second first-pixel
deadline or an MVS decode failure. The earlier trace does not record
the timing or cause of the outgoing change. No static evidence in
this handler links the low Tight hint directly to a server-side change
from 1011 to ZRLE, and a server fallback outside these traced branches
has not been ruled out.

Reproduce the inspection with `launchctl print system/com.apple.screensharing`,
`xcrun dwarfdump --uuid`, `otool -L`, and
`xcrun llvm-objdump --macho --arch=arm64e --disassemble` on the installed
executables. Other macOS builds and architecture slices, other screen
sharing modes, and broader codec support were outside this inspection.

### High Performance screen sharing on macOS 27.2.1

The offsets below refer to the same installed `screensharingd` slice as
above. Function labels come from diagnostic strings, except for the
VideoToolbox imports.

| Offset | Static evidence |
| --- | --- |
| `+0x36b60`–`+0x36b94`, `+0x40a38`, `+0x37d04` | Viewer message `0x1c` dispatches to the media configuration path. The handler checks for a 20-byte prefix and reads two big-endian 16-bit fields that the diagnostic calls message size and version. |
| `+0x3ac50`, `+0x3effc`, `+0x41234` | The media handler can reject High Performance. The configuration and initialization paths log the destination port, base UDP port, stream count and HDR settings. |
| `+0x412a0`–`+0x412b4`, `+0x41664`–`+0x41678`, `+0x4279c`–`+0x427b0` | The code building media message 1, the media error and the media answer each writes an RFB framebuffer-update header for one zero-size rectangle, followed by encoding `1010` (`00 00 03 f2`). This identifies the outgoing RFB envelope before transport wrapping. |
| `+0x41358`–`+0x41374`, `+0x427c4`–`+0x427d8` | The message 1 payload starts with a big-endian 16-bit length of 36, followed by version 1. The answer writes its payload length minus the two-byte length field and writes version 2. |
| `+0x3403c`, `+0x57014` | The daemon contains paths labeled `UDPGetStatusReplyFromReceiver` and `UDPWriteNetworkPacket`. |
| `+0x1b7b0`–`+0x1b7b8` | A daemon path passes `kVTProfileLevel_HEVC_Main444_AutoLevel` to `VTSessionSetProperty`. This confirms an HEVC Main 4:4:4 configuration in the binary. |

In the installed `ScreensharingAgent` slice, `+0x8a60` and `+0x8b2c`
reference AVConference transport negotiation, and `+0xa18c` allocates an
AVConference video stream. The UDP setup at `+0x8fdc` names separate
viewer-to-server and server-to-viewer media keys in its method diagnostic.
Use flow timing and endpoint diagnostics during the native comparison.
Packet captures alone may leave the media payload opaque.

The native viewer uses the `arm64e` ScreenSharing framework in the dyld
shared cache, UUID `DEB32EAA-96FA-3E60-A23A-472E70F41A99`. Inspect it
with `xcrun dyld_info -disassemble` on
`/System/Library/PrivateFrameworks/ScreenSharing.framework/Versions/A/ScreenSharing`.
The following are unslid addresses reported by that tool:

| Address | Client evidence |
| --- | --- |
| `0x22E9ED634`, `0x22EA4E678`–`0x22EA4E698` | `stConfigureServerMediaStream` calls `RFBMediaStreamServerConfiguration`, which writes viewer message `0x1c` and a big-endian version of 3. |
| `0x22EA54EDC`, `0x22EA5594C`, `0x22EA55B84`–`0x22EA55C18` | The viewer dispatches encoding `1010` to a control parser which reads a two-byte big-endian length and requires a body of at least six bytes. |
| `0x22E9D7164` | `doesServerSupportProMode` has separate SafeView and non-SafeView branches. The return condition differs between those branches. |

The version 3 single-video configuration declares its total size minus
four bytes. The audio and first-video offer lengths are big-endian fields
at offsets 10 and 12. After the header and 16-byte session identifier,
each offer includes two 46-byte key records and its parameter bytes.
The client writes these records at `0x22EA4E6C8`–`0x22EA4E764` and the
daemon identifies the offer lengths at `+0x3d00c`–`+0x3d074`.

Core exposes the version 3 envelope on an established Apple session via
`configure_apple_media` and delivers length-validated `1010` bodies
through `subscribe_apple_media`. `MediaControl::parse` reads the v1
notification ports, v2 answer flags and length-delimited audio and video
blobs, and v1 error fields. AVConference answer blobs stay opaque. A
duplex fixture verifies notification → configuration → answer and the
exact request bytes. A second fixture verifies continued standard framing
after a media error. An ordinary connection sends neither a media
configuration nor an advertisement for `1010`.

The client builds RTP sockets (`0x22E9E8628`) and logs both SRTP and SRTCP
cipher-suite configuration. The dyld-cache AVConference image, UUID
`D57227F5-F343-3547-A231-A822508F77CA`, has separate Remote Desktop
screen-sharing (`0x1C0B851A4`) and system-audio (`0x1C0A02A7C`)
negotiator settings. The AVConference encryption setup calls a cipher-suite
key-length function (`0x1C0B2E8D8`), so the size of the outer RFB key record
alone does not identify the selected suite. The Core envelope takes their transport
parameters and directional key records as opaque inputs. The macOS canvas
can decode a complete HEVC sample with VideoToolbox and upload the resulting
BGRA pixel buffer to Metal. Generated 128×72 SDR HEVC Main 4:2:0 and
Main 4:4:4 8-bit fixtures decoded and read back from the local Metal
texture. The actual screen-sharing codec profile and packetization
remain unverified. The macOS canvas also accepts authenticated RTP from
a single HEVC source. Its RFC 7798 path handles single NAL units,
aggregation and fragmentation without decoding-order numbers. The
same generated 4:2:0 and 4:4:4 samples were packetized into RTP fragments,
reassembled, decoded and read back from Metal. No Apple UDP packets or
SRTP keys were used in the fixture.

Apple documents bidirectional UDP reachability on ports 5900–5902, a
single active High Performance session per Mac, and physical display
blanking when signing in as the user already logged in on the target.
Use an exclusively reserved Apple silicon target for the native baseline.
[Apple Screen Sharing requirements](https://support.apple.com/en-ie/guide/mac-help/mchl1883115d/27/mac/27)

The native Screen Sharing app on the test Mac refused a new connection
to `127.0.0.1` with the message that it cannot control its own screen,
even though TCP port 5900 accepted a connection. The attempt did not
reach the screen sharing mode selection. A TCP-only relay on another
loopback port reached the native login dialog. After authentication the
app opened a standard session directly. Its toolbar identified dynamic
resolution and HDR as unavailable in a standard connection. The relay
was bound to loopback and was stopped after the observation. This run
tested the TCP relay path and did not exercise a UDP media relay. Use
two Apple silicon Macs for the native comparison.

On November 30, 2026, an authorized two-Mac comparison reached the
native single-virtual-display SDR negotiation. The viewer logged a
`1010` media notification, sent a configuration with 435-byte audio and
559-byte first-video offers, then received a version 2 media answer.
AVConference accepted two answer blobs of 316 and 462 bytes. Both
started with the `bplist00` signature. The negotiated video configuration
was 3840×2160 at 60 fps, HDR mode 0, receive codec ID 102, RTP payload
type 100, and SRTP and SRTCP suite ID 7. These numbers are AVConference
values from the viewer log.

The viewer's route to the target went through `utun4`. On that interface,
the trace counted 33 outgoing UDP packets to port 5900 and 38 to port 5901,
with no UDP packets from the target. The native viewer reported
media stream start error type 3, code −1, then closed the connection
without a media first frame. The observation establishes missing UDP
return traffic at the viewer interface. A server-side capture would be
needed to tell whether the requests reached the target.

A follow-up trace captured the same native failure at the local TUN,
both WireGuard gateways and the viewer's Ethernet interface. The target
sent UDP from its ports 5900 and 5901 to the viewer's physical address on
those same destination ports. Over the 17-second Ethernet observation,
the viewer received 1,234 packets on UDP 5900 and 5,191 on UDP 5901.
There were no corresponding inbound packets on the viewer's TUN. The
native AVConference sockets were connected on the TUN address. The
outbound probes started at TUN source ports 5900 and 5901 and appeared at
the physical address with ephemeral source ports. The video return
traffic therefore reached the viewer's Ethernet interface outside the
native client's connected TUN sockets. No route or firewall changes
were made during this comparison.

ClashX Meta's core log identifies `utun4` as its adapter and records both
UDP flows matching a private-address `DIRECT` rule. The physical-interface
route to the same host used the local gateway. An interface-bound TCP
probe on that route read the target's RFB 003.889 greeting. The affected
test still used the TUN route, even with a direct proxy rule. A native
single-display comparison temporarily excluded only the target address
from TUN routing. The viewer and target remained on different routed
subnets. Both native media sockets bound to the viewer's physical address
on UDP ports 5900 and 5901, preserving those source ports. The capture
showed both directions on both ports. The viewer logged its first video
frame 253 ms after the version 2 media answer and the connection stayed
active until disconnect. The target exclusion and the saved native
connection mode were restored after the test.
[Mihomo TUN route exclusion](https://wiki.metacubex.one/en/config/inbound/tun/#route-exclude-address)

Core can bind and connect both media sockets from the v1 notification
using the local and peer addresses of the authenticated TCP connection.
This preserves the fixed UDP ports and the TCP address family and scope.
SSH and userspace VPN transports currently offer a byte stream only.

In the installed AVConference image, the cipher-suite conversion at
`0x1C0A88310` preserves suite ID 7. The transform-policy jump table at
`0x1C06316F8` selects `0x1C08C53B8` for that ID. This branch sets a
32-byte AES counter-mode key, 14-byte salt, 20-byte HMAC-SHA1 key and
10-byte authentication tag. The packet authentication path at
`0x1C08C8C5C`–`0x1C08C8C8C` includes the rollover counter for SRTP.

Core's standalone video receiver implements the AES-256 counter-mode
profile with an 80-bit HMAC-SHA1 tag, key derivation rate zero and no
master key identifier. It opens only the configured source and payload
type and checks the tag before decrypting or advancing the respective
SRTP or SRTCP replay window. See the December loopback test below for real datagrams.
[RFC 3711](https://www.rfc-editor.org/rfc/rfc3711)
[RFC 6188](https://www.rfc-editor.org/rfc/rfc6188)

The AVConference HEVC packet parser (`0x1C0B50948`, called by video
frame assembly) handles NAL aggregation and fragmentation. The
Remote Desktop session's payload options and parameter-set delivery
still need confirmation.

#### Single-display development checkpoint, 2026-12-15

With the native Screen Sharing app on macOS 27.2.1 (M2 Max) and an M2
target running 27.0 on the same LAN, the single-display session reached
3840×2160. The viewer reported 316-byte audio and 461-byte video answers
and a first video frame about 206 ms after the media answer. This interval
excludes login and does not measure input latency or presentation time.
UDP 5900 and 5901 were active. Reconnecting in Standard restored the
target's 2560×1600 internal display. This baseline used Apple's viewer.

The experimental Core path uses `AppleMediaStartup::connect` to register
a bounded inbox before starting the RFB reader. For callers that already
have the negotiated prerequisites and an offer, `start` consumes the
notification, reserves both UDP ports before the write and waits for a
single-video answer under one deadline. Reader exit closes the inbox.
A loopback fixture lets a complete framebuffer update pass after the
notification before attempting startup. It also checks the offer bytes,
port ownership, refusal, invalid messages, timeout and disconnect.

`AppleVideoStream` takes a connected socket and a configured receive
context. It authenticates before buffering, bounds RTP reordering by
the replay window and a caller-selected deadline, and preserves sequence
gaps. Synthetic UDP tests cover corruption, duplicates, sequence ordering
and release on silence. Run `cargo test --locked -p rfb-engine -p rfb-proto`
from the core directory.

The macOS canvas can derive a VideoToolbox format from in-band HEVC
VPS/SPS/PPS and reconfigure on a random-access picture. Canvas XCTest
fixtures cover fragmentation, damage and Metal readback at two sizes.
On the M2 target, separate synthetic 3840×2160 8-bit 4:2:0 and 4:4:4
red stills both reported hardware decoding through VideoToolbox. Untagged
stills produced BGRA (0,24,255,255). With the source's SMPTE 170M
matrix, primaries and transfer tagged, the corners and center read
(0,0,254,255). Check color metadata on a real stream before choosing
any fallback. These tests establish neither sustained frame rate nor
compatibility with Apple's negotiated video stream.

#### Experimental virtual display request

On the same 27.2.1 viewer image, `RFBSetDisplayConfiguration` at
`0x22EA4D02C` builds a separate viewer command. The stores starting at
`0x22EA4D38C` identify type `0x1d`, length excluding four bytes, version 1,
display count and a zero word. The size calculation at `0x22EA4D21C`
and `0x22EA4D2CC` gives a 12-byte header and 156 bytes per display plus
28 per mode. The mode writes at `0x22EA4D548` and the format string at
`0x22EAB2E6F` identify pixel width/height, point width/height, a double
refresh rate and flags. The viewer stores 7 at display offset 150
(`0x22E9DD400`, `0x22E9DD4D0`), with semantics still unknown. The default
refresh is 60 Hz. The diagnostic strings for setting or clearing dynamic
resolution correspond to flag bit 0. The caller supplies the display name
and mode list. Scrctl currently sends one SDR display on explicit request.

The two branches of `doesServerSupportProMode` query different features.
The switch at `0x22E961688` maps feature 26 to command 29 and feature
32 to command 28. `RFBServerCommandSupported` at `0x22E964AA8` indexes the
command bitmap most-significant bit first. Scrctl conservatively requires
both commands before requesting a virtual display (mask 0x0c in byte 3).
That check alone cannot establish server admission or SafeView support.
The TCP fixture exercises a 196-byte 1080p request, then a simulated
notification and media exchange. This is an opt-in path.
Standard remains the default.

#### Real single-display media negotiation, December 15–16, 2026

On the same M2 test server (macOS 27.0), sending display configuration
alone created a 1920×1080 virtual display but yielded no media notification
within 12 seconds. Sending SetEncodings with 1010 first immediately after
the display command reached the notification and bound both UDP sockets
from the other Mac. The server logged primary codec 1010. Ordinary
sessions still do not offer it. The startup event handler lets the caller
drain ordinary RFB events while waiting for either control message.
An integration test sends 80 bell events before each response.

The subsequent media tests used a guest-approved loopback connection on
the M2. The native Standard viewer remained available for confirming the
prompts. No native high-performance viewer was used. The test program
generated its own ephemeral key records. The second record in the video
pair authenticated server-to-viewer traffic with Core's existing
AES-256-CM / HMAC-SHA1-80 receiver. The AVConference configuration alone
reported suite fields 0/0, so those fields are not evidence of transport
protection. Neither media key records nor captured frames are fixtures.

* Mode 8 audio with mode 7 video produced a version 2 answer with 316 and
  462 bytes in one 720p run. The negotiators accepted both blobs. With
  four tiles, filtering to the primary SSRC gave a 1280×192 hardware
  decoded image on the first random-access picture. The aggregation
  packet had one extra 16-bit field before the first NAL length. Each
  fragmentation unit had an extra 16-bit field after the FU header,
  including continuations. These are format observations, not a claim
  about what the extra bits mean. Traffic for other SSRCs must not be
  counted as authentication failures of the primary stream.
* Mode 5 video negotiated a single tile, PT 100 at 60 fps. A 720p trial
  accepted 1,982 RTP and one RTCP datagram. The tiled payload parser
  did not produce a picture. The advertised rate is not measured fps.

#### First full 720p frame, December 16, 2026

The M2 loopback probe then used the signed-in tester's opt-in local
account with mode 8 audio and mode 5 video. The native Standard connection
remained open. In the first four trials, two completed and two failed with
`InvalidControl`. In both failures, screensharingd logged a second
`RFBMediaStreamMessage1Encoding` after media reinitialization, before the
configuration answer. The client had treated that notice as the answer.
The client now skips byte-identical repeats while waiting under the same
deadline. It keeps both sockets and sends the offer once. Changed notices,
rejections and timeouts are covered by the session regression test.

All four subsequent starts completed, including three with a second
notice in the server log. Each produced a hardware-decoded 1280×720
HEVC pixel buffer via RFC 7798 after 29 authenticated video packets and
a matching Metal texture readback. The built-in 2560×1600 display
returned and the loopback control connection closed after every run.

| Trial | Repeated notice | Launch to first buffer (ms) | Answer to buffer (ms) | Answer to Metal readback (ms) |
| --- | --- | ---: | ---: | ---: |
| 1 | yes | 1257 | 114 | 218 |
| 2 | yes | 1294 | 122 | 129 |
| 3 | yes | 1251 | 120 | 128 |
| 4 | no | 1278 | 117 | 125 |

Times are approximate observations of process output polled every 3 ms
from desktop launch via `open`. The check stops after one frame and
validates dimensions only. It does not measure on-screen presentation,
image fidelity, sustained frame rate or network latency between Macs.

#### Continuous single-display receive, December 16, 2026

The development-only `--account-playback` path extends the literal-loopback
test to 30 seconds from the media answer. It reuses the existing account
launcher, single-tile HEVC configuration and authenticated receiver. The
native Standard connection remained open. A synthetic bar with a frame
number and monotonic draw time changed on the virtual desktop. An initial
run without a visible pattern was excluded from the animation comparison.

| M2 720p SDR run | Source draws | Video RTP / RTCP | RTP markers | BGRA uploads | Number changes | Draw to upload median / P95 / max (ms) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Fixed development signature | 1789 | 3091 / 5 | 1701 | 1701 | 1686 | 40 / 46 / 65 |
| Rebuilt with same identity | 1797 | 3122 / 5 | 1695 | 1695 | 1687 | 40 / 46 / 225 |

Both runs used hardware decoding and completed the final texture readback.
No RTP sequence gaps at decoder input or decoder errors were observed.
The rebuilt helper measured 17.315 / 22.163 / 28.060 ms median / P95 / max
between changes of the recognized serial. The maximum interval across
all uploads was 90.157 ms. These maxima include startup. The source and
receiver do not start simultaneously. The source draw count cannot be
used to infer packet or frame loss. These short loopback runs do not
exercise packet loss recovery or establish visible presentation cadence.

#### Single-display LAN receive, December 16, 2026

The M2 Max viewer (macOS 27.2.1) and M2 server (27.0) ran separate
processes. The branch probe used host-verified OpenSSH to protect RFB
signalling to the server's loopback socket. An independent SSH process
read the server's loopback media sockets and forwarded the original
length-framed SRTP. Authentication, ordering, HEVC decode and Metal
upload ran on the viewer. This requires SSH and Python 3 on the server.
The later direct transport trial below did not use these relays.

In direct UDP comparison runs at 720p, the first run completed. A repeat
had four sequence discontinuities and only 464 uploads spanning 7.96 s
despite 1,675 video markers. The development viewer now defaults to the
ordered transport and still checks each datagram. Retransmission can
delay later packets. It cannot repair losses before the relay. In-band
recovery requires a complete random-access picture. Synthetic tests
cover replay isolation, reordered packets, missing fragments, recovery at
an IDR and rejection of mixed strip timestamps. Active recovery was
tested separately by omitting authenticated packets before decoding.

The macOS 27.2.1 (26B131) arm64e AVConference image, UUID
`D57227F5-F343-3547-A231-A822508F77CA`, provides independent evidence
for the feedback format. In the unslid disassembly:

* `-[VCVideoStreamReceiver scheduleDecodeForTimestamp:]` calls
  `_RTCPSetSendPLI` at `0x1C0831A18`.
* `_RTPSendRTCP` calls `_RTCPAddPLI` at `0x1C070AB5C`. At
  `0x1C070C45C…0x1C070C48C` the latter checks for 12 available bytes,
  writes `81 CE 00 02` followed by two network-order 32-bit identifiers,
  and reports a 12-byte block. This matches RFC 4585 section 6.3.1.
* `-[VCVideoStream vcVideoReceiverRequestKeyFrame:rtcpPSFBType:]`
  distinguishes types 1 and 4 for event reporting at `0x1C0B9B1E0`.
  This alone does not establish the feedback policy of Screen Sharing.
  The live tests below exercise PLI only. Neither the native retry cadence
  nor standalone versus compound RTCP can be inferred from this block.

The ordered SSH viewer now sends a reduced-size RTCP Picture Loss
Indication (RFC 4585 section 6.3.1) under the negotiated outbound SRTCP
context. The relay sends it via a separate ephemeral loopback socket.
Reusing the connected receive socket reflected feedback back to the
viewer on this host. The receiver invalidates broken references and
waits for random access. A PLI is advisory. The development viewer
limits each outage to three attempts, with a 500 ms retry interval.
The probe independently rate limits requests to one per 250 ms. This
initial test predated feedback on the direct UDP transport.

In two 30 s runs, three whole-strip omissions at 3840×2160 and three
whole-picture omissions at 1920×1080 each triggered one PLI and
recovered in the same session. Time to upload a changed serial via
Metal was 110/168/58 ms and 151/131/41 ms respectively. These are
decoder-input fault tests, with no on-wire loss injection or physical
display timing.

The final per-size checks used 30 s from the media answer, a 60 Hz
numbered moving pattern and four horizontal fiducials. Each passed the
first and last Metal texture checks, reported hardware decoding, zero
sequence gaps at decoder input and zero decode errors. The server's
built-in display returned to 2560×1600 after each disconnect.

| SDR | Source draws | RTP / RTCP | Uploads | Serial changes | Change interval median / P95 / max (ms) | Intervals ≥100 ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 720p | 1798 | 3226 / 5 | 1703 | 1671 | 16.384 / 27.955 / 159.789 | 34 |
| 1080p | 1796 | 4208 / 5 | 1681 | 1591 | 15.715 / 27.744 / 124.562 | 32 |
| 2160p | 1797 | 18099 / 27 | 1649 | 1649 | 17.042 / 24.380 / 65.525 | 0 |

These are texture upload intervals, not display presentation times.
Do not compare absolute times across the two host clocks. Prior to
the 1080p crop correction one run also showed a 1.458 s change interval
with zero sequence gaps. The cause is unknown. One run at each size
cannot establish a ranking.

* Mode 5 delivered 1920×1088 for a 1920×1080 display. The active region
  starts at row 4. Fiducials landed at rows 96, 366, 636 and 906 after
  cropping. A 4K request in mode 5 only delivered 3168×1792.
* Mode 7 at 4K negotiated four consecutive video SSRCs using the same
  RTP timestamp per desktop image, independent sequence spaces and
  a shared HEVC prediction chain. One marker ends a strip. The first
  strip carried an IDR and the others used predicted slices. For the
  observed 3840×544 buffers, keep 544 + 544 + 544 + 528 rows. Cropping
  each to 540 put the fiducials at 96, 632, 1168, 1704. Keeping the full
  first three restored 96, 636, 1176, 1716. Other layouts are unverified.

The Core example uses the development-only helpers from the Apple
repository under `scripts/mac-media`. No mode is enabled in the
shipping application.

For acceptance, run native High Performance, Scrctl High Performance and
Scrctl Standard sequentially with the same target, resolution, source
clip and network. Record connect-to-first-presented-frame time, distinct
source markers presented per second, source-to-present median and P90,
and queue depth or packet backlog where observable. Record missing
measurements as unavailable. Check keyboard and pointer input, normal
session teardown, blocked media UDP, reconnect, resolution changes and
standard-mode regression.

#### Explicit direct LAN account transport, December 16, 2026

The development viewer can now opt in to encrypted Apple RFB 3.889
control records for a personal session on a private IPv4 LAN. The
[interoperability notes](https://github.com/renegadelink/iShareScreen/blob/main/docs/apple_vnc_rfc.md)
guided the framing work. Independently checked type 30 on an M2 running
macOS 27.0 with an M2 Max viewer on 27.2.1. The legacy handshake cannot
authenticate the server. Use only on a trusted LAN. No guest mode,
automatic downgrade or retry of account authentication is provided.
SSH remains the default in the development viewer.

Scrctl opened TCP 5900 and UDP 5901 directly. Both 1280×720 and
3840×2160 single SDR desktops displayed a changing serial. The latter
used four strips with independent sequence spaces. On the accepted
record switch, input now uses the updated session state too. A 4K test
target received all three buttons, a drag and a space down/up pair.
The earlier run without confirmed exclusive input had zero clicks.
It does not isolate the cause. The built-in display returned after
disconnect. The direct socket supports outbound SRTCP PLI. Controlled
loss timings above apply only to the ordered SSH path. Inter-strip
reordering, long sessions and subsequent rekeys remain unverified.

#### Portable SDR negotiation and feedback pacing, December 16, 2026

The optional `rfb-engine/portable-media` feature implements the media
description exchange in Rust. Build with
`cargo build --locked -p rfb-engine --release --features portable-media --example portable_negotiate --example apple_media_probe`
from the core workspace. Use the portable executable in the development
viewer's negotiate slot. The default build remains unchanged.

* The client generates independent stream IDs and call IDs and describes
  audio (mode 8) and SDR video (mode 5 or mode 7). The macOS 27 samples
  use a binary plist with a zlib-compressed message. The receiver
  accepts the observed first codec selection (payload 100, kind 14)
  and requires the requested one- or four-strip layout.
* A local macOS 27.0 AVConference peer accepted five offer pairs per
  layout. The Rust adapter returned the corresponding receive and
  send SSRCs and payload type for all ten replies. A subsequent real
  720p direct session received an audio and video answer (316 and 382
  bytes). The user saw the desktop before the local session ended.
  This does not establish support for Android playback, audio playback,
  HDR, other codec selections or other server versions.
* In a separate 4K direct test before the pacing change, a new RTP gap
  followed the previous one by 184 ms. Video had recovered at 69 ms.
  The probe discarded feedback inside 250 ms, while the viewer's
  next retry was due at 500 ms. The next complete decode took 579 ms.
  This timing is consistent with a missed feedback opportunity. No
  matching outbound packet trace was collected for that interval.
  The probe now keeps one pending request until the next permitted
  transmission even during silence. The timing regression checks the
  184/249/250 ms boundaries.
* A ROCK5 running Android 16 ran the CI-built ARM64 adapter against
  the same offline macOS peer. The three single-strip and three
  four-strip trials all matched the expected SSRCs and payload type.
  This exercises the message exchange only. Android live transport,
  rendering and input were not tested.
* For the LAN retest the full macOS development GUI (4055995) used
  the Rust negotiator and the updated probe (9a9dce1). Each 30-second
  SDR animation was sampled for about 24 seconds at the client. Count
  only increasing, checksum-valid numbers in the center marker. Missing
  samples can lengthen intervals. These counts do not measure latency
  or the total number of frames transmitted by the server.
  The 720p view-only trial produced 1,120 distinct numbers in 23.63 s
  (47.35/s, median 17 ms, p95 35 ms, longest 106 ms).
  Six 4K trials on one connection produced 49.35–51.42 changes/s.
  Two initial control suspensions were logged as inactive. The last
  four trials remained foreground with control enabled (p95 34–37 ms,
  longest interval 121 ms). Between re-enabling control and disconnect,
  two strip interruptions and one RTP gap reached presentation in
  81, 75 and 62 ms respectively. The 75 ms event followed the last
  sampling window. The 250 ms repeat-loss case did not occur live.
  Control state was observed without repeating the input target test.
  The server returned to its built-in display after both disconnects.

## Optional XDB GUI bindings

The default `rfb-ffi` build exports the existing VNC and Mac Screen Sharing
API. Enable `rfb-ffi/xdb` for the additional iOS-device API. Generate Swift
and Kotlin from the same feature-enabled library used by your app.

```sh
(
  cd core
  XDB_LIB_DIR=/opt/homebrew/opt/xdb/lib cargo build -p rfb-ffi --features xdb --locked
  cargo run -p rfb-ffi-bindgen --locked -- \
    generate --library target/debug/librfb_ffi.dylib \
    --language swift --language kotlin --out-dir target/gui-bindings --no-format
)
```

- `RemoteSession.set_quality` applies a fixed Tight JPEG quality hint on
  the current connection and requests a fresh update of the active viewport.
  The GUI presets can pass 3, 6, and 9 for Low, Balanced, and High. Manual
  selection prefers Tight, disables automatic adaptation, and stops
  advertising Apple's adaptive DCT. The selected server and encoding determine whether the JPEG
  hint affects the resulting picture.
- `RemoteSession.is_apple_remote` reports negotiated RFB 3.889. The
  `supports_file_upload` and `supports_file_download` methods independently
  report the capabilities advertised during Apple ServerInit. Use these to
  show the corresponding transfer actions.

- `ios_list_devices` returns the XDB `devices` result JSON, including all
  candidates and discovery warnings. Select a non-empty UDID to open.
- `IosSession.open` starts decoded video for the selected device over
  auto, USB, or Wi-Fi. The port selects the **local** XDB Server. Zero
  uses XDB's default resolution on the host.
- `next_frame` returns owned BGRA bytes, pixel dimensions, row pitch, the
  frame serial, and optional display size and orientation. Pass the last
  accepted serial on subsequent calls. A no-frame response yields nil/null.
  The wait argument is clamped to 1000 ms and bounds the server's frame
  wait. It does not impose an end-to-end socket deadline.
- `touch` takes normalized device coordinates and a press/release flag.
  `keyboard` takes the current set of USB HID key usages (empty releases all).
  Call `shutdown` explicitly for an observable shutdown result. After closing,
  session methods report `IosError.Closed`.
- Calls are synchronous and serialized per session. Run them off the UI thread.
  Use short frame waits so input and close can run between frame requests.

On macOS the feature links the shared XDB client, with XDB Server installed
on the Mac. With a Rust static library, the app still needs to link and
provide the shared XDB client. For Android, use an ABI-matched NDK build of
`libxdb_client.so` and package it alongside the Rust JNI library. The Android
host must start an embedded `libxdb_server.so` via XDB's server API and pass its
actual loopback port. The binding does not start or own an embedded server.
Android packaging and device acceptance are follow-up integration work.

Apple iOS/iPadOS currently use the RFB-only feature set. XDB 1.7.0 has no
validated iOS host build or app embedding target. Neither binding connects
to an XDB Server on a different host.

### Standalone XDB module

Apps that already consume the default RFB bindings can build XDB separately
and keep it out of their iOS/iPadOS targets. On macOS, from `core/`:

```sh
XDB_LIB_DIR=/opt/homebrew/opt/xdb/lib cargo build -p xdb-ffi --features xdb --locked
cargo run -p rfb-ffi-bindgen --locked -- generate --library target/debug/libxdb_ffi.dylib \
  --language swift --language kotlin --out-dir target/xdb-bindings --no-format
```

This generates `xdb_ffi.swift` and `xdb_ffiFFI`, and Kotlin package
`uniffi.xdb_ffi`. Put the Swift bindings in a separate target from the RFB
bindings. Link the macOS target to `libxdb_ffi.dylib` and make the matching
shared XDB client available to the loader. The API matches the combined
module's optional XDB interface. Build the regular RFB module without its
`xdb` feature when using the standalone module.


### Rust CLI discovery

With `--features xdb`, the Rust launcher handles standalone `--list-devices`
and its canonical decimal `--discovery-timeout` form through the XDB C ABI.
Mixed options and invalid arguments use the legacy parser. The standard
feature-free launcher also uses the legacy parser. Run
`python3 core/tests/discovery_parity.py LEGACY RUST_LAUNCHER` with an initialized
XDB submodule and a loader path to the shared XDB client to compare discovery
output and exit status without contacting a device.

### Rust SDL3 mirror

Build with `sdl3` and an SDL3 installation discoverable via pkg-config.
With that build, the ordinary `scrctl` entry (or a leading `--target-type ios`)
uses Rust for supported invocations, including the default unlimited mirror:

```sh
XDB_LIB_DIR=/opt/homebrew/opt/xdb/lib cargo build --manifest-path core/Cargo.toml \
  -p scrctl-cli --bin scrctl --features sdl3 --locked
DYLD_LIBRARY_PATH=/opt/homebrew/opt/xdb/lib \
  core/target/debug/scrctl --wifi auto --exit-after 120
```

The Rust SDL3 path uses XDB for decoded PCM, with the default SDL playback
device. It handles `-s`, `--wifi`, `--wifi-port`, `--no-hw-decode`,
`--window-title` / `--title`, `--no-audio`, `--no-audio-playback`,
`--audio-dup`, `--audio-buffer`, `--exit-after`, `--no-window` and
`-n` / `--no-control`.
Left click, drag and physical keys are forwarded. Focus loss, geometry changes
and shutdown release active input.

The Rust window forwards device shortcuts and multi-touch and supports
background keyboard input and screenshot polling.

```sh
DYLD_LIBRARY_PATH=/opt/homebrew/opt/xdb/lib XDB_LIB_DIR=/opt/homebrew/opt/xdb/lib \
  python3 core/tests/sdl_playback.py core/target/debug/scrctl \
  cargo test --manifest-path core/Cargo.toml -p scrctl-cli --bin scrctl --features sdl3 --locked --
```

The fixture uses SDL dummy video/audio by default. On macOS set
`SCRCTL_TEST_AUDIO_DRIVER=coreaudio` to exercise the system audio device
with silent test PCM.


### Device commands and headless regression

With XDB enabled, the launcher handles standalone `--list-apps`, `--copy`
(including an empty value) and `--paste`, with optional device selection.
The same route handles `--pair`, `--download-ddi`, and `--install-ddi`
with their standalone options. Management RPC events print pairing codes and
status messages on stderr. Combinations outside that parser, including `--lang`, use the incumbent
frontend. For `--no-window` with a positive `--exit-after`, Rust counts real
decoded frames and can play audio without initializing SDL video.

```sh
DYLD_LIBRARY_PATH=/opt/homebrew/opt/xdb/lib \
  python3 core/tests/device_cli_parity.py /opt/homebrew/bin/scrctl core/target/debug/scrctl
```

Bounded video-only recording (`--no-window --no-audio --exit-after N -r FILE`)
uses Rust for MP4, MKV and raw HEVC, including explicit `--record-format`.
XDB still writes the file. The launcher checks `media.finish` before reporting
success and closes the session even if finalization fails.
MP4/MKV capture audio unless `--no-audio` is set. `--no-audio-playback`
captures encoded AAC without opening SDL audio or requesting PCM.
Recording also supports a window, audio-only MP4/MKV (`--no-video`), an
explicit `--record-orientation` of 0/90/180/270, and an unlimited run
with normal exit or `--time-limit` for finalization. Headless recording
without a frame limit avoids video decode. The combined `--orientation`
option applies to both the display and container recording. The loopback test
checks RPC parameters and finalization order;
it does not produce an actual media file.


### Native CLI installation

CMake builds the Rust CLI with SDL3 and installs it as `bin/scrctl`.
Use a separate prefix on macOS for the bundled dylibs and local signatures.

```sh
cmake -S . -B build
cmake --build build
cmake --install build --prefix "$PWD/dist"
python3 tools/test_macos_install.py dist
```

Linux uses system SDL3 and installs the XDB client under `bin/lib`.
Windows scans the executable's imports to bundle the matching native DLLs.
