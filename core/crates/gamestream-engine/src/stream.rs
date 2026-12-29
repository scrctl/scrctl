//! A single worker per session owns the control peer and the media socket.
//! No packet crosses the foreign interface until it is verified and assembled.

use crate::{Config, Error, Input, host::LaunchResult, input::Presses, queue::Shared};
use gamestream_audio::{AudioEncryption, AudioPacket, AudioReceiver};
use gamestream_control::{ControlChannel, ControlEvent};
use gamestream_rtsp::{Media, Session as Ports};
use gamestream_video::{VideoCodec, VideoOutput, VideoReceiver};
use socket2::SockRef;
use std::{
    io,
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};
use tokio::{
    net::UdpSocket,
    time::{self, MissedTickBehavior},
};

// Sunshine v2026.914 can send the video stream to the source port of the
// audio ping (and vice versa). Use the same local endpoint for both pings,
// but only accept packets from the exact peers negotiated over RTSP.
struct MediaSocket {
    socket: UdpSocket,
    video: Media,
    audio: Media,
    sequence: u32,
}

#[derive(Debug, PartialEq, Eq)]
enum Stream {
    Video,
    Audio,
}

impl MediaSocket {
    async fn bind(video: Media, audio: Media) -> io::Result<Self> {
        if video.peer.ip() != audio.peer.ip() || video.peer.port() == audio.peer.port() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid media endpoints",
            ));
        }
        let any = if video.peer.is_ipv4() {
            IpAddr::from([0; 4])
        } else {
            IpAddr::from([0; 16])
        };
        let socket = UdpSocket::bind(SocketAddr::new(any, 0)).await?;
        // A keyframe can arrive in a burst. Respect OS limits if smaller.
        let _ = SockRef::from(&socket).set_recv_buffer_size(4 * 1024 * 1024);
        Ok(Self {
            socket,
            video,
            audio,
            sequence: 0,
        })
    }
    async fn ping(&mut self) -> io::Result<()> {
        self.sequence = self.sequence.wrapping_add(1);
        // The host waits for both, even when local playback is muted.
        for media in [&self.video, &self.audio] {
            self.socket
                .send_to(&media.ping(self.sequence), media.peer)
                .await?;
        }
        Ok(())
    }

    fn stream(&self, source: SocketAddr) -> Option<Stream> {
        if source == self.video.peer {
            Some(Stream::Video)
        } else if source == self.audio.peer {
            Some(Stream::Audio)
        } else {
            None
        }
    }
}

pub async fn serve(
    shared: &Shared,
    cfg: Config,
    launch: LaunchResult,
    ports: Ports,
    hevc: bool,
) -> Result<(), Error> {
    let codec = if hevc {
        VideoCodec::Hevc
    } else {
        VideoCodec::H264
    };
    let mut video = VideoReceiver::new(
        codec,
        ports.packet_size,
        ports.video.encrypted.then_some(launch.ri_key),
    )
    .map_err(|_| Error::Media)?;
    let mut audio = if cfg.audio {
        Some(
            AudioReceiver::new(ports.audio.encrypted.then_some(AudioEncryption {
                key: launch.ri_key,
                key_id: launch.ri_key_id,
            }))
            .map_err(|_| Error::Media)?,
        )
    } else {
        None
    };
    let media = MediaSocket::bind(ports.video, ports.audio).await?;
    if shared.stopped() {
        return Ok(());
    }
    let channel = ControlChannel::connect(
        ports.control,
        ports.connect_data,
        &launch.ri_key,
        Duration::from_secs(6),
    )?;
    drop(launch);
    let mut playback = Playback {
        shared,
        channel,
        held: Presses::default(),
        last_video: Instant::now(),
        stalled: false,
    };
    shared.ready(cfg.width, cfg.height, hevc);
    let result = playback.run(media, &mut video, &mut audio).await;
    // Also try to release all input after a decoder timeout or media I/O failure.
    let _ = playback.held.send(&mut playback.channel, Input::Reset);
    playback.channel.close();
    result
}

struct Playback<'a> {
    shared: &'a Shared,
    channel: ControlChannel,
    held: Presses,
    last_video: Instant,
    stalled: bool,
}

