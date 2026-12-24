//! A single opt-in LAN SDR session. Callers own the decoder and UI.
//! Neither connection setup nor the steady-state loop needs a separate executable.
use super::{
    AppleMediaStartup, AppleVideoStream, AuthenticatedVideoPacket,
    app_feedback::{AppFeedback, PERIOD},
    sdr::{Layout, SdrSession},
    viewer_input::{Held, Input, MAX_TEXT, PictureLossPacer},
};
use crate::handshake::MacSessionChoice;
use crate::session::{Event, SessionConfig};
use rfb_proto::apple_display::{DisplayMode, SingleSdrDisplay};
use rfb_proto::apple_media::MediaControl;
use std::net::Ipv4Addr;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, timeout};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub enum Output {
    Ready {
        ssrc: u32,
        payload: u8,
        tiled: bool,
    },
    Video(Vec<u8>),
    Clipboard {
        generation: u32,
        text: Option<String>,
    },
}

pub fn target(host: &str, size: &str) -> Result<(Ipv4Addr, u16, u16)> {
    let addr: Ipv4Addr = host.parse()?;
    if !addr.is_private() {
        return Err("expected private IPv4 address".into());
    }
    match size {
        "720p" => Ok((addr, 1280, 720)),
        "1080p" => Ok((addr, 1920, 1080)),
        "4k" => Ok((addr, 3840, 2160)),
        _ => {
            let (dims, scale) = size.split_once('@').ok_or("missing scale")?;
            let (w, h) = dims.split_once('x').ok_or("missing dimensions")?;
            let factor = match scale {
                "1" | "1d" => 1,
                "2" | "2d" => 2,
                _ => return Err("invalid scale".into()),
            };
            let w = w
                .parse::<u16>()?
                .checked_mul(factor)
                .ok_or("width overflow")?;
            let h = h
                .parse::<u16>()?
                .checked_mul(factor)
                .ok_or("height overflow")?;
            if w.min(h) < 320 * factor
                || w.max(h) > 3840
                || w.min(h) > 2160
                || w % 2 != 0
                || h % 2 != 0
            {
                return Err("unsupported display size".into());
            }
            Ok((addr, w, h))
        }
    }
}

use rfb_io::route::{Datagram, Route};

enum MediaPath {
    Direct(super::AppleMediaSockets),
    Tunnel { audio: Datagram, video: Datagram },
}

async fn bind(
    session: &crate::session::Session,
    route: &Route,
    addr: Ipv4Addr,
    audio_port: u16,
    video_port: u16,
) -> std::result::Result<MediaPath, crate::session::SessionError> {
    if matches!(route, Route::Direct) {
        let sockets = session
            .bind_apple_media_sockets(MediaControl::Notification {
                audio_port,
                video_port,
            })
            .await?;
        Ok(MediaPath::Direct(sockets))
    } else {
        let audio = route.tunnel_udp(addr, audio_port).await?;
        let video = route.tunnel_udp(addr, video_port).await?;
        Ok(MediaPath::Tunnel { audio, video })
    }
}

async fn connect(
    route: &Route,
    addr: Ipv4Addr,
    ((width, height), hidpi, dynamic): ((u16, u16), bool, bool),
    username: String,
    password: String,
) -> Result<SdrSession<MediaPath>> {
    let mut config = SessionConfig::new(addr.to_string(), 5900);
    config.apple_session = true;
    config.username = Some(username);
    config.password = Some(password);
    config.mac_session_choice = Some(MacSessionChoice::Personal);
    let startup = timeout(
        Duration::from_secs(90),
        AppleMediaStartup::connect_encrypted_via(config, route),
    )
    .await??;
    if !startup.supports_virtual_display_media() || !startup.session.has_input_encryption() {
        startup.session.disconnect().await;
        return Err("encrypted display session unavailable".into());
    }
    startup
        .request_virtual_display(&SingleSdrDisplay {
            modes: &[DisplayMode {
                width: width / if hidpi { 2 } else { 1 },
                height: height / if hidpi { 2 } else { 1 },
                hidpi,
            }],
            dynamic_resolution: dynamic,
        })
        .await?;
    let ready = timeout(
        Duration::from_secs(15),
        startup.prepare_with(async |session, a, v| bind(session, route, addr, a, v).await),
    )
    .await?
    .map_err(|e| format!("media startup: {e:?}"))?;
    let tiled = (width, height) == (3840, 2160) && !dynamic;
    let layout = if tiled {
        Layout::FourStrips
    } else {
        Layout::Single
    };
    let configured = timeout(Duration::from_secs(10), ready.negotiate_sdr(layout))
        .await?
        .map_err(|e| format!("configuration: {e:?}"))?;

    Ok(configured)
}

