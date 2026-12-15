# Native SPICE transport evaluation

Status on 2026-12-15 — optional Linux CLI viewer. The VNC and mobile
clients keep their existing transports. No protocol probing is performed.

## Run the viewer

Build on a Linux desktop with pkg-config and the development files for
spice-gtk 0.42 or newer (Debian libspice-client-gtk-3.0-dev).

```sh
cargo build --locked --manifest-path core/Cargo.toml -p scrctl-cli --bin scrctl --features spice
core/target/debug/scrctl --target-type spice --socket /absolute/path/to/guest.sock --view-only
```

Use an existing trusted local SPICE Unix socket. A private directory should
restrict access to it. Network URLs and ticket authentication are outside
this prototype. Leave off `--view-only` to send input. Select a single display with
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
pointer crosses the Rust ABI. Other frontends will need a separate
transport and pixel adapter to reuse the existing renderers.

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
- Exercise reconnects and simultaneous windows before exposing layout edits. Keep the existing guest layout by default.
- Evaluate [spice-client-glib](https://docs.rs/crate/spice-client-glib/0.8.0)
  on a dedicated GLib context for the cross-platform session interface.
  Check stride and surface lifetime and bound pending display damage.
- Review native dependencies and redistribution for every platform before
  packaging. Check playback latency, large transfers and cancellation.
