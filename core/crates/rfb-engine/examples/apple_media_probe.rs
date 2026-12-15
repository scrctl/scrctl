//! Verify command support and the initial media notification without saving frames.
use rfb_engine::apple_media::{
    AppleMediaReady, AppleMediaStartup, AppleVideoReceiver, AppleVideoStream,
    AuthenticatedVideoPacket,
};
use rfb_engine::handshake::MacSessionChoice;
use rfb_engine::session::{Event, SessionConfig};
use rfb_proto::apple_display::{DisplayMode, SingleSdrDisplay};
use rfb_proto::apple_media::{KEY_RECORD_LEN, MediaControl, MediaOffer, SingleVideoConfiguration};
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tokio::time::{Instant, timeout, timeout_at};
use zeroize::Zeroizing;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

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

async fn exchange(
    ready: AppleMediaReady,
    mut helper: Helper,
    audio: &[u8],
    video: &[u8],
) -> Result<()> {
    let mut decoder = Helper::start("first-frame", &[])?;
    let mut random = std::fs::File::open("/dev/urandom")?;
    let mut keys = Zeroizing::new([[[0u8; KEY_RECORD_LEN]; 2]; 2]);
    random.read_exact(keys.as_flattened_mut().as_flattened_mut())?;
    let mut id = [0; 16];
    random.read_exact(&mut id)?;
    id[6] = (id[6] & 15) | 0x40;
    id[8] = (id[8] & 63) | 0x80;
    let offer = SingleVideoConfiguration {
        session_id: id,
        flags: 1,
        audio: MediaOffer {
            key_records: &keys[0],
            parameters: audio,
        },
        video: MediaOffer {
            key_records: &keys[1],
            parameters: video,
        },
    };
    let conn = timeout(Duration::from_secs(10), ready.configure(&offer))
        .await?
        .map_err(|e| format!("configuration: {e:?}"))?;
    let start = Instant::now();
    eprintln!(
        "media answer flags={} audio={} video={}",
        conn.answer.flags,
        conn.answer.audio.len(),
        conn.answer.video.len()
    );
    let mut sink = helper.0.stdin.take().ok_or("negotiator input")?;
    write_blob(&mut sink, &conn.answer.audio)?;
    write_blob(&mut sink, &conn.answer.video)?;
    drop(sink);
    let mut meta = [0; 5];
    helper
        .0
        .stdout
        .take()
        .ok_or("negotiator output")?
        .read_exact(&mut meta)?;
    if !helper.0.wait()?.success() {
        return Err("negotiator failed".into());
    }
    let ssrc = u32::from_be_bytes(meta[..4].try_into()?);
    let pt = meta[4];

    let mut output = decoder.0.stdin.take().ok_or("decoder input")?;
    output.write_all(&meta)?;
    // The second record is server-to-viewer on the tested 27.0 host.
    // Only forward authenticated media from the negotiated video source.
    let record = &keys[1][1];
    let receiver =
        AppleVideoReceiver::new(ssrc, pt, record[..32].try_into()?, record[32..].try_into()?)
            .ok_or("unsupported RTP configuration")?;
    drop(keys);
    let mut stream = AppleVideoStream::new(conn.sockets.video, receiver, Duration::from_millis(12));
    let deadline = start + Duration::from_secs(10);
    let mut rtp = 0;
    let mut rtcp = 0;
    let mut control = conn.control;
    let mut control_open = true;
    loop {
        if decoder.0.try_wait()?.is_some() || Instant::now() >= deadline {
            break;
        }
        tokio::select! {
            result = timeout_at(deadline, stream.recv()) => match result {
                Ok(Ok(AuthenticatedVideoPacket::Rtp(payload))) => {
                    rtp += 1;
                    if let Err(error) = write_blob(&mut output, payload) {
                        if error.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe) { break; }
                        return Err(error);
                    }
                }
                Ok(Ok(AuthenticatedVideoPacket::Rtcp(_))) => rtcp += 1,
                Ok(Err(error)) => return Err(error.into()),
                Err(_) => break,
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
                if matches!(event, None | Some(Event::Disconnected { .. })) { break; }
            }
        }
    }
    drop(output);
    conn.session.disconnect().await;
    let status = decoder.0.wait()?;
    eprintln!("authenticated video RTP={rtp} RTCP={rtcp} decoder={status}");
    if !status.success() {
        return Err("no verified full frame".into());
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let host = std::env::args()
        .nth(1)
        .ok_or("usage: apple_media_probe <host> [--local-media]")?;
    let local = match std::env::args().nth(2).as_deref() {
        Some("--local-media") if host == "127.0.0.1" => true,
        None => false,
        _ => return Err("media configuration requires literal IPv4 loopback".into()),
    };
    if std::env::args().nth(3).is_some() {
        return Err("unexpected argument".into());
    }
    let mut config = SessionConfig::new(host, 5900);
    config.apple_session = true;
    config.mac_session_choice = Some(MacSessionChoice::Guest);
    eprintln!("requesting Apple screen sharing permission");
    let startup = timeout(Duration::from_secs(90), AppleMediaStartup::connect(config)).await??;
    eprintln!(
        "connected: size={:?}, display+media={}",
        startup.session.size(),
        startup.supports_virtual_display_media()
    );
    if !startup.supports_virtual_display_media() {
        startup.session.disconnect().await;
        return Err("server did not advertise the two required commands".into());
    }
    let display = SingleSdrDisplay {
        modes: &[DisplayMode {
            width: 1280,
            height: 720,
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
    let result = timeout(Duration::from_secs(15), startup.prepare()).await;
    let ready = result?.map_err(|e| format!("media startup: {e:?}"))?;
    eprintln!("server media notification received; both sockets bound");
    if !local {
        return Ok(());
    }
    let mut helper = Helper::start("negotiate", &["--pipe"])?;
    let source = helper.0.stdout.as_mut().ok_or("negotiator output")?;
    let audio = read_blob(source)?;
    let video = read_blob(source)?;
    eprintln!(
        "sending AVConference offers audio={} video={}",
        audio.len(),
        video.len()
    );
    exchange(ready, helper, &audio, &video).await
}
