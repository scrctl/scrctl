# Third-party notices

The frontend links SDL3 (zlib) and the XDeviceBridge client library
(LGPL-3.0-only). Cargo.lock records the Rust dependencies.

The Apple DCT decoder includes Rust code ported from stb_image under the MIT
license. The stb license is installed under `share/licenses/stb`.

XDeviceBridge LICENSE and COPYING.GPLv3 are installed under
`share/licenses/XDeviceBridge`. Its fixed source tree is included in the matching
source-materials archive. Other runtime licenses, source versions and build
recipes are recorded by the platform packaging tools.

Device protocols, OpenSSL, libcurl, plist, lwIP, mDNS, DDI and live media decoding
belong to the separately installed XDeviceBridge Server. Their notices and source
materials are maintained by that project. DDI payloads are downloaded separately.

The experimental Linux CLI feature `spice` dynamically links the system
[spice-gtk](https://www.spice-space.org/) and GTK 3 libraries. They are
not bundled by the default build. See the
[spice-gtk 0.42 component notices](https://metadata.ftp-master.debian.org/changelogs/main/s/spice-gtk/spice-gtk_0.42-3_copyright)
for LGPL-2.1+ terms and component-specific licenses.

## Sunshine client

[License texts and attributions](core/crates/gamestream-engine/Sunshine-Notices.txt) cover nanors, pem, rcgen, rusty_enet, rusty-opus and yasna. See also [nanors source and changes](core/crates/gamestream-engine/video/vendor/nanors/README.md).
