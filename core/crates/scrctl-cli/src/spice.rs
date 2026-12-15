//! Optional Linux frontend. Never interpret an RFB endpoint as a SPICE URI.
use clap::Parser;
use std::error::Error;
use std::ffi::{CString, OsString, c_char, c_int};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

#[derive(Parser)]
#[command(about = "Open a local SPICE display (experimental, Linux only)")]
struct Args {
    /// Absolute path to a trusted QEMU SPICE Unix socket.
    #[arg(long)]
    socket: PathBuf,
    /// Block remote input, clipboard sharing and guest resize.
    #[arg(long, conflicts_with_all = ["clipboard", "resize_guest", "file_drop"])]
    view_only: bool,
    /// Share the local clipboard with the guest agent in both directions.
    #[arg(long)]
    clipboard: bool,
    /// Ask a capable guest agent to adapt the display to the window.
    #[arg(long)]
    resize_guest: bool,
    /// Allow dragging files from this desktop into a capable guest.
    #[arg(long)]
    file_drop: bool,
    /// Play guest audio locally without sharing a microphone.
    #[arg(long)]
    playback: bool,
    /// Select a SPICE display channel (not a guest monitor index).
    #[arg(long, default_value_t = 0)]
    display_channel: u8,
    /// Select a monitor on display channel zero (defaults to the first).
    #[arg(long, default_value_t = 0)]
    monitor: u8,
}

unsafe extern "C" {
    fn scrctl_spice_view(
        socket: *const c_char,
        channel: c_int,
        monitor: c_int,
        view_only: c_int,
        clipboard: c_int,
        resize_guest: c_int,
        file_drop: c_int,
        playback: c_int,
    ) -> c_int;
}

pub(super) fn run(args: impl Iterator<Item = OsString>) -> Result<i32, Box<dyn Error>> {
    let args =
        Args::parse_from(std::iter::once(OsString::from("scrctl --target-type spice")).chain(args));
    if !args.socket.is_absolute() {
        return Err("--socket requires an absolute Unix socket path".into());
    }
    if args.display_channel != 0 && args.monitor != 0 {
        return Err("monitor selection requires display channel zero".into());
    }
    let socket = CString::new(args.socket.as_os_str().as_bytes())?;
    // SAFETY: the CLI calls this once on its main thread. The socket string
    // stays alive throughout GTK's blocking event loop and is copied by GLib.
    Ok(unsafe {
        scrctl_spice_view(
            socket.as_ptr(),
            args.display_channel.into(),
            args.monitor.into(),
            args.view_only.into(),
            args.clipboard.into(),
            args.resize_guest.into(),
            args.file_drop.into(),
            args.playback.into(),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_unsupported_targets_before_opening_a_window() {
        for params in [
            vec!["--socket", "relative.sock"],
            vec![
                "--socket",
                "/tmp/example.sock",
                "--monitor",
                "1",
                "--display-channel",
                "1",
            ],
        ] {
            assert!(run(params.into_iter().map(OsString::from)).is_err());
        }
    }

    #[test]
    fn sharing_and_resize_are_opt_in_and_incompatible_with_view_only() {
        let base = ["scrctl", "--socket", "/tmp/example.sock"];
        let args = Args::try_parse_from(base).unwrap();
        assert!(!args.clipboard && !args.resize_guest && !args.file_drop && !args.playback);
        for flag in ["--clipboard", "--resize-guest", "--file-drop"] {
            assert!(Args::try_parse_from(base.into_iter().chain(["--view-only", flag])).is_err());
        }
        assert!(Args::try_parse_from(["scrctl", "spice://example.org"]).is_err());
        assert!(
            Args::try_parse_from(base.into_iter().chain(["--display-channel", "256"])).is_err()
        );
    }
}
