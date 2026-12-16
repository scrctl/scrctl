//! Guest or account-authorized macOS development probe. No framebuffer or key logging.
//! By default it stops at the port notification. The media
//! configuration contains fresh SRTP secrets. Only send it over loopback,
//! verified SSH, or an explicitly selected encrypted LAN account session.
#[path = "../src/bin/scrctl-hp/input.rs"]
mod input;
#[path = "../src/bin/scrctl-hp/receiver.rs"]
mod receiver;
use receiver::read_account;
#[cfg(not(feature = "portable-media"))]
use receiver::write_blob;
#[cfg(unix)]
#[path = "apple_media_probe/lan.rs"]
mod lan;
#[cfg(unix)]
use rfb_engine::apple_media::AppleVideoStream;
use rfb_engine::apple_media::sdr::Layout;
#[cfg(not(feature = "portable-media"))]
use rfb_engine::apple_media::sdr::SdrSession;
use rfb_engine::apple_media::{AppleMediaReady, AppleMediaStartup};
use rfb_engine::handshake::MacSessionChoice;
use rfb_engine::session::{Event, SessionConfig};
use rfb_proto::apple_display::{DisplayMode, SingleSdrDisplay};
use rfb_proto::apple_media::MediaControl;
#[cfg(not(feature = "portable-media"))]
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tokio::time::timeout;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[cfg(not(feature = "portable-media"))]
fn read_blob(source: &mut impl Read) -> Result<Vec<u8>> {
    let mut length = [0; 2];
    source.read_exact(&mut length)?;
    let size = u16::from_be_bytes(length);
    if size == 0 {
        return Err("empty offer".into());
    }
    let mut data = vec![0; size as usize];
    source.read_exact(&mut data)?;
    Ok(data)
}
struct Helper(Child);
impl Helper {
    fn start(name: &str, args: &[&str]) -> Result<Self> {
        let path = std::env::current_exe()?.with_file_name(name);
        Ok(Self(
            Command::new(path)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?,
        ))
    }
}
impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

enum PathMedia {
    Datagram(rfb_engine::apple_media::AppleMediaSockets),
    #[cfg(unix)]
    Reliable(tokio::net::UnixStream),
}

struct Viewer<'a> {
    playback: bool,
    canvas: bool,
    size: &'a str,
    interactive: Option<(u16, u16)>,
}

#[cfg(not(feature = "portable-media"))]
async fn reference_sdr(
    ready: AppleMediaReady<PathMedia>,
    tiled: bool,
) -> Result<SdrSession<PathMedia>> {
    use rfb_engine::apple_media::sdr::VideoParameters;
    let mut helper = Helper::start("negotiate", &[if tiled { "--tiles" } else { "--pipe" }])?;
    let source = helper.0.stdout.as_mut().ok_or("negotiator output")?;
    let audio = read_blob(source)?;
    let video = read_blob(source)?;
    let configured = ready
        .configure_sdr(&audio, &video, |answer| {
            let mut sink = helper.0.stdin.take()?;
            write_blob(&mut sink, &answer.audio).ok()?;
            write_blob(&mut sink, &answer.video).ok()?;
            drop(sink);
            let mut meta = [0; 5];
            let mut sender = [0; 4];
            let mut reply = helper.0.stdout.take()?;
            reply.read_exact(&mut meta).ok()?;
            reply.read_exact(&mut sender).ok()?;
            if !helper.0.wait().ok()?.success() || (meta[4] & 128 != 0) != tiled {
                return None;
            }
            Some(VideoParameters {
                remote_ssrc: u32::from_be_bytes(meta[..4].try_into().ok()?),
                local_ssrc: u32::from_be_bytes(sender),
                payload_type: meta[4] & 127,
                layout: if tiled {
                    Layout::FourStrips
                } else {
                    Layout::Single
                },
            })
        })
        .await;
    configured.map_err(|e| format!("configuration: {e:?}").into())
}

