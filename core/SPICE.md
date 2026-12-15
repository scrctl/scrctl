# Native SPICE transport evaluation

Status as of 2026-12-15 — design only. The VNC client cannot speak SPICE.
Do not auto-detect one by sending the other protocol on an existing connection.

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

## Proposed first slice

1. Prototype a separate, opt-in client on Linux. Use an isolated test endpoint
   and an explicit SPICE connection type. Keep VNC as the default. Do not
   change existing VM channels or start another service on a user's VM.
2. Evaluate [spice-client-glib 0.8.0](https://docs.rs/crate/spice-client-glib/0.8.0)
   on a dedicated GLib main context. Its Rust wrapper declares MIT. The
   [native spice-gtk 0.42 source package](https://metadata.ftp-master.debian.org/changelogs/main/s/spice-gtk/spice-gtk_0.42-3_copyright)
   declares LGPL-2.1+ for the main code and lists component exceptions.
   Inventory native dependencies and redistribution requirements for each
   target before adding any library to a release. The SSH build machine
   lacks the native development package. No dependency has been added.
3. Connect the main and display channels first. Copy dirty regions from
   [display-primary-create and display-invalidate](https://www.spice-space.org/api/spice-gtk/SpiceDisplayChannel.html)
   into the existing renderer's pixel format. Respect stride and surface
   lifetime. Destroy old surfaces on replacement and bound pending damage.
   Verify first frame, subsequent changes, disconnect and reconnect.
4. Map the inputs and cursor channels to the existing platform session
   interfaces. Exercise keyboard, pointer and observe-only behavior. Retain
   explicit clipboard opt-in. Keep credentials out of URLs, logs and profiles.
5. Reuse the resolution controls only for a capable main channel. Check
   agent state, send [monitor configuration](https://docs.rs/spice-client-glib/0.8.0/spice_client_glib/struct.MainChannel.html)
   and independently verify the resulting display geometry and guest settings.
   Require a real Windows QXL test and a missing-agent fallback before claiming
   support. Test multiple monitors separately before allowing layout edits.

Do not ship a selectable protocol until an end-to-end connection works.
Evaluate audio, folder sharing and device redirection independently later.
