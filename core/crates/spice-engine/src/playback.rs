//! SPICE playback on its own channel. With no playback capability bits set,
//! the server must select raw mode. Only signed little-endian PCM is accepted.
use super::{Endpoint, Error, Result, Session, u16_at, u32_at};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::Notify, task::JoinHandle};

const PLAYBACK: u8 = 5;

const DATA: u16 = 101;
const MODE: u16 = 102;
const START: u16 = 103;
const STOP: u16 = 104;
const RAW: u16 = 1;
const S16: u16 = 1;
const MAX_PACKET_BYTES: usize = 64 * 1024;

pub struct AudioPacket {
    /// The server's multimedia clock, in milliseconds, modulo 2^32.
    pub time_ms: u32,
    pub sample_rate: u32,
    pub channels: u8,
    /// Interleaved signed 16-bit little-endian samples, with no time header.
    pub pcm: Vec<u8>,
}

#[derive(Default)]
enum Playback {
    #[default]
    AwaitMode,
    Ready,
    Playing {
        sample_rate: u32,
        channels: u8,
    },
}

impl Playback {
    /// The owner must close only this channel on error. No queued samples
    /// should survive STOP, a new START, or a local disable.
    fn message(&mut self, id: u16, body: &[u8]) -> Result<Option<AudioPacket>> {
        let packet = self.unpack(id, body);
        if packet.is_err() {
            *self = Self::AwaitMode;
        }
        packet
    }

    fn unpack(&mut self, id: u16, body: &[u8]) -> Result<Option<AudioPacket>> {
        match id {
            MODE => {
                // Unsupported mode changes must not leave compressed bytes
                // eligible for delivery under the previous PCM format.
                if u16_at(body, 4)? != RAW {
                    return Err(Error::Unsupported(MODE));
                }
                if body.len() != 6 {
                    return Err(Error::Protocol);
                }
                if matches!(self, Self::AwaitMode) {
                    *self = Self::Ready;
                }
            }
            START => {
                if matches!(self, Self::AwaitMode) || body.len() != 14 {
                    return Err(Error::Protocol);
                }
                let channels = u32_at(body, 0)?;
                let sample_rate = u32_at(body, 6)?;
                if u16_at(body, 4)? != S16
                    || !(1..=2).contains(&channels)
                    || !(8_000..=192_000).contains(&sample_rate)
                {
                    return Err(Error::Unsupported(START));
                }
                *self = Self::Playing {
                    sample_rate,
                    channels: channels as u8,
                };
            }
            STOP => {
                if !body.is_empty() || matches!(self, Self::AwaitMode) {
                    return Err(Error::Protocol);
                }
                *self = Self::Ready;
            }
            DATA => {
                let Self::Playing {
                    sample_rate,
                    channels,
                } = *self
                else {
                    return Err(Error::Protocol);
                };
                let time_ms = u32_at(body, 0)?;
                let pcm = &body[4..];
                let frame_bytes = usize::from(channels) * 2;
                // Bound both the allocation and the duration of one packet.
                // A normal 48 kHz stereo server sends about 10 ms at a time.
                if pcm.is_empty()
                    || pcm.len() > MAX_PACKET_BYTES
                    || !pcm.len().is_multiple_of(frame_bytes)
                    || pcm.len() / frame_bytes > sample_rate as usize / 4
                {
                    return Err(Error::Protocol);
                }
                return Ok(Some(AudioPacket {
                    time_ms,
                    sample_rate,
                    channels,
                    pcm: pcm.to_vec(),
                }));
            }
            // Volume, mute and latency require capabilities we did not offer.
            _ => return Err(Error::Unsupported(id)),
        }
        Ok(None)
    }
}

// Keep at most 250 ms of complete samples and 16 packets. A slow platform
// player loses the oldest audio instead of applying backpressure to video.
#[derive(Default)]
struct Queue {
    pending: VecDeque<AudioPacket>,
    bytes: usize,
}

impl Queue {
    fn pop(&mut self) -> Option<AudioPacket> {
        let packet = self.pending.pop_front()?;
        self.bytes -= packet.pcm.len();
        Some(packet)
    }

