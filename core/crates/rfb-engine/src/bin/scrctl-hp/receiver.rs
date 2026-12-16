//! Shared packet framing, input handling and feedback for the GUI and the development probe.
use super::{Result, input};
use rfb_engine::apple_media::{
    AppleMediaSockets, AppleVideoReceiver, AppleVideoStream, AuthenticatedVideoPacket,
    sdr::SdrSession,
};
use rfb_engine::session::Event;
use rfb_proto::apple_media::MediaControl;
use std::io::{Read, Write};
use std::time::Duration;
use tokio::time::{Instant, timeout};
use zeroize::Zeroizing;

pub fn write_blob(sink: &mut impl Write, bytes: &[u8]) -> Result<()> {
    sink.write_all(&u16::try_from(bytes.len())?.to_be_bytes())?;
    sink.write_all(bytes)?;
    Ok(())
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

// Only the bundled Mac launcher writes this private pipe. Never accept
// secrets from flags, environment variables, files or terminal prompts.
pub fn read_account(reader: &mut impl Read) -> Result<(String, String)> {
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

pub type VideoPath = (
    AppleVideoStream,
    Option<Box<dyn tokio::io::AsyncWrite + Send + Unpin>>,
);

pub fn datagrams(
    sockets: AppleMediaSockets,
    receiver: AppleVideoReceiver,
    tiled: bool,
) -> Result<VideoPath> {
    let stream = if tiled {
        AppleVideoStream::udp_tiles(sockets.video, receiver, 4)?
    } else {
        AppleVideoStream::new(sockets.video, receiver, Duration::from_millis(12))
    };
    Ok((stream, None))
}

pub async fn forward<S>(
    configured: SdrSession<S>,
    tiled: bool,
    playback: bool,
    interactive: Option<(u16, u16)>,
    mut decoder: Option<&mut std::process::Child>,
    open: impl FnOnce(S, AppleVideoReceiver, bool) -> Result<VideoPath>,
) -> Result<()> {
    let canvas = decoder.is_none();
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
        Box::new(decoder.stdin.take().ok_or("decoder input")?)
    } else {
        Box::new(std::io::stdout().lock())
    };
    output.write_all(&meta)?;
    output.flush()?;
    let (mut stream, mut feedback_pipe) = open(conn.sockets, receiver, tiled)?;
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
            .and_then(|d| d.stdout.take())
            .map(|source| input::listen(source, None))
    } else {
        None
    };
    loop {
        if (limited && Instant::now() >= deadline)
            || decoder
                .as_mut()
                .is_some_and(|d| matches!(d.try_wait(), Ok(Some(_))))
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
    let Some(decoder) = decoder else {
        return Ok(());
    };
    let status = decoder.wait()?;
    eprintln!("authenticated video RTP={rtp} RTCP={rtcp} decoder={status}");
    if !status.success() {
        return Err("no verified full frame".into());
    }
    if playback && stopped_early {
        return Err("media stopped before playback deadline".into());
    }
    Ok(())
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