async fn exchange(
    ready: AppleMediaReady<PathMedia>,
    tiled: bool,
    viewer: Viewer<'_>,
) -> Result<()> {
    let Viewer {
        playback,
        canvas,
        size,
        interactive,
    } = viewer;
    let args: &[&str] = if playback { &["--playback", size] } else { &[] };
    let mut decoder = if canvas {
        None
    } else {
        Some(Helper::start("first-frame", args)?)
    };
    #[cfg(feature = "portable-media")]
    let configured = timeout(
        Duration::from_secs(10),
        ready.negotiate_sdr(if tiled {
            Layout::FourStrips
        } else {
            Layout::Single
        }),
    )
    .await?
    .map_err(|e| format!("configuration: {e:?}"))?;
    #[cfg(not(feature = "portable-media"))]
    let configured = timeout(Duration::from_secs(10), reference_sdr(ready, tiled)).await??;

    receiver::forward(
        configured,
        tiled,
        playback,
        interactive,
        decoder.as_mut().map(|d| &mut d.0),
        |path, receiver, tiled| match path {
            PathMedia::Datagram(sockets) => receiver::datagrams(sockets, receiver, tiled),
            #[cfg(unix)]
            PathMedia::Reliable(pipe) => {
                let (read, write) = pipe.into_split();
                let stream = if tiled {
                    AppleVideoStream::framed_tiles(read, receiver, 4)?
                } else {
                    AppleVideoStream::framed(read, receiver, Duration::from_millis(12))
                };
                Ok((stream, Some(Box::new(write))))
            }
        },
    )
    .await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    GuestNotification,
    GuestMedia,
    AccountCheck,
    AccountMedia,
    AccountPlayback,
}

fn mode(host: &str, option: Option<&str>) -> Result<Mode> {
    match (host, option) {
        (_, None) => Ok(Mode::GuestNotification),
        ("127.0.0.1", Some("--local-media")) => Ok(Mode::GuestMedia),
        ("127.0.0.1", Some("--account-check")) => Ok(Mode::AccountCheck),
        ("127.0.0.1", Some("--account-media")) => Ok(Mode::AccountMedia),
        ("127.0.0.1", Some("--account-playback")) => Ok(Mode::AccountPlayback),
        _ => Err("account and media checks require literal IPv4 loopback".into()),
    }
}