impl Playback<'_> {
    fn output(&mut self, out: VideoOutput, now: Instant) -> Result<(), Error> {
        for frame in out.frames {
            self.shared.video(frame);
            self.last_video = now;
            self.stalled = false;
        }
        if out.request_idr {
            self.shared.pause();
            self.channel.request_idr()?;
        }
        Ok(())
    }

    fn sound(&self, packets: Vec<AudioPacket>) {
        for p in packets {
            self.shared.audio(p.pcm);
        }
    }

    fn tick(&mut self, video: &mut VideoReceiver, now: Instant) -> Result<(), Error> {
        if let Some(event) = self.channel.poll()? {
            let code = match event {
                ControlEvent::Terminated { reason } => reason,
                ControlEvent::Disconnected { data } => data,
            };
            return Err(Error::Terminated(code));
        }
        let idle = now.saturating_duration_since(self.last_video);
        if idle >= Duration::from_secs(12) {
            return Err(Error::VideoTimeout);
        }
        // A silent stream has no packet gap for the depacketizer to notice.
        if !self.stalled && idle >= Duration::from_millis(1500) {
            self.stalled = true;
            self.shared.pause();
            self.output(video.request_refresh(now), now)?;
        } else {
            self.output(video.tick(now), now)?;
        }
        Ok(())
    }

    async fn run(
        &mut self,
        mut media: MediaSocket,
        video: &mut VideoReceiver,
        audio: &mut Option<AudioReceiver>,
    ) -> Result<(), Error> {
        let mut packet = [0u8; 10 * 1024];
        let mut service = time::interval(Duration::from_millis(4));
        let mut ping = time::interval(Duration::from_millis(500));
        ping.set_missed_tick_behavior(MissedTickBehavior::Skip);
        service.set_missed_tick_behavior(MissedTickBehavior::Skip);
        while !self.shared.stopped() {
            tokio::select! {
                _ = service.tick() => {
                    let now=Instant::now();
                    self.tick(video,now)?;
                    if let Some(decoder)=audio { self.sound(decoder.poll(now)); }
                }
                _ = ping.tick() => media.ping().await?,
                _ = self.shared.wake.notified() => {}
                result = media.socket.recv_from(&mut packet) => {
                    let (n, source) = result?;
                    let now = Instant::now();
                    match media.stream(source) {
                        Some(Stream::Video) => self.output(video.push(&packet[..n], now), now)?,
                        Some(Stream::Audio) => {
                            if let Some(decoder) = audio {
                                self.sound(decoder.push(&packet[..n], now));
                            }
                        }
                        None => {}
                    }
                }
            }
            if self.shared.stopped() {
                break;
            }
            if self.shared.take_refresh() {
                let now = Instant::now();
                self.output(video.request_refresh(now), now)?;
            }
            // Bound a burst of input work so network reads always get a turn.
            for _ in 0..16 {
                let Some(input) = self.shared.pop_input() else {
                    break;
                };
                self.held.send(&mut self.channel, input)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn media(peer: SocketAddr, byte: u8) -> Media {
        Media {
            peer,
            ping_payload: [byte; 16],
            encrypted: false,
        }
    }

    #[tokio::test]
    async fn both_pings_advertise_one_port_and_only_known_sources_are_accepted() {
        let video = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let audio = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let v = media(video.local_addr().unwrap(), 1);
        let a = media(audio.local_addr().unwrap(), 2);
        let mut client = MediaSocket::bind(v, a).await.unwrap();
        async fn receive(s: &UdpSocket, buf: &mut [u8]) -> (usize, SocketAddr) {
            time::timeout(Duration::from_secs(2), s.recv_from(buf))
                .await
                .unwrap()
                .unwrap()
        }
        let mut packet = [0; 64];
        for seq in 1..=2 {
            client.ping().await.unwrap();
            let (n, vp) = receive(&video, &mut packet).await;
            assert_eq!(&packet[..n], &v.ping(seq));
            let (n, ap) = receive(&audio, &mut packet).await;
            assert_eq!(&packet[..n], &a.ping(seq));
            assert_eq!(vp, ap);
            // A host using the audio ping's address for video still works.
            video.send_to(b"video", ap).await.unwrap();
            let (n, from) = receive(&client.socket, &mut packet).await;
            assert_eq!(client.stream(from), Some(Stream::Video));
            assert_eq!(&packet[..n], b"video");
            audio.send_to(b"audio", vp).await.unwrap();
            let (n, from) = receive(&client.socket, &mut packet).await;
            assert_eq!(client.stream(from), Some(Stream::Audio));
            assert_eq!(&packet[..n], b"audio");
            assert_eq!(client.stream(vp), None);
            assert_eq!(
                client.stream(SocketAddr::new([127, 0, 0, 2].into(), from.port())),
                None
            );
        }
        assert!(MediaSocket::bind(v, v).await.is_err());
    }
}
