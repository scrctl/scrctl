//! Guest or account-authorized macOS development probe. No framebuffer or key logging.
//! By default it stops at the port notification. The media
//! configuration contains fresh SRTP secrets. Only send it over loopback,
//! verified SSH, or an explicitly selected encrypted LAN account session.
#[path = "apple_media_probe/input.rs"]
mod input;
#[cfg(unix)]
#[path = "apple_media_probe/lan.rs"]
mod lan;
use rfb_engine::apple_media::sdr::{Layout, SdrSession};
use rfb_engine::apple_media::{
    AppleMediaReady, AppleMediaStartup, AppleVideoStream, AuthenticatedVideoPacket,
};
use rfb_engine::handshake::MacSessionChoice;
use rfb_engine::session::{Event, SessionConfig};
use rfb_proto::apple_display::{DisplayMode, SingleSdrDisplay};
use rfb_proto::apple_media::MediaControl;
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tokio::time::{Instant, timeout};
use zeroize::Zeroizing;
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
fn write_blob(sink: &mut impl Write, bytes: &[u8]) -> Result<()> {
    sink.write_all(&u16::try_from(bytes.len())?.to_be_bytes())?;
    sink.write_all(bytes)?;
    Ok(())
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

/// One pending PLI across a burst. A second loss after a successful
/// refresh may still be inside the previous 250 ms pacing interval.
struct PictureLossPacer {
    next: Instant,
    pending: bool,
}

impl PictureLossPacer {
    fn new(now: Instant) -> Self {
        Self {
            next: now,
            pending: false,
        }
    }

    fn request(&mut self) {
        self.pending = true;
    }

    fn take_due(&mut self, now: Instant) -> bool {
        if !self.pending || now < self.next {
            return false;
        }
        self.pending = false;
        self.next = now + Duration::from_millis(250);
        true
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

// A zero RTP length introduces a clipboard event on the private pipe.
// Older viewers never enable clipboard sharing and only receive RTP.
fn clipboard_event(out: &mut impl Write, generation: u32, text: &str) -> std::io::Result<()> {
    if generation == 0 || text.len() > input::MAX_TEXT || text.contains(char::from(0)) {
        return Ok(());
    }
    out.write_all(&[0, 0])?;
    out.write_all(&generation.to_be_bytes())?;
    out.write_all(&(text.len() as u16).to_be_bytes())?;
    out.write_all(text.as_bytes())?;
    out.flush()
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
    let SdrSession {
        connection: conn,
        video,
        receiver,
        mut feedback,
    } = configured;
    let start = Instant::now();
    eprintln!(
        "media answer flags={} audio={} video={}",
        conn.answer.flags,
        conn.answer.audio.len(),
        conn.answer.video.len()
    );
    let mut meta = [0; 5];
    meta[..4].copy_from_slice(&video.remote_ssrc.to_be_bytes());
    meta[4] = video.payload_type | if tiled { 128 } else { 0 };
    let mut output: Box<dyn Write> = if let Some(decoder) = &mut decoder {
        Box::new(decoder.0.stdin.take().ok_or("decoder input")?)
    } else {
        Box::new(std::io::stdout().lock())
    };
    output.write_all(&meta)?;
    output.flush()?;
    let wait = Duration::from_millis(12);
    let mut feedback_pipe: Option<Box<dyn tokio::io::AsyncWrite + Send + Unpin>> = None;
    let mut stream = match conn.sockets {
        PathMedia::Datagram(sockets) => {
            if tiled {
                AppleVideoStream::udp_tiles(sockets.video, receiver, 4)?
            } else {
                AppleVideoStream::new(sockets.video, receiver, wait)
            }
        }
        #[cfg(unix)]
        PathMedia::Reliable(pipe) => {
            let (read, write) = pipe.into_split();
            feedback_pipe = Some(Box::new(write));
            if tiled {
                AppleVideoStream::framed_tiles(read, receiver, 4)?
            } else {
                AppleVideoStream::framed(read, receiver, wait)
            }
        }
    };
    // The interactive LAN session owns its lifetime via stdin and RFB.
    // Only the temporary SSH relay and standalone probes have time limits.
    let limited = !canvas || interactive.is_none() || feedback_pipe.is_some();
    let deadline = start
        + Duration::from_secs(if canvas {
            3590
        } else if playback {
            30
        } else {
            10
        });
    let mut rtp = 0u64;
    let mut rtcp = 0u64;
    let mut control = conn.control;
    let mut control_open = true;
    let mut held = input::Held::default();
    let mut pacing = PictureLossPacer::new(Instant::now());
    let mut commands = if canvas {
        Some(input::listen(std::io::stdin(), interactive))
    } else if playback && feedback_pipe.is_some() {
        decoder
            .as_mut()
            .and_then(|d| d.0.stdout.take())
            .map(|source| input::listen(source, None))
    } else {
        None
    };
    loop {
        if (limited && Instant::now() >= deadline)
            || decoder
                .as_mut()
                .is_some_and(|d| matches!(d.0.try_wait(), Ok(Some(_))))
        {
            break;
        }
        if pacing.take_due(Instant::now()) {
            use tokio::io::AsyncWriteExt;
            let packet = feedback.picture_loss().ok_or("exhausted feedback index")?;
            let send = async {
                if let Some(pipe) = feedback_pipe.as_mut() {
                    pipe.write_all(&packet).await
                } else {
                    stream.send_feedback(&packet).await
                }
            };
            if !matches!(timeout(Duration::from_millis(250), send).await, Ok(Ok(()))) {
                break;
            }
            if playback && !canvas {
                eprintln!("playback sent PLI");
            }
        }
        tokio::select! {
            _ = tokio::time::sleep_until(deadline), if limited => break,
            // Wake even when the server has gone idle. Never sleep in
            // the input branch: button releases and video must still flow.
            _ = tokio::time::sleep_until(pacing.next), if pacing.pending => continue,
            result = stream.recv() => match result {
                Ok(AuthenticatedVideoPacket::Rtp(payload)) => {
                    rtp += 1;
                    if let Err(error) = write_blob(&mut output, payload).and_then(|()| Ok(output.flush()?)) {
                        if error.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe) { break; }
                        return Err(error);
                    }
                }
                Ok(AuthenticatedVideoPacket::Rtcp(_)) => rtcp += 1,
                Err(error) => return Err(error.into()),
            },
            command = async {
                match &mut commands {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                let Some(command) = command else {
                    // Older view-only consumers close stdin after setup.
                    if interactive.is_some() { break; }
                    commands = None;
                    continue;
                };
                if command == input::Input::PictureLoss {
                    pacing.request();
                } else if held.send(&conn.session, command).await.is_err() { break; }
            },
            message = control.recv(), if control_open => {
                match message {
                    Ok(body) => {
                        if let Some(MediaControl::Error { error_type, subcode, .. }) = MediaControl::parse(&body) {
                            eprintln!("media error type={error_type} code={subcode}");
                            break;
                        }
                    }
                    Err(_) => control_open = false,
                }
            },
            event = conn.session.next_event() => {
                match event {
                    None | Some(Event::Disconnected { .. }) => break,
                    Some(Event::Clipboard { text }) if !text.is_empty() => {
                        clipboard_event(&mut output, held.sharing, &text)?;
                    }
                    Some(Event::ClipboardRequest) => clipboard_event(&mut output, held.sharing, "")?,
                    _ => {}
                }
            }
        }
    }
    let stopped_early = Instant::now() < deadline;
    drop(output);
    let _ = held.release(&conn.session).await;
    conn.session.disconnect().await;
    let Some(mut decoder) = decoder else {
        return Ok(());
    };
    let status = decoder.0.wait()?;
    eprintln!("authenticated video RTP={rtp} RTCP={rtcp} decoder={status}");
    if !status.success() {
        return Err("no verified full frame".into());
    }
    if playback && stopped_early {
        return Err("media stopped before playback deadline".into());
    }
    Ok(())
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

// Only the bundled Mac launcher writes this private pipe. Never accept
// secrets from flags, environment variables, files or terminal prompts.
fn read_account(reader: &mut impl Read) -> Result<(String, String)> {
    fn field(reader: &mut impl Read) -> Result<String> {
        let mut size = [0; 1];
        reader.read_exact(&mut size)?;
        let size = usize::from(size[0]);
        if !(1..=rfb_proto::apple_auth::MAX_CREDENTIAL_LEN).contains(&size) {
            return Err("invalid field size".into());
        }
        let mut bytes = Zeroizing::new(vec![0; size]);
        reader.read_exact(&mut bytes)?;
        if bytes.contains(&0) {
            return Err("invalid field".into());
        }
        Ok(std::str::from_utf8(&bytes)
            .map_err(|_| "invalid field")?
            .to_owned())
    }
    Ok((field(reader)?, field(reader)?))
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
    fn clipboard_pipe_uses_a_separate_frame_type_and_drops_disabled_updates() {
        let mut wire = Vec::new();
        clipboard_event(&mut wire, 0, "off").unwrap();
        clipboard_event(&mut wire, 1, &"x".repeat(input::MAX_TEXT + 1)).unwrap();
        assert!(wire.is_empty());
        clipboard_event(&mut wire, 12, "中").unwrap();
        assert_eq!(
            wire,
            [&[0, 0, 0, 0, 0, 12, 0, 3][..], "中".as_bytes()].concat()
        );
        wire.clear();
        clipboard_event(&mut wire, 13, "").unwrap();
        assert_eq!(wire, [0, 0, 0, 0, 0, 13, 0, 0]);
    }

    #[test]
    fn second_loss_inside_cooldown_is_coalesced_not_dropped() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut pacing = PictureLossPacer::new(start);
        assert!(!pacing.take_due(start));
        pacing.request();
        assert!(pacing.take_due(start));
        // Reproduce the 4K foreground trace. The first picture recovered
        // at 69 ms and a new loss occurred at 184 ms.
        pacing.request();
        assert!(!pacing.take_due(at(184)));
        pacing.request();
        assert!(!pacing.take_due(at(249)));
        assert!(pacing.take_due(at(250)));
        assert!(!pacing.take_due(at(500)));
        pacing.request();
        assert!(pacing.take_due(at(900)));
        pacing.request();
        assert!(!pacing.take_due(at(901)));
        assert!(pacing.take_due(at(1150)));
    }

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

    #[test]
    fn account_fields_are_bounded_and_never_trimmed() {
        for mut invalid in [
            &[0][..],
            &[1, b'x', 0],
            &[1, b'x', 2, 0],
            &[1, b'x', 1, 0],
            &[64],
            &[1, b'x', 1, 255],
        ] {
            assert!(read_account(&mut invalid).is_err());
        }
        let (name, value) = read_account(&mut &[1, b'x', 3, b' ', b'y', b' '][..]).unwrap();
        assert_eq!(name, "x");
        assert_eq!(value, " y ");
    }
}