/// Cancellation has priority even during setup, congestion or a stalled control channel.
/// Dropping the one-shot sender also cancels the session.
#[derive(Default, Clone)]
pub struct Traffic {
    pub preference: std::sync::Arc<std::sync::atomic::AtomicU16>,
    pub reported: std::sync::Arc<std::sync::atomic::AtomicU16>,
    pub media: rfb_io::traffic::Traffic,
    pub control: std::sync::Arc<std::sync::OnceLock<rfb_io::traffic::Traffic>>,
}
impl Traffic {
    pub fn totals(&self) -> (u64, u64) {
        let (rx, tx) = self.media.totals();
        let (a, b) = self.control.get().map(|t| t.totals()).unwrap_or_default();
        (rx + a, tx + b)
    }
}
/// The media pump remains the only reader of the RFB connection.
#[derive(Default)]
pub struct Services {
    pub session: std::sync::Arc<std::sync::OnceLock<std::sync::Arc<crate::session::Session>>>,
    pub events: std::sync::OnceLock<mpsc::Sender<Event>>,
}

pub async fn run(
    addr: Ipv4Addr,
    (mut size, hidpi, dynamic): ((u16, u16), bool, bool),
    credentials: (String, String),
    route: Route,
    mut commands: mpsc::Receiver<Input>,
    channel: (mpsc::Sender<Output>, Traffic, std::sync::Arc<Services>),
    mut stop: oneshot::Receiver<()>,
) -> Result<()> {
    let (output, traffic, services) = channel;
    let configured = tokio::select! {
        biased;
        _ = &mut stop => return Ok(()),
        ready = connect(&route,addr,(size,hidpi,dynamic),credentials.0,credentials.1) => ready?,
    };
    let session = configured.connection.session.clone();
    let _ = services.session.set(session.clone());
    let _ = traffic.control.set(session.traffic());
    let mut held = Held::default();
    let pump = async {
        let mut next = configured;
        'media: loop {
            let SdrSession {
                connection: conn,
                video,
                receiver,
                mut feedback,
            } = next;
            let tiled = size == (3840, 2160) && !dynamic;
            let mut control = conn.control;
            let mut received_video = false;
            let mut stall = super::stall::Stall::default();
            let mut motion = super::app_feedback::MotionRecovery::default();
            let mut pacing = PictureLossPacer::new(Instant::now());
            // Hold the tunnel audio binding alongside video until teardown.
            let (_audio, mut stream) = match conn.sockets {
                MediaPath::Tunnel { audio, video } => (
                    Some(audio),
                    AppleVideoStream::tunneled(video, receiver, tiled)?,
                ),
                MediaPath::Direct(sockets) => (
                    None,
                    if tiled {
                        AppleVideoStream::udp_tiles(sockets.video, receiver, 4)?
                    } else {
                        AppleVideoStream::new(sockets.video, receiver, Duration::from_millis(12))
                    },
                ),
            };
            stream.traffic = traffic.media.clone();
            stream.reports = Some(super::reports::Reports::new(video.remote_ssrc));
            let interval = Duration::from_secs(1);
            let start = Instant::now();
            let mut report_due = start + interval;
            let mut rate_due = start + PERIOD;
            let mut desktop = size;
            let mut app = AppFeedback::new(start, size);
            output
                .send(Output::Ready {
                    ssrc: video.remote_ssrc,
                    payload: video.payload_type,
                    tiled,
                })
                .await
                .map_err(|_| "closed")?;
            let (width, height) = loop {
                if stall.restart(Instant::now(), held.idle()) {
                    break size;
                }
                if motion.settle_at.is_some_and(|t| Instant::now() >= t) {
                    motion.requested(Instant::now());
                    pacing.request();
                }
                if pacing.take_due(Instant::now()) {
                    motion.requested(Instant::now());
                    let packet = feedback.picture_loss().ok_or("feedback exhausted")?;
                    timeout(Duration::from_millis(250), stream.send_feedback(&packet)).await??;
                }
                if Instant::now() >= report_due {
                    let now = Instant::now();
                    report_due = now + interval;
                    let reports = stream.reports.as_mut().unwrap();
                    let (expected, received) = reports.interval();
                    app.update_loss(expected, received);
                    let blocks = reports.blocks(now);
                    if !blocks.is_empty() {
                        let packet = feedback
                            .receiver_report(&blocks)
                            .ok_or("feedback exhausted")?;
                        // Optional telemetry must not disconnect or block video on congestion.
                        let _ =
                            timeout(Duration::from_millis(10), stream.send_control(&packet)).await;
                    }
                }
                if Instant::now() >= rate_due {
                    let now = Instant::now();
                    rate_due = now + PERIOD;
                    use std::sync::atomic::Ordering;
                    let estimate = app.apply_preference(traffic.preference.load(Ordering::Relaxed));
                    if let Some(echo) = stream.reports.as_mut().unwrap().take_echo()
                        && let Some(packet) = app.rate(now, echo, &mut feedback)
                        && matches!(
                            timeout(Duration::from_millis(2), stream.send_control(&packet)).await,
                            Ok(Ok(_))
                        )
                    {
                        traffic.reported.store(estimate, Ordering::Relaxed);
                    }
                }
                let message = tokio::select! {
                    _ = tokio::time::sleep_until(rate_due), if stream.reports.as_ref().unwrap().has_echo() => continue,
                    _ = tokio::time::sleep_until(stall.deadline.unwrap_or(report_due)), if stall.deadline.is_some() => continue,
                    _ = tokio::time::sleep_until(motion.settle_at.unwrap_or(report_due)), if motion.settle_at.is_some() => continue,
                    _ = tokio::time::sleep_until(report_due) => continue,
                    _ = tokio::time::sleep_until(pacing.next), if pacing.pending => continue,
                    packet=stream.recv()=>match packet? {
                        AuthenticatedVideoPacket::Rtp(bytes)=> {
                            received_video = true;
                            stall.video();
                            if !tiled && motion.packet(bytes, Instant::now()) {
                                pacing.request();
                            }
                            Output::Video(bytes.to_vec())
                        },
                        AuthenticatedVideoPacket::Rtcp(_)=>continue,
                    },
                    input=commands.recv()=> {
                        match input {
                            None=>break 'media Ok(()),
                            Some(Input::Desktop(w,h))=>{
                                if !tiled && desktop != (w,h) {
                                    desktop = (w,h);
                                    app = AppFeedback::new(start, desktop);
                                }
                            }
                            Some(Input::Refresh)=>{ if stall.probe(Instant::now()){ pacing.request(); } }
                            Some(Input::PictureLoss)=>pacing.request(),
                            Some(Input::DecodedStrip(order)) => {
                                if tiled && let Some(packet) = app.acknowledge(order,&mut feedback) {
                                    let _ = timeout(Duration::from_millis(2), stream.send_control(&packet)).await;
                                }
                            }
                            Some(change @ (Input::Orientation(_) | Input::Resize(_, _))) => {
                                let factor=if hidpi {2} else {1};
                                let (width,height)=match change {
                                    Input::Orientation(portrait) if portrait != (size.0<size.1) => (size.1,size.0),
                                    Input::Resize(w,h) if w.min(h)>=320*factor => (w,h),
                                    _=>size,
                                };
                                if dynamic && size!=(width,height) {
                                    break (width,height);
                                }
                            }
                            Some(Input::Pointer{x,y,..}) if x>=desktop.0 || y>=desktop.1=>(),
                            Some(event)=>{
                                if let Input::Pointer{buttons:0,x,y,dx:0,dy:0} = &event
                                    && received_video && held.idle() && stall.moved(Instant::now(),(*x,*y)) {
                                    pacing.request();
                                }
                                let refresh = match &event {
                                    Input::Pointer{buttons,x,y,..} if !tiled =>
                                        motion.pointer((*buttons != 0).then_some((*x,*y)),Instant::now()),
                                    Input::Release if !tiled => motion.pointer(None,Instant::now()),
                                    _ => false,
                                };
                                held.send(&session,event).await?;
                                if refresh { pacing.request(); }
                            }
                        }
                        continue;
                    }
                    body=control.recv()=> {
                        let body=body?;
                        if let Some(MediaControl::Error { .. }) = MediaControl::parse(&body) {
                            break 'media Ok(());
                        }
                        continue;
                    }
                    event=session.next_event()=>match event {
                        None | Some(Event::Disconnected{..}) => break 'media Ok(()),
                        Some(Event::Clipboard{text}) if held.sharing!=0 && !text.is_empty() && text.len()<=MAX_TEXT && !text.contains('\0') =>
                            Output::Clipboard{generation:held.sharing,text:Some(text)},
                        Some(Event::ClipboardRequest) if held.sharing!=0 =>
                            Output::Clipboard{generation:held.sharing,text:None},
                        Some(event @ (Event::UploadRequest{..} | Event::DragOutInfo{..} |
                            Event::FileTransfer{..} | Event::DownloadProgress{..} |
                            Event::DownloadComplete{..} | Event::Clipboard{..} | Event::ClipboardRequest)) => {
                            if let Some(tx) = services.events.get() && tx.send(event).await.is_err() { break 'media Ok(()); }
                            continue;
                        }
                        _=>continue,
                    }
                };
                if output.send(message).await.is_err() {
                    break 'media Ok(());
                }
            };
            let factor = if hidpi { 2 } else { 1 };
            session
                .resize_hp(
                    DisplayMode {
                        width: width / factor,
                        height: height / factor,
                        hidpi,
                    },
                    dynamic,
                )
                .await?;
            size = (width, height);
            // The old UDP endpoints are retired as soon as the Mac
            // starts reconfiguring. Do not send PLI or read a stale
            // socket while waiting for its replacement.
            drop(stream);
            drop(_audio);
            let startup = AppleMediaStartup {
                session: session.clone(),
                inbox: control,
                on_event: None,
            };
            next = timeout(Duration::from_secs(15), async {
                startup
                    .prepare_with(async |session, a, v| bind(session, &route, addr, a, v).await)
                    .await?
                    .negotiate_sdr(if tiled {
                        Layout::FourStrips
                    } else {
                        Layout::Single
                    })
                    .await
            })
            .await?
            .map_err(|e| format!("resize: {e:?}"))?;
        }
    };
    let result = tokio::select! {biased; _=&mut stop=>Ok(()),result=pump=>result};
    let _ = timeout(Duration::from_millis(500), held.release(&session)).await;
    session.disconnect().await;
    result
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

#[test]
fn custom_display_limits_and_orientation() {
    let size = |s| target("10.0.0.1", s).map(|(_, w, h)| (w, h));
    assert_eq!(size("1008x2160@1d").unwrap(), (1008, 2160));
    assert_eq!(size("504x1080@2d").unwrap(), (1008, 2160));
    assert_eq!(size("1920x1080@2").unwrap(), (3840, 2160));
    for s in [
        "320x0@1",
        "1920x1081@2",
        "3840x2160@2",
        "65535x999@2",
        "320x641@1",
        "fit",
        "720x480@0",
    ] {
        assert!(size(s).is_err());
    }
    use super::viewer_input::parse_record;
    assert_eq!(
        parse_record(&[8, 1, 0, 0, 0, 0, 0, 0], (320, 640)),
        Some(Input::Orientation(true))
    );
    assert_eq!(
        parse_record(&[9, 0, 5, 0, 3, 0, 0, 0], (2160, 2160)),
        Some(Input::Resize(1280, 768))
    );
    assert_eq!(parse_record(&[9, 0, 8, 0, 8, 0, 0, 0], (2160, 2160)), None);
    assert_eq!(parse_record(&[8, 2, 0, 0, 0, 0, 0, 0], (320, 640)), None);
}
