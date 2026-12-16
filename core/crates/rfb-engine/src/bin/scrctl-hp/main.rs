//! Private, single-session macOS app helper. Only direct encrypted SDR
//! sessions are supported. No external negotiator, remote commands or relay.
mod input;
mod receiver;

use rfb_engine::apple_media::{AppleMediaStartup, sdr::Layout};
use rfb_engine::handshake::MacSessionChoice;
use rfb_engine::session::SessionConfig;
use rfb_proto::apple_display::{DisplayMode, SingleSdrDisplay};
use std::io::IsTerminal;
use std::net::Ipv4Addr;
use std::time::Duration;
use tokio::time::timeout;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn target(host: &str, size: &str) -> Result<(Ipv4Addr, u16, u16)> {
    let addr: Ipv4Addr = host.parse()?;
    if !addr.is_private() {
        return Err("expected private IPv4 address".into());
    }
    match size {
        "720p" => Ok((addr, 1280, 720)),
        "1080p" => Ok((addr, 1920, 1080)),
        "4k" => Ok((addr, 3840, 2160)),
        _ => Err("unsupported display size".into()),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [host, size] = args.as_slice() else {
        return Err("expected host and size".into());
    };
    let (addr, width, height) = target(host, size)?;
    if std::io::stdin().is_terminal() || std::io::stdout().is_terminal() {
        return Err("requires GUI pipes".into());
    }
    let (username, password) = receiver::read_account(&mut std::io::stdin().lock())?;
    let mut config = SessionConfig::new(addr.to_string(), 5900);
    config.apple_session = true;
    config.username = Some(username);
    config.password = Some(password);
    config.mac_session_choice = Some(MacSessionChoice::Personal);
    let startup = timeout(
        Duration::from_secs(90),
        AppleMediaStartup::connect_encrypted(config),
    )
    .await??;
    if !startup.supports_virtual_display_media() || !startup.session.has_input_encryption() {
        startup.session.disconnect().await;
        return Err("encrypted display session unavailable".into());
    }
    startup
        .request_virtual_display(&SingleSdrDisplay {
            modes: &[DisplayMode {
                width,
                height,
                hidpi: false,
            }],
            dynamic_resolution: false,
        })
        .await?;
    let ready = timeout(Duration::from_secs(15), startup.prepare())
        .await?
        .map_err(|e| format!("media startup: {e:?}"))?;
    let tiled = width == 3840;
    let layout = if tiled {
        Layout::FourStrips
    } else {
        Layout::Single
    };
    let configured = timeout(Duration::from_secs(10), ready.negotiate_sdr(layout))
        .await?
        .map_err(|e| format!("configuration: {e:?}"))?;
    receiver::forward(
        configured,
        tiled,
        true,
        Some((width, height)),
        None,
        receiver::datagrams,
    )
    .await
}

#[test]
fn accepts_only_gui_lan_targets_and_supported_modes() {
    for host in ["127.0.0.1", "203.0.113.1", "name.local", "user@10.0.0.1"] {
        assert!(target(host, "4k").is_err());
    }
    for size in ["4k-udp", "--ssh-playback", "local", ""] {
        assert!(target("10.0.0.1", size).is_err());
    }
    for (size, width, height) in [
        ("720p", 1280, 720),
        ("1080p", 1920, 1080),
        ("4k", 3840, 2160),
    ] {
        assert_eq!(
            target("10.0.0.1", size).unwrap(),
            (Ipv4Addr::new(10, 0, 0, 1), width, height)
        );
    }
}
