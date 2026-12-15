# Native SPICE transport evaluation

Status on 2026-12-15 — an experimental portable Rust client and an optional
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

The main channel attaches display zero, cursor zero when available, and
inputs zero for interactive sessions. The display requests uncompressed
bitmaps when supported. A bounded event queue carries damage and layout
metadata. The BGRA primary surface uses the existing region sampler and
is limited to 16,777,216 pixels. The initial implementation handles raw
24/32-bit bitmap copies without scaling, solid fills, black/white fills,
copy-bits, clipping and multiple heads on one primary surface. Compressed
images, video streams, additional display channels and unsupported drawing
operations can end the session. This path can consume substantial bandwidth.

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

Unicode text injection and horizontal scrolling are unavailable.
Interactive sessions start the agent stream when available and advertise
only mouse support, once per attachment and subject to server credit.
For diagnostic comparisons set SCRCTL_SPICE_RELATIVE_MOUSE=1 before
launch to request server mode. Pointer acceleration in the guest can
still affect the resulting position. The portable backend does not yet
implement audio, clipboard, file transfer or guest resizing. The optional Linux viewer
retains its independent spice-gtk implementation for those features.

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
QEMU 10.0.13 passed with both off and auto_glz server settings. Both runs
requested raw pixels, so neither demonstrates a GLZ decoder.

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
Windows QXL, physical devices and native GUI rendering remain unverified.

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
driver will apply a particular size. No live resize was attempted on QXL.

## Remaining integration work

- Verify guest agent behavior on Windows QXL, including clipboard in both
  directions and geometry independently confirmed inside the guest.
- Verify automatic reconnect, native GUI rendering, multi-channel displays
  and simultaneous windows. Keep the existing guest layout by default.
- Extend the portable display decoder and add guest-agent features.
- Review native dependencies and redistribution for every platform before
  packaging. Check playback latency, large transfers and cancellation.