async fn check_login<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    mut stream: T,
    username: String,
    password: String,
) -> Result<()> {
    use rfb_engine::handshake::{self, ClientConfig};
    use zeroize::Zeroize;
    let mut config = ClientConfig {
        username: Some(username),
        password: Some(password),
        apple_session: true,
        mac_session_choice: Some(MacSessionChoice::Personal),
        ..Default::default()
    };
    // End at ServerInit. No pixel request, media configuration or input.
    let outcome = timeout(Duration::from_secs(15), async {
        let result = handshake::perform(&mut stream, &config).await?;
        if result.input_key.is_none() {
            return Err("account authentication unavailable".into());
        }
        Ok::<_, Box<dyn std::error::Error>>(())
    })
    .await;
    config.password.zeroize();
    outcome??;
    eprintln!("Apple account login verified; connection closed");
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let host = std::env::args()
        .nth(1)
        .ok_or("usage: apple_media_probe <host> [--local-media]")?;
    let option = std::env::args().nth(2);
    let native = option.as_deref() == Some("--lan-account-interactive");
    let interactive = native || option.as_deref() == Some("--ssh-account-interactive");
    let canvas = interactive
        || matches!(
            option.as_deref(),
            Some("--ssh-canvas" | "--ssh-account-canvas")
        );
    let personal = interactive
        || matches!(
            option.as_deref(),
            Some("--ssh-account-check" | "--ssh-account-playback" | "--ssh-account-canvas")
        );
    let remote = personal || canvas || option.as_deref() == Some("--ssh-playback");
    if native
        && (!host.parse::<std::net::Ipv4Addr>()?.is_private() || std::env::args().nth(4).is_some())
    {
        return Err("expected one trusted LAN address and display size".into());
    }
    let size = std::env::args().nth(3).unwrap_or_else(|| "720p".into());
    #[cfg(unix)]
    let direct_udp = size.ends_with("-udp");
    let size = size.strip_suffix("-udp").unwrap_or(&size).to_owned();
    let (width, height) = match size.as_str() {
        "720p" => (1280, 720),
        "1080p" => (1920, 1080),
        "4k" => (3840, 2160),
        _ => return Err("unknown display size".into()),
    };
    if remote && size == "4k" && std::env::args().nth(3).is_some_and(|x| x.ends_with("-udp")) {
        return Err("tiled playback requires the ordered transport".into());
    }
    if std::env::args().nth(if remote { 5 } else { 3 }).is_some() {
        return Err("unexpected argument".into());
    }
    #[cfg(unix)]
    let mut tunnel = if remote && !native {
        Some(lan::Lan::new(&host, std::env::args().nth(4).as_deref())?)
    } else {
        None
    };
    #[cfg(not(unix))]
    if remote {
        return Err("OpenSSH viewer requires macOS".into());
    }
    if canvas && std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        return Err("canvas requires an output pipe".into());
    }
    let mode = if personal {
        if option.as_deref() == Some("--ssh-account-check") {
            Mode::AccountCheck
        } else {
            Mode::AccountPlayback
        }
    } else if remote {
        Mode::GuestMedia
    } else {
        mode(&host, option.as_deref())?
    };
    let mut config = SessionConfig::new(host, 5900);
    config.apple_session = true;
    if matches!(
        mode,
        Mode::AccountCheck | Mode::AccountMedia | Mode::AccountPlayback
    ) {
        use std::io::IsTerminal;
        if std::io::stdin().is_terminal() {
            return Err("use the macOS account launcher".into());
        }
        let (username, password) = read_account(&mut std::io::stdin().lock())?;
        if mode == Mode::AccountCheck {
            #[cfg(unix)]
            if let Some(tunnel) = &mut tunnel {
                return check_login(tunnel.control()?, username, password).await;
            }
            let socket = timeout(
                Duration::from_secs(8),
                tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, 5900)),
            )
            .await??;
            return check_login(socket, username, password).await;
        }
        config.username = Some(username);
        config.password = Some(password);
        config.mac_session_choice = Some(MacSessionChoice::Personal);
    } else {
        config.mac_session_choice = Some(MacSessionChoice::Guest);
        eprintln!("requesting Apple screen sharing permission");
    }
    let startup = timeout(Duration::from_secs(90), async {
        #[cfg(unix)]
        if let Some(tunnel) = &mut tunnel {
            return AppleMediaStartup::over_stream(tunnel.control()?, config).await;
        }
        if native {
            return AppleMediaStartup::connect_encrypted(config).await;
        }
        AppleMediaStartup::connect(config).await
    })
    .await??;
    eprintln!(
        "connected: size={:?}, display+media={}",
        startup.session.size(),
        startup.supports_virtual_display_media()
    );
    if !startup.supports_virtual_display_media() {
        startup.session.disconnect().await;
        return Err("server did not advertise the two required commands".into());
    }
    if interactive && !startup.session.has_input_encryption() {
        startup.session.disconnect().await;
        return Err("Apple input encryption unavailable".into());
    }
    let display = SingleSdrDisplay {
        modes: &[DisplayMode {
            width,
            height,
            hidpi: false,
        }],
        dynamic_resolution: false,
    };
    startup.request_virtual_display(&display).await?;
    eprintln!("queued single-display SDR request");
    let startup = startup.with_event_handler(|event| match event {
        Event::Resized { width, height } => eprintln!("resize {width}x{height}"),
        Event::Disconnected { kind, .. } => eprintln!("disconnect {kind:?}"),
        _ => {}
    });
    let result = timeout(Duration::from_secs(15), async {
        startup
            .prepare_with(async |session, a, v| {
                #[cfg(unix)]
                if let Some(tunnel) = &mut tunnel {
                    return Ok(tunnel.media(a, v, direct_udp).await?);
                }
                Ok(PathMedia::Datagram(
                    session
                        .bind_apple_media_sockets(MediaControl::Notification {
                            audio_port: a,
                            video_port: v,
                        })
                        .await?,
                ))
            })
            .await
    })
    .await;
    let ready = result?.map_err(|e| format!("media startup: {e:?}"))?;
    eprintln!("server media notification received; both sockets bound");
    if mode == Mode::GuestNotification {
        return Ok(());
    }
    let tiled = remote && size == "4k";
    exchange(
        ready,
        tiled,
        Viewer {
            playback: remote || mode == Mode::AccountPlayback,
            canvas,
            size: if remote { &size } else { "local" },
            interactive: interactive.then_some((width, height)),
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn account_paths_are_explicit_and_loopback_only() {
        for host in ["localhost", "192.0.2.1", "::1"] {
            for option in [
                "--account-check",
                "--account-media",
                "--account-playback",
                "--local-media",
            ] {
                assert!(mode(host, Some(option)).is_err());
            }
        }
        assert_eq!(
            mode("127.0.0.1", Some("--account-playback")).unwrap(),
            Mode::AccountPlayback
        );
        assert_eq!(mode("127.0.0.1", None).unwrap(), Mode::GuestNotification);
        assert_eq!(
            mode("127.0.0.1", Some("--local-media")).unwrap(),
            Mode::GuestMedia
        );
        assert_eq!(
            mode("127.0.0.1", Some("--account-check")).unwrap(),
            Mode::AccountCheck
        );
        assert_eq!(
            mode("127.0.0.1", Some("--account-media")).unwrap(),
            Mode::AccountMedia
        );
    }
}
