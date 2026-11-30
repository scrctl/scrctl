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