    fn push(&mut self, packet: AudioPacket) {
        let max_bytes = packet.sample_rate as usize / 4 * 2 * usize::from(packet.channels);
        while self.pending.len() >= 16 || self.bytes + packet.pcm.len() > max_bytes {
            if self.pop().is_none() {
                break;
            }
        }
        self.bytes += packet.pcm.len();
        self.pending.push_back(packet);
    }
}

#[derive(Default)]
enum State {
    #[default]
    Connecting,
    Ready(Queue),
    Ended(Option<Error>),
}

// Each enable gets a fresh stream. Even an in-flight read from an aborted
// connection cannot enqueue samples into a replacement stream.
#[derive(Default)]
struct Stream {
    state: Mutex<State>,
    changed: Notify,
}

impl Stream {
    fn end(&self, reason: Error) {
        if let Ok(mut state) = self.state.lock() {
            *state = State::Ended(Some(reason));
        }
        self.changed.notify_waiters();
    }

    fn ended(&self) -> bool {
        self.state
            .lock()
            .map_or(true, |s| matches!(*s, State::Ended(_)))
    }

    async fn ready(&self) -> Result<()> {
        loop {
            let changed = self.changed.notified();
            match &mut *self.state.lock().map_err(|_| Error::Closed)? {
                State::Connecting => (),
                State::Ready(_) => return Ok(()),
                State::Ended(reason) => return Err(reason.take().unwrap_or(Error::Closed)),
            }
            changed.await;
        }
    }

    async fn next(&self) -> Option<AudioPacket> {
        loop {
            // Register before checking, including when shutdown races the lock.
            let changed = self.changed.notified();
            match &mut *self.state.lock().ok()? {
                State::Ended(_) => return None,
                State::Connecting => (),
                State::Ready(queue) => {
                    if let Some(packet) = queue.pop() {
                        return Some(packet);
                    }
                }
            }
            changed.await;
        }
    }

    fn deliver(&self, id: u16, packet: Option<AudioPacket>) -> Result<()> {
        let mut state = self.state.lock().map_err(|_| Error::Closed)?;
        match &mut *state {
            State::Connecting if id == MODE => *state = State::Ready(Queue::default()),
            State::Ready(queue) => {
                if let Some(packet) = packet {
                    queue.push(packet);
                } else if matches!(id, START | STOP) {
                    *queue = Queue::default();
                }
            }
            _ => return Err(Error::Closed),
        }
        drop(state);
        self.changed.notify_waiters();
        Ok(())
    }

    async fn run(&self, ep: &Endpoint, session: u32) -> Result<()> {
        // The existing link sends no playback-specific capability bits.
        let mut ch = ep.link(session, PLAYBACK, 0).await?;
        let mut decoder = Playback::default();
        let (id, body) = tokio::time::timeout(Duration::from_secs(5), ch.next())
            .await
            .map_err(|_| Error::Timeout)??;
        self.deliver(id, decoder.message(id, &body)?)?;
        loop {
            let (id, body) = ch.next().await?;
            self.deliver(id, decoder.message(id, &body)?)?;
        }
    }
}

struct Running {
    stream: Arc<Stream>,
    task: JoinHandle<()>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.task.abort();
        self.stream.end(Error::Closed);
    }
}

#[derive(Default)]
struct Control {
    closed: bool,
    running: Option<Running>,
}

#[derive(Clone)]
pub(crate) struct Audio {
    endpoint: Arc<Endpoint>,
    session: u32,
    control: Arc<Mutex<Control>>,
}

impl Audio {
    pub(crate) fn new(endpoint: Endpoint, session: u32) -> Self {
        Self {
            endpoint: Arc::new(endpoint),
            session,
            control: Arc::default(),
        }
    }

