# Sunshine client

Choose Sunshine in Scrctl for macOS, iOS, iPadOS or Android. Enter a trusted
host and its GameStream base port (default 47989). The host also needs direct
TCP and UDP reachability. Scrctl's built-in TCP tunnels do not transport this
protocol. Use a private network. The management UI (normally HTTPS on 47990)
is only needed by the host administrator.

1. Verify the requesting device and confirm the displayed PIN in Sunshine.
2. Choose Desktop or another published application. Resume the running app
   when appropriate. Disconnecting leaves the host application available.
3. Pair each client separately. Pairing material uses the Apple Keychain or
   Android Keystore-backed storage. If the server identity changes, check the
   host before pairing again.

## Media and input

The shared Rust engine exposes GsHost and GsSession through rfb-ffi. It
handles pairing, catalog, launch/resume, RTSP, reliable control, video FEC
and stereo Opus. The receiver shares a local UDP socket for audio and video
and checks the negotiated host and source ports. Clients decode H.264 or
HEVC with platform APIs. The host needs a functioning audio endpoint for
sound. Stream settings are requests and do not change the display mode by
themselves.

Keyboard, pointer, mobile gestures and up to four standard gamepads are
supported. Gamepad forwarding requires a compatible virtual controller on
the host. Rumble, motion sensors and HDR are outside this implementation.
A video pause neutralizes input immediately. The engine retains neutral
controller slots for up to 1.5 seconds to avoid re-enumeration on brief
stalls. Explicit view-only mode detaches them immediately.

## Verification

Run the following in core, then follow the [loopback lab](../tools/sunshine-lab/README.md)
for pairing and streaming with synthetic data.

```sh
cargo test --locked -p 'gamestream-*'
cargo clippy --locked -p 'gamestream-*' --all-targets -- -D warnings
```

Keep the [dependency notices](../core/crates/gamestream-engine/Sunshine-Notices.txt)
in sync with both GUI resource copies when updating libraries.
