# Native SPICE transport evaluation

Status on 2026-12-16 — an experimental portable Rust client and an optional
Linux GTK viewer. No protocol probing is performed.

## Portable SPICE session

Choose the experimental SPICE TLS protocol explicitly. Use the server's
certificate name and its TLS port (the GUI suggests 5901). There is no
discovery, VNC fallback or plaintext retry. An existing VNC connection
retains its protocol. A SPICE agent on a VNC-only host does not create a
SPICE endpoint.

`ConnectionAttempt.connect_spice(host, port, ticket, ca_pem, view_only)`
returns the same UniFFI `RemoteSession` used by existing renderers. The
Rust client verifies the name and chain of every channel with rustls.
A non-empty PEM bundle replaces the public Mozilla roots. Only standard
SPICE ticket authentication is negotiated over TLS. An empty ticket is
allowed, and non-empty tickets are limited to 85 bytes without NUL.
The client does not support SASL or client certificates.

### Temporary virt-viewer connections

Open a trusted TLS SPICE .vv file, verify the endpoint shown and confirm.
Files are limited to 256 KiB. The direct form uses host and tls-port.
The Proxmox form uses the http proxy for each channel, keeps the opaque
routing host out of DNS and SNI, and checks both the supplied CA chain and
the full host-subject in certificate order before SPICE authentication.
No plaintext fallback or arbitrary proxy credentials are supported.
The file is not deleted or saved into the connection library. A consumed
connection is not reused. Download a new file if the ticket expires.

On 2026-12-15 tests/spice_tls.sh exercised a loopback CONNECT fixture
against a TLS QEMU guest with a PVE-style certificate subject. It checked
a mismatched subject, separate tunnels, the first framebuffer and single
use, then repeated direct TLS and input tests. This is not a live PVE test.
See the Proxmox remote_viewer_config and status implementation at
https://github.com/proxmox/pve-access-control/blob/master/src/PVE/AccessControl.pm
and https://github.com/proxmox/qemu-server/blob/master/src/PVE/API2/Qemu.pm.

### Proxmox VE connections

A saved PVE card identifies an HTTPS server (default 8006), a realm-qualified
user, an optional approved SHA-256 leaf fingerprint and a QEMU VM ID.
Verify a private certificate against a trusted copy before accepting it.
The certificate check sends no HTTP data. Login uses the public root set
or an exact approved leaf, without redirects. The PVE session and CSRF token
stay in memory. The password, routing token and SPICE ticket are not part
of the profile. This flow supports password login without second factors.

The client posts to `access/ticket` under `/api2/json/`, then gets
`cluster/resources?type=vm`. It excludes templates and containers and
resolves the current node again before each connection. For a running VM it
posts to `nodes/{node}/qemu/{vmid}/spiceproxy` with the API host as proxy.
The returned proxy must use that host. The viewer shares the TLS and
single-use checks of the file flow. Opening a .vv remains independent of
PVE login and does not create a card.

On 2026-12-16, `bash tests/spice_tls.sh` on Linux exercised a synthetic
HTTPS PVE API with the disposable TLS QEMU guest. The test rejected an
untrusted and a mismatched certificate, used an approved fingerprint,
handled a changed node, distinguished HTTP 403 from 401, retried the
console request and verified the 640 × 400 framebuffer through CONNECT.
On Unix the fixture expires a temporary ticket through a private QMP
socket before authentication. QEMU rejects it. The old viewer cannot be
reused. A second request under the same API login gets a different proxy
target and password and successfully displays the guest. This exercises
the transport with a test API, independently of the GUI retry policy.
The macOS 446 client separately connected to a running Windows VM from
a saved PVE card after interactive login and selection. The mobile direct
PVE login flow still needs end-to-end verification. File handling was
checked separately with a synthetic file on macOS, via Files on iPhone
and via an Android VIEW intent with a MediaStore URI on ROCK5.