    fn start(&self) -> Result<Arc<Stream>> {
        let mut control = self.control.lock().map_err(|_| Error::Closed)?;
        if control.closed {
            return Err(Error::Closed);
        }
        if let Some(active) = &control.running
            && !active.stream.ended()
        {
            return Ok(active.stream.clone());
        }
        let stream = Arc::new(Stream::default());
        let target = stream.clone();
        let ep = self.endpoint.clone();
        let id = self.session;
        // Session's JoinSet terminates the session on the first child exit.
        // Keep optional playback out of that set and out of the display queue.
        let task = tokio::spawn(async move {
            let result = target.run(&ep, id).await;
            target.end(result.err().unwrap_or(Error::Closed));
        });
        control.running = Some(Running {
            stream: stream.clone(),
            task,
        });
        Ok(stream)
    }

    pub(crate) fn stop(&self) {
        if let Ok(mut control) = self.control.lock() {
            control.closed = true;
            control.running = None;
        }
    }
}

impl Session {
    /// The peer advertised a playback channel. The sample format is confirmed
    /// only when the server starts a stream.
    pub fn supports_audio(&self) -> bool {
        self.audio.is_some()
    }

    /// Open a playback-only connection on demand and wait for raw mode.
    /// Disabling is idempotent and cancels pending setup as well as playback.
    pub async fn enable_audio(&self, enabled: bool) -> Result<()> {
        if enabled {
            let audio = self
                .audio
                .as_ref()
                .ok_or(Error::Unsupported(PLAYBACK.into()))?;
            audio.start()?.ready().await
        } else {
            if let Some(audio) = &self.audio {
                audio.control.lock().map_err(|_| Error::Closed)?.running = None;
            }
            Ok(())
        }
    }

    /// None means disabled or disconnected. A guest STOP is temporary and
    /// can be followed by a new START with a different sample format.
    pub async fn next_audio(&self) -> Option<AudioPacket> {
        let stream = self
            .audio
            .as_ref()?
            .control
            .lock()
            .ok()?
            .running
            .as_ref()?
            .stream
            .clone();
        stream.next().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAW_MODE: [u8; 6] = [23, 0, 0, 0, 1, 0];

    fn start(channels: u32, sample_rate: u32) -> [u8; 14] {
        let mut body = [0; 14];
        body[..4].copy_from_slice(&channels.to_le_bytes());
        body[4..6].copy_from_slice(&S16.to_le_bytes());
        body[6..10].copy_from_slice(&sample_rate.to_le_bytes());
        body[10..].copy_from_slice(&23u32.to_le_bytes());
        body
    }

    fn playing(channels: u32, sample_rate: u32) -> Playback {
        let mut p = Playback::default();
        assert!(p.message(MODE, &RAW_MODE).unwrap().is_none());
        assert!(
            p.message(START, &start(channels, sample_rate))
                .unwrap()
                .is_none()
        );
        p
    }

    #[test]
    fn stereo_keeps_interleaving_and_the_wrapping_server_clock() {
        let mut p = playing(2, 48_000);
        for time in [u32::MAX - 9, 0, 10] {
            let mut data = time.to_le_bytes().to_vec();
            // 480 complete stereo frames, covering both signed extremes.
            data.extend([0, 128, 255, 127].repeat(480));
            let sample = p.message(DATA, &data).unwrap().unwrap();
            assert_eq!(
                (sample.time_ms, sample.sample_rate, sample.channels),
                (time, 48_000, 2)
            );
            assert_eq!(sample.pcm, data[4..]);
        }
    }

    #[test]
    fn requires_raw_mode_and_start_and_can_restart_after_stop() {
        let mut p = Playback::default();
        assert!(p.message(START, &start(2, 48_000)).is_err());
        assert!(p.message(DATA, &[0; 8]).is_err());
        let mut p = playing(2, 48_000);
        assert!(p.message(STOP, &[]).unwrap().is_none());
        assert!(p.message(START, &start(1, 44_100)).unwrap().is_none());
        let sample = p.message(DATA, &[42, 0, 0, 0, 1, 2]).unwrap().unwrap();
        assert_eq!(
            (sample.time_ms, sample.sample_rate, sample.channels),
            (42, 44_100, 1)
        );
        assert_eq!(sample.pcm, [1, 2]);
        p.message(STOP, &[]).unwrap();
        assert!(p.message(DATA, &[0; 8]).is_err());
    }

    #[test]
    fn compressed_modes_and_unsupported_formats_fail_closed() {
        for mode in [0, 2, 3, 255] {
            let mut p = playing(2, 48_000);
            let mut b = RAW_MODE;
            b[4] = mode;
            assert!(matches!(p.message(MODE, &b), Err(Error::Unsupported(MODE))));
            assert!(p.message(DATA, &[0; 8]).is_err());
        }
        let mut other = start(2, 48_000);
        other[4] = 2;
        for b in [
            other,
            start(0, 44_100),
            start(3, 48_000),
            start(1, 0),
            start(2, 192_001),
        ] {
            let mut p = playing(1, 8_000);
            assert!(matches!(
                p.message(START, &b),
                Err(Error::Unsupported(START))
            ));
            assert!(p.message(DATA, &[0; 8]).is_err());
        }
        for id in [105, 106, 107, 200] {
            assert!(
                matches!(playing(1, 8_000).message(id, &[]), Err(Error::Unsupported(i)) if i==id)
            );
        }
    }

    #[test]
    fn malformed_packets_and_partial_frames_are_rejected() {
        for (id, len) in [(MODE, 6), (START, 14), (DATA, 8)] {
            for n in 0..len {
                let mut p = playing(2, 48_000);
                assert!(p.message(id, &[0; 14][..n]).is_err());
            }
        }
        assert!(playing(2, 48_000).message(STOP, &[0]).is_err());
        assert!(playing(2, 48_000).message(DATA, &[0; 10]).is_err());
        let mut p = playing(2, 192_000);
        assert!(p.message(DATA, &vec![0; 4 + MAX_PACKET_BYTES]).is_ok());
        assert!(p.message(DATA, &vec![0; 8 + MAX_PACKET_BYTES]).is_err());
        let mut p = playing(1, 8_000);
        assert!(p.message(DATA, &[0; 4004]).is_ok());
        assert!(p.message(DATA, &[0; 4006]).is_err());
    }

    fn raw_packet(time_ms: u32, frames: usize) -> AudioPacket {
        AudioPacket {
            time_ms,
            sample_rate: 8_000,
            channels: 1,
            pcm: vec![0; frames * 2],
        }
    }

    #[test]
    fn slow_playback_discards_oldest_by_packet_count_and_duration() {
        let mut queue = Queue::default();
        for i in 0..20 {
            queue.push(raw_packet(i, 10));
        }
        assert_eq!(queue.pop().unwrap().time_ms, 4);
        queue.push(raw_packet(20, 1_000));
        queue.push(raw_packet(21, 1_000));
        assert_eq!(queue.bytes, 4_000);
        assert_eq!(queue.pop().unwrap().time_ms, 20);
        assert_eq!(queue.pop().unwrap().time_ms, 21);
        assert_eq!(queue.bytes, 0);
    }

    #[tokio::test]
    async fn stop_clears_pending_audio_and_restart_preserves_the_consumer() {
        let stream = Stream::default();
        stream.deliver(MODE, None).unwrap();
        stream.ready().await.unwrap();
        stream.deliver(START, None).unwrap();
        stream.deliver(DATA, Some(raw_packet(1, 10))).unwrap();
        stream.deliver(STOP, None).unwrap();
        stream.deliver(START, None).unwrap();
        stream.deliver(DATA, Some(raw_packet(2, 10))).unwrap();
        assert_eq!(stream.next().await.unwrap().time_ms, 2);
    }

    #[tokio::test]
    async fn disable_aborts_the_task_and_wakes_pending_calls() {
        let stream = Arc::new(Stream::default());
        let active = Running {
            stream: stream.clone(),
            task: tokio::spawn(std::future::pending()),
        };
        let init = stream.clone();
        let reader = stream.clone();
        let readiness = tokio::spawn(async move { init.ready().await });
        let samples = tokio::spawn(async move { reader.next().await });
        tokio::task::yield_now().await;
        drop(active);
        tokio::time::timeout(Duration::from_secs(1), async {
            assert!(matches!(readiness.await.unwrap(), Err(Error::Closed)));
            assert!(samples.await.unwrap().is_none());
        })
        .await
        .unwrap();
        assert!(stream.deliver(MODE, None).is_err());
    }
}