A saved PVE card gets one automatic replacement ticket if CONNECT returns
401 or the SPICE authentication reply is PERMISSION_DENIED. The GUI reuses
the in-memory API login, never resubmits the password, and stops on a
second rejection. An API 401 instead requires signing in again. File
connections remain single use. Opening a viewer consumes its endpoint
before the network handshake. After a disconnect or failure, open a fresh
file. The app retains the failure category and offers no automatic or
manual retry of that viewer. See the [PVE proxy ticket check](https://github.com/proxmox/pve-http-server/blob/master/src/PVE/APIServer/AnyEvent.pm#L1541-L1550).

### Display channels

The main channel opens up to eight independent display channels and their
associated cursor channels. Each primary surface stays in its own BGRA
buffer. The desktop combines active channels left to right in channel ID
order, with a 16,777,216-pixel combined limit. The renderer receives ordered
damage, layout and resize events. A single channel preserves the server's
monitor rectangles. Absolute input maps desktop coordinates back to the
channel and its local position. This layout is local to the client.

The portable client requests AUTO_LZ on servers with preferred compression.
The CPU decodes raw and indexed bitmaps, QUIC, LZ, GLZ, zlib-wrapped GLZ,
JPEG, JPEG with alpha and chained LZ4 blocks. Drawing includes scaled
copies, clipping, copy-bits, transparency, common raster operations and
inline one-bit bitmap masks. FILL, OPAQUE and ROP3 support solid colors
and tiled images anchored to the surface, including snapshotting a source
surface before writing to it. Offscreen xRGB surfaces are
scoped to a display channel. Their contents become visible when copied
to the primary surface. Text with A1/A4/A8 coverage can use independent solid
or tiled foreground and background brushes. Cosmetic strokes support
line segments, closed paths, cubic Bézier curves and dash sequences,
including an initial gap. Cached masks and unsupported surface formats
can still end a session.

All platforms negotiate MJPEG, with per-stream tables, size changes and
clip lists. Apple and compatible Android devices also advertise H.264
and put it first when the server accepts codec preferences. The server
selects the encoder. Each display channel permits up to four H.264
sessions. Both decoders consume Annex B access units and keep decoding
hidden reference pictures. Hardware use depends on the device and stream.

On Apple, set `SCRCTL_SPICE_VIDEO_TRACE=1` to report VideoToolbox hardware
status (yes, no or unknown) and size once per decoder session. On Android,
a one-time MediaCodec probe decodes a local 320x240 red IDR and checks its
colour. If it fails, the client only offers MJPEG. A failure after stream
selection does not renegotiate the codec mid-session. On API 28 and later
the Android log tag `ScrctlSpice` reports the codec component when available.
Linear planar and semiplanar YUV420 are converted to BGRA on the CPU, using
NEON on arm64. Aligned pairs of rows share the 4:2:0 chroma calculation.
Other crops and tails keep the single-row path. Vendor-specific tiled
layouts are rejected.

The decoded BGRA frame still passes through host memory. A complete
top-down picture covering the entire surface can exchange its buffer with
the framebuffer. AVC keeps at most one previous surface per display channel
for reuse. Partial or flipped unscaled pictures copy visible row spans.
Fully clipped AVC pictures still update codec references, with no BGRA
readback. This does not drop visible packets based on their timestamps.
There is no audio/video clock synchronization.

Video packets are decoded in order outside the framebuffer lock. Readers
can copy the last complete picture while the decoder works. When several
frame notifications are already queued, `next_event` reports the newest
sequence and the combined damage. It never waits to form a batch or merges
across a cursor, layout, resize or other non-frame event. Sequence gaps
here do not imply skipped input to the video decoder.

Input covers US set-1 keyboard transitions, pointer motion, buttons and
vertical wheel. On macOS the SPICE display menu requests a new mouse
mode without reconnecting. The server's confirmation determines the
active mode. In server mode click the image to capture the mouse. AppKit
device deltas bypass framebuffer normalization. Tap the configured release
key (right Option by default) or switch windows to release. For callers
sending positions in server mode, the first relative origin is the guest
cursor if available, otherwise the first sample.
Absolute input starts only after the server confirms client mode, including
when a tablet or agent becomes available after the initial handshake.
Set SCRCTL_SPICE_MOUSE_TRACE=1 to log supported and active mouse modes
(1 server, 2 client, 3 both supported) without logging input or credentials.

On 2026-12-15 the macOS test client opened a live PVE .vv file and sent
digits and backspace to Windows Notepad. Drag selection and right click
failed there before the fix. An isolated Linux QXL fixture then opened
the guest agent serial port one second after display setup. Before the
fix QEMU emitted relative input only. After the fix the guest port received
six mouse states. Move to (300, 200), press left, drag to (400, 200),
release, press right and release. This checks delivery to the agent port,
not Windows processing. In a separate live PVE run, macOS build 434
started in client mode but Windows Notepad still did not show a selection
or context menu. This preceded the explicit guest-agent handshake.

Horizontal steps on the normal pointer path are translated to Shift and
vertical wheel pulses. Guest application support varies. Buttons 6 and 7
are side buttons in SPICE. Unicode text uses the guest clipboard when
available. The keyboard still sends US scan codes. Set
`SCRCTL_SPICE_RELATIVE_MOUSE=1` before launch to request server mode.

### Portable guest services

Interactive sessions start the main-channel agent when present and handle
token grants and fragmented messages. Text uses the UTF-8 clipboard type
with a 1 MiB limit. Automatic sharing is opt-in on saved SPICE connections.
Temporary viewer files only allow explicit transfers. Before the first layout, the agent determines resize support.
Once a layout arrives, only a single active monitor with ID 0 is eligible.
A change must match the observed size on that layout within six seconds.
Neither a guest reply nor the combined width of two monitors confirms it.
Window following waits 450 ms for size changes to settle. Stopping it
discards queued requests but cannot undo a change already sent.

An upload sends one base name and declared size. Wait for guest permission
before reading chunks up to 64 KiB. The agent stream splits those chunks by
server credit. Only final guest SUCCESS completes the transfer. Cancellation
and timeout end the pending operation. Playback is opt-in. Channel 5
negotiates raw signed little-endian 16-bit mono or stereo, and queues at most
16 packets or 250 ms. No microphone channel is opened.

### Portable verification on 2026-12-15

* Mac test build 439 on a real PVE QXL Windows guest with a directly
  attached SPICE agent (default clipboard) received clipboard and resize
  capabilities. Send a unique string with Latin letters, Chinese characters
  and digits to Notepad. Paste, drag-select a distinct substring, copy in
  Windows, then fetch in the Mac menu. Both strings matched. Requests for
  1280×720 and 1920×1080 left the 1280×800 desktop unchanged.
* Mac build 440 opened a new PVE session with AUTO_LZ requested. Upload
  a small text file from the session toolbar, open the received file on the
  Windows desktop in Notepad, then compare its text with the source.
  The text matched. This covers client-to-guest transfer of one file.
* On iPhone, build 440 launched after signing both embedded debug
  libraries and the enclosing app. A synthetic viewer file opened the
  confirmation prompt. The live PVE connection and iOS input are pending.
* Android test build 160 on a Xiaomi 13 Ultra opened a fresh PVE viewer
  file with the quick-connect picker. The same desktop appeared. Tapping
  cleared the selection, keyboard input added digits, and local actual-size
  and fit actions changed the viewport. The 1280×720 request timed out
  without a false success. These tests do not establish driver behavior on
  other guests or prove hardware decoding.
* Run `cargo test --locked -p spice-engine --lib` and `bash tests/spice_tls.sh`
  on a Linux host with QEMU, SPICE, NASM and OpenSSL. Direct TLS, CONNECT,
  input and three color stages passed. A separate QXL fixture with two
  1024×768 heads on one canvas passed all three stages and cursor checks.
  For separate QXL adapters, see [independent display validation](#independent-display-validation).
* For the ignored `agent_bridge` test, use an isolated QXL TLS guest with
  a synthetic agent on com.redhat.spice.0, VDI client port 1. Supply the
  fixture directory as SCRCTL_SPICE_FIXTURE with ticket and tls/ca-cert.pem,
  and the loopback port as SCRCTL_SPICE_PORT. Advertise monitor configuration
  and on-demand text, offer guest-fixture-剪贴板, request and compare the
  6,006-byte return text (6,000 ASCII A characters followed by 中文).
  Keep the surface unchanged and trace qxl_client_monitors_config_crc.
  The test passed. QXL consumed the 800×600 request directly, with the
  expected 1,028-byte monitor block CRC 908696078. No guest resize was
  inferred. A separate synthetic upload received 7,000 matching bytes in
  five DATA messages before returning SUCCESS.
* On a disposable QEMU TLS endpoint, compare no sound hardware with
  `-audiodev spice,id=snd -device intel-hda -device hda-output,audiodev=snd`.
  Enabling and reopening playback negotiated RAW only on the latter and
  closing removed channel 5. No audio samples or audible output were
  verified in this silent fixture.

### Follow-up verification on 2026-12-16

* Windows 11 IoT Enterprise LTSC 24H2 initially used Microsoft Basic
  Display Adapter. The resolution control was disabled at 1280×800.
  Install the matching Microsoft-signed Red Hat QXL controller driver
  (10.0.0.21000). Device Manager reported no error. With a single
  active display and a direct SPICE agent, use macOS Scrctl build 440
  over PVE SPICE TLS. In Display Settings → Remote Resolution, request
  1280×720 starting at 1920×1080, then restore 1920×1080. At each step
  compare the framebuffer dimensions with CurrentHorizontalResolution
  and CurrentVerticalResolution from Win32_VideoController. Both sides
  agreed at all three sizes.
* Repeat the same sequence with one new PVE file per client. The
  iPhone 13 mini running iOS 27.0.1 and Scrctl 440 was operated through
  Device Hub. The Xiaomi 13 Ultra ran the XDB debug variant of build
  160. Both received the Windows desktop and reported 1920×1080,
  1280×720, then 1920×1080 in the remote resolution menu. The guest
  reported matching values. Disconnect each client before testing the
  next. This covers fixed sizes on one head. It predates the iOS Quick
  Connect file button and does not exercise automatic window resizing.
  See [RFB validation](README.md#rfb-resize-checks)
  for the separate QEMU VNC guest.
* On an isolated QEMU 10.0.13 guest with an AC97 device and SPICE audio,
  generate a stereo 44.1 kHz square wave through ALSA. Over TLS the
  portable client received 48 kHz stereo PCM. In about three seconds,
  288,942 of 288,960 interleaved samples were nonzero (301 packets).
  Disable playback and check that `next_audio()` returns `None`. After
  re-enabling, 287,982 of 288,000 samples were nonzero (300 packets).
  Peak magnitude was 12,000 in each run. This checks the receiver only.
  The Windows guest above had no audio device. Speaker playback and the
  location of the sample rate conversion remain unverified.
* On macOS build 440 open a separate loopback TLS guest with AC97
  and a continuous 441 Hz square wave. Toggle Play Guest Audio on,
  off, on and off. Sample Scrctl's application output with ScreenCaptureKit
  at 48 kHz using half-second windows and count rising crossings.
  Stable windows measured 440–444 Hz on the first run and 440–446 Hz on
  the second. RMS returned to zero after both stops. This verifies the
  application output only. No microphone, physical speaker measurement,
  mobile audio or Windows sound device was involved.
* On 2026-12-16, iPhone build 446 and ROCK5 VNC debug build 168
  opened separate temporary TLS guests from the quick-connect file picker
  and Android VIEW intent respectively. The guests generated a quiet
  441 Hz signal through AC97. Playback was off on entry. QMP showed
  channel 5 appearing, disappearing and returning with the playback
  toggle on both clients. On iPhone, the first active channel sent
  2,384,592 additional bytes in 12 seconds. On ROCK5, Android reported
  two separate 48 kHz stereo AudioTrack instances for the test process.
  Both went from started to paused and stopped. The display remained
  connected when audio stopped. These observations cover channel traffic
  and Android playback state. They do not measure physical speaker output.
* In a separate Linux QXL test, a minimal agent advertised resize support
  and Xorg applied the preferred mode from QXL using RandR. Core changed
  1024 × 768 to 1280 × 720 and back. Both requests completed successfully
  with matching guest and client geometry.
* With an isolated, ad hoc signed copy of macOS CI build 450, open a
  temporary viewer against that same guest. Fit Remote Desktop to Window
  changed the guest to 1120 × 728. Three quick window changes to
  1100 × 750, 1040 × 720 and 960 × 672 sent just one more QXL monitor
  configuration. The Mac menu and Xorg both reported 960 × 640. Selecting
  Keep Current Resolution and restoring the original window produced no
  further QXL request. Stopping the guest showed the network error and
  a prompt for a fresh .vv with only a Close button.
* In an isolated copy of the a39ecd2 client change the preferred
  compression from AUTO_LZ (3) to LZ4 (7) and tally image descriptor
  types during `bash tests/spice_tls.sh`. QEMU sent 44 type-109 images.
  All three color checks and input traces passed. The unmodified
  AUTO_LZ run passed separately. This does not establish which encoding
  a production server will choose.
* Run `cargo test --locked -p spice-engine --lib` in core. Synthetic
  draws cover offscreen lifetime and copy, mask clipping and inversion,
  LZ4 orientation, block history, truncated input, clipped and overlapping
  glyphs and solid path segments. These changes postdate build 440.
  Real QXL text and line command coverage remains unconfirmed.

### Isolating absolute pointer failures on QXL (2026-12-15)

Use the QEMU monitor's read-only `info mice`, `info usb` and `info chardev`
to identify the route. SPICE client mode (2) confirms that the server
accepted absolute packets. It does not identify the final input device
or confirm that the desktop acted on a click.

Repeating the six mouse states above on isolated QEMU 10.0.13 with Core
`475c80d` produced the following results.

| Route | Guest observation |
| --- | --- |
| USB tablet, no connected agent, 720×400 | evdev ABS X 13652 → 18203, Y 16383. BTN_LEFT and BTN_RIGHT pressed and released. |
| SPICE with native `spicevmc`, guest port opened before or after connecting | Agent received (300, 200) → (400, 200), display 0, with the expected button masks. |
| SPICE with built-in `qemu-vdagent`, 2048×768 | Agent received (149, 199) → (199, 199), display 255. |
| VNC on the same 2048×768 fixture, after negotiating PointerTypeChange (-257) and confirming absolute mode | Agent received (299, 199) → (399, 199), display 0. |

The 2048×768 framebuffer had one active 1024×768 Xorg output. The
observations are consistent with QEMU passing no source console in
[SPICE input](https://github.com/qemu/qemu/blob/v10.0.13/ui/spice-input.c),
then using fallback dimensions and an invalid display index in
[qemu-vdagent](https://github.com/qemu/qemu/blob/v10.0.13/ui/vdagent.c).
Do not scale client coordinates to compensate. The ratio depends on the
framebuffer, and that would leave the display ID unchanged.

On PVE 9.3.1 with QEMU 11.1.3 and Windows QXL, `clipboard=vnc` routed
the agent through `qemu-vdagent`. The monitor listed a PS/2 mouse and
a vdagent mouse, no USB tablet. macOS build 436 negotiated client mode
but absolute drag selection and right click failed. In server mode the
pointer moved, and right click and drag worked after moving via noVNC.
This is not a clean test of independent server mode button routing.
Selecting Default for Clipboard and performing a full guest shutdown and
start kept QXL, changed the agent backend to `spicevmc`, and produced a
SPICE agent connection and a confirmed switch to client mode. With no noVNC viewer open, build 436 selected digits 3 through 7 of a
ten-digit line by absolute drag in Notepad and opened the context menu
at the target. This trades away the noVNC agent clipboard. No raw
agent packets were recorded from Windows. The Linux traces above are
a reproduction on a different QEMU version.

### TLS and display checks on 2026-12-15

From the repository root with QEMU, SeaBIOS, OpenSSL, NASM and Rust installed
on Linux, reserve loopback port 26091 and run

```sh
bash core/tests/spice_tls.sh
COMPRESSION=off bash core/tests/spice_tls.sh
```

The script creates a temporary CA, a localhost certificate, a random
ticket and a diskless test guest. The test checks rejection of an untrusted
chain, a name mismatch and an invalid ticket. QEMU logs expected TLS and
authentication warnings. A read-only connection receives a blue frame and
refuses input. A control connection changes the image to red then green
using A and B, and sends relative motion and a left click. A new connection
reads the green frame. The original guest process stays up across these
connections. This tests explicit reconnect, not the GUI retry timer.
The initial QEMU 10.0.13 runs with off and auto_glz server settings
requested raw pixels. In a later run with client preference AUTO_LZ,
the auto_lz, quic and auto_glz server configurations each produced 44
LZ_RGB images (type 101). The server setting alone does not identify the
wire codec. A separate comparison of 80 images from the reference QUIC
encoder matched the decoded pixels, including alpha and 1080p cases.
Live GLZ and MJPEG playback remain unverified.

The separate ignored `rfb-ffi` test `qxl` needs an isolated TLS fixture
with a Linux QXL X server. Set `SCRCTL_SPICE_FIXTURE` to the directory with
`ticket` and `tls/ca-cert.pem`, using the same localhost endpoint.
Configure two adjacent 1024 × 768 heads using xrandr. Present red/green,
green/blue and blue/red across the heads while switching between two
cursor masks after connection. Build the test with `--no-run` before starting
the guest animation. Run the prebuilt test at the first stage. A late
connection can miss all changes. Both prebuilt reruns passed.

```sh
cargo test --manifest-path core/Cargo.toml -p rfb-ffi --test spice qxl -- --ignored --nocapture
```

The shared interface returned the two offsets 0 and 1024, three matching
pairs sampled on a 4-pixel grid and two distinct 64 × 64 cursor bitmaps.
The second output was forced on in Xrandr. This verifies a combined
2048 × 768 surface, not two native windows or separate display channels.
See the portable verification section for the separate Windows guest and
physical device checks.

## Run the viewer

Build on a Linux desktop with pkg-config and the development files for
spice-gtk 0.42 or newer (Debian libspice-client-gtk-3.0-dev).

```sh
cargo build --locked --manifest-path core/Cargo.toml -p scrctl-cli --bin scrctl --features spice
core/target/debug/scrctl --target-type spice --socket /absolute/path/to/guest.sock --view-only
```

Use an existing trusted local SPICE Unix socket. A private directory should
restrict access to it. Alternatively, use a TLS endpoint and provide a
ticket through standard input from a trusted source.

```sh
core/target/debug/scrctl --target-type spice --host guest.example.org --tls-port 5901 \
    --ca-file /path/to/ca.pem --ticket-stdin < /path/to/private-ticket
```

Omit `--ca-file` for system roots and `--ticket-stdin` for a server that
requires no ticket. All network channels require TLS. On the isolated
Linux fixture, the GTK window showed blue, red and green over TLS and the
guest debug port emitted 01 04 02.

Leave off `--view-only` to send input. Select a single display with
`--display-channel N` or choose a head on channel zero with `--monitor M`.
Both default to zero.
No monitor layout is saved. Closing the viewer ends this session.

Clipboard sharing and automatic guest resizing are disabled by default.
`--clipboard` enables bidirectional sharing and `--resize-guest` follows
the window for a single primary display. Each waits for the corresponding
guest agent capability. The title indicates when capabilities are missing.

* `--file-drop` lets you drag local files onto the viewer for transfer to
  the guest. It requires an agent and a writable guest destination. A
  guest may still reject a transfer after it starts. Inspect stderr for
  transfer errors. The CLI does not enable folder sharing.
* `--playback` enables guest sound through spice-gtk and GStreamer. Install
  the runtime plugins for the desired audio sink. Only playback is
  requested. The viewer filters out the record channel before the GTK
  audio manager handles new channels.

Both flags default to off. View-only mode rejects clipboard sharing, guest
resize and file drops. It allows listening. USB redirection stays disabled.

The Linux CLI owns the GTK event loop on its main thread. Its small C
adapter uses [SpiceDisplay](https://www.spice-space.org/api/spice-gtk/SpiceDisplay.html)
for display lifecycle, key translation and cursor handling. No raw surface
pointer crosses the Rust ABI.

## Repeatable Linux smoke test

Install QEMU with SPICE/QXL, SeaBIOS, NASM, Xvfb, xauth, xdotool and
ImageMagick. Run from the repository root after the optional build.

```sh
bash core/tests/spice_viewer.sh core/target/debug/scrctl
```

The test boots a tiny VGA program in a new diskless QEMU guest with a
read-only floppy, no network adapter and a private Unix socket. It uses
a separate X display for each run. On Debian 13, QEMU 10.0.13 and
spice-gtk 0.42, the control and missing-agent runs showed blue, red and
green in the actual window and emitted guest bytes 01 04 02. QEMU also
reported relative mouse motion and right button press and release.
The read-only run stayed blue and emitted only 01, with no key or pointer
events. A missing socket and a missing display channel both returned
failure. The script does not require a desktop inside the guest.

## Additional guest checks on 2026-12-15

A separate, disposable Linux 6.12 guest used QXL, Xorg, spice-vdagent
0.22.1 and a virtio-serial port named `com.redhat.spice.0`. It had no NIC
or persistent disks. The CLI ran under Xvfb. These checks are separate from
the automated VGA smoke test.

* With `--clipboard`, write distinct synthetic text to each side using xclip
  and verify the opposite CLIPBOARD selection after each change. Both
  directions matched. Under `--view-only` each side retained its own text.
* Change the root cursor between two bitmap shapes with xsetroot. XFixes
  reported different cursor image hashes over the viewer. The same 32×32
  window region underneath had zero differing pixels.
* With `--resize-guest`, resize the window to 1280×720. The QXL guest
  marked that mode preferred but its bare X server stayed at 1024×768.
  After running `xrandr --output Virtual-1 --preferred` inside the guest,
  the X server, SPICE monitor report and viewer title agreed on 1280×720.
  The viewer title reports the applied geometry. Automatic application
  depends on the guest display manager.
* With QXL `max_outputs=2`, configure a 1024×768 red primary and an
  800×600 green secondary at +1024+0. With `--monitor 1` the viewer
  reported 800×600 and the center pixel was green. Automatic resizing
  was inhibited. This tests one selected head, not simultaneous windows.
* Drop a synthetic 36-byte text file from a local GTK drag source. The
  guest refused it when no download location was configured. With
  spice-vdagent configured to receive files in the disposable guest's
  Downloads directory the SHA-256 values on both ends matched.
* In a separate QEMU test, route a synthetic 440 Hz PC speaker tone to
  the SPICE audio backend and a private PulseAudio null sink. The server
  also offered an HDA record channel. With playback enabled the client
  opened the playback channel (Opus, stereo, 48 kHz), not the record
  channel. The sink monitor's strongest tested component was 440 Hz.
  With playback disabled the sink samples were zero. Physical speakers
  and other versions of the native audio stack were not tested.

## Why the display transport matters

A QEMU VNC server can bridge clipboard text to a running SPICE guest agent
through qemu-vdagent without an active SPICE graphics server. That bridge
does not provide a SPICE main channel. The tested Windows VM used QXL
and VNC. No change to the VM is required for the RFB client work.

In QEMU 10.0.13 the [VNC handler](https://github.com/qemu/qemu/blob/v10.0.13/ui/vnc.c#L2455-L2482)
forwards dimensions through the display UI callback or sends result 3.
[QXL](https://github.com/qemu/qemu/blob/v10.0.13/hw/display/qxl.c#L1159-L1168)
has a SPICE monitor configuration callback but no equivalent console UI
callback. [VirtIO GPU](https://github.com/qemu/qemu/blob/v10.0.13/hw/display/virtio-gpu-base.c#L153-L159)
does implement the latter. Neither capability alone proves that a guest
driver will apply a particular size. The portable SPICE tests above cover a different path.

A separate isolated TLS guest verified an upload of 16,777,253 bytes
in 64 KiB application writes and a final 37-byte write. The guest checked
each byte across 8,449 DATA messages and returned SUCCESS. The client
confirmed completion. This covers the portable transport only.

## Independent display validation

On 2026-12-16 a disposable Linux guest with QXL VGA and a second QXL
adapter ran two Xorg screens. QMP reported display and cursor channels
0 and 1. The portable client observed an 800 × 600 red screen followed
by a 1440 × 600 desktop with a 640 × 480 blue screen on the right.
Both per-screen reads and a read spanning the seam matched the combined
BGRA frame pixel for pixel. This checks Core compositing.

On the same date, the Mac GUI (CI build 450) connected over TLS to
a disposable dual-QXL Linux guest with a spicevmc agent. Switching
between all displays and each one separately showed the two solid
colors as expected. Center clicks in single-display mode arrived at
(400, 300) on display 0 and (320, 240) on display 1. With both visible,
the agent observed continuous left-button state over the seam in both
directions and release on the destination. This checks agent events,
not application-level drag and drop.

In another isolated guest, the same Mac client sent 33,554,432 bytes
in 16,896 packets, verified byte for byte. Cancelling a 64 MiB upload
delivered CANCELLED after 17,933,664 bytes. A third file of 4,099 bytes
passed validation in the same session. The receiver validated in memory,
so it measured protocol delivery only.

On 2026-12-16, macOS CI build 454 opened a saved PVE connection to a
Windows 11 QXL guest. The tester started a 512 MiB sparse file upload
and chose Cancel Upload while the transfer was active. A guest-side
poll observed the desktop file appear and disappear about three seconds
apart without manual deletion. Its reported length stayed at zero while
open, so this run cannot quantify the bytes written before cancellation.
A subsequent 19-byte upload in the same session matched the source SHA-256.
After removing that verified file, no test files remained on the guest
desktop or in Downloads. This covers the tested Windows agent only.

A TLS test server offering 1920x1080 H.264 confirmed VideoToolbox hardware
decoding in macOS build 452. On a Xiaomi 13 Ultra, the Android Core client
preferred H.264 over MJPEG and selected `c2.qti.avc.decoder`. With a 60-frame
clip looped at 15 fps, all 65 sampled framebuffer hashes matched standalone
decoding in sequence. This checks Core delivery, not screen presentation
or encoder selection by a production PVE host.

## Remaining integration work

- Check mobile window following, direct PVE login on mobile and
  reconnect after expiry on a live PVE server. The one-retry rule has GUI unit tests.
- Track SSH, drag and clipboard file workflows in the [file transfer roadmap](../docs/ROADMAP.md).
- Check audible output on mobile and partial file cleanup with other guest agents.
- Check production SPICE encoder selection, end-to-end video latency,
  Android GUI presentation and additional Android codec implementations.
