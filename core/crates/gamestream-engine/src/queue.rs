use crate::{Event, Input, input};
use gamestream_video::VideoFrame;
use std::{
    collections::VecDeque,
    sync::{Condvar, Mutex, MutexGuard},
    time::Duration,
};
use tokio::sync::{Notify, watch};

// Playback never stalls network reads. A full video queue breaks the reference
// chain, so a stale picture must never be evicted on its own.
const VIDEO_LIMIT: usize = 6;
const VIDEO_BYTES: usize = 16 * 1024 * 1024;
const AUDIO_LIMIT: usize = 20; // 100 ms of 5 ms stereo packets

pub(crate) struct Shared {
    state: Mutex<State>,
    available: Condvar,
    pub wake: Notify,
    stop: watch::Sender<bool>,
}

struct State {
    events: VecDeque<Event>,
    input: input::Queue,
    refresh: bool,
    ended: bool,
}

impl State {
    fn pause(&mut self) {
        if self.input.paused {
            return;
        }
        self.input.pause();
        self.events.retain(|e| matches!(e, Event::Ready { .. }));
        self.events.push_back(Event::InputPaused(true));
    }
}

impl Shared {
    pub fn new(view_only: bool) -> Self {
        Self {
            state: Mutex::new(State {
                events: VecDeque::new(),
                input: input::Queue::new(view_only),
                refresh: false,
                ended: false,
            }),
            available: Condvar::new(),
            wake: Notify::new(),
            stop: watch::channel(false).0,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn ready(&self, width: u32, height: u32, hevc: bool) {
        let mut state = self.lock();
        if state.ended {
            return;
        }
        state.events.push_back(Event::Ready {
            width,
            height,
            hevc,
        });
        state.events.push_back(Event::InputPaused(true));
        self.available.notify_one();
    }

    pub fn pause(&self) {
        self.lock().pause();
        self.available.notify_one();
    }

    pub fn request_refresh(&self) {
        let mut state = self.lock();
        if state.ended {
            return;
        }
        state.pause();
        state.refresh = true;
        self.wake.notify_one();
        self.available.notify_one();
    }

    pub fn take_refresh(&self) -> bool {
        std::mem::take(&mut self.lock().refresh)
    }

    pub fn input(&self, input: Input) {
        let mut state = self.lock();
        if state.ended {
            return;
        }
        state.input.push(input);
        self.wake.notify_one();
    }

    pub fn set_view_only(&self, enabled: bool) {
        let mut state = self.lock();
        if state.ended {
            return;
        }
        state.input.set_view_only(enabled);
        self.wake.notify_one();
    }

    pub fn pop_input(&self) -> Option<Input> {
        self.lock().input.pop()
    }

    pub fn video(&self, frame: VideoFrame) {
        let mut state = self.lock();
        if state.ended || state.refresh {
            return;
        }
        let mut count = 0;
        let mut bytes = frame.data.len();
        for event in &state.events {
            if let Event::Video(previous) = event {
                count += 1;
                bytes += previous.data.len();
            }
        }
        if count >= VIDEO_LIMIT || bytes > VIDEO_BYTES {
            state.pause();
            if !frame.keyframe || frame.data.len() > VIDEO_BYTES {
                state.refresh = true;
                self.wake.notify_one();
                self.available.notify_one();
                return;
            }
        }
        if state.input.paused && !frame.keyframe {
            return;
        }
        state.events.push_back(Event::Video(frame));
        if state.input.paused {
            state.input.paused = false;
            state.events.push_back(Event::InputPaused(false));
        }
        self.available.notify_one();
    }

    pub fn audio(&self, bytes: Vec<u8>) {
        let mut state = self.lock();
        if state.ended {
            return;
        }
        if state
            .events
            .iter()
            .filter(|e| matches!(e, Event::Audio(_)))
            .count()
            >= AUDIO_LIMIT
            && let Some(i) = state
                .events
                .iter()
                .position(|e| matches!(e, Event::Audio(_)))
        {
            state.events.remove(i);
        }
        state.events.push_back(Event::Audio(bytes));
        self.available.notify_one();
    }

    pub fn recv(&self, wait: Duration) -> Option<Event> {
        let mut state = self
            .available
            .wait_timeout_while(self.lock(), wait, |s| s.events.is_empty() && !s.ended)
            .unwrap_or_else(|e| e.into_inner())
            .0;
        state
            .events
            .pop_front()
            .or_else(|| state.ended.then(|| Event::Closed(String::new())))
    }

    pub fn close(&self, reason: String) {
        self.stop.send_replace(true);
        let mut state = self.lock();
        if !state.ended {
            state.ended = true;
            state.input.pause();
            state.events.clear();
            state.events.push_back(Event::Closed(reason));
            self.available.notify_all();
        }
    }

    pub async fn cancelled(&self) {
        let mut rx = self.stop.subscribe();
        let _ = rx.wait_for(|value| *value).await;
    }

    pub fn stopped(&self) -> bool {
        *self.stop.borrow()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn v(id: u32, sync: bool) -> VideoFrame {
        VideoFrame {
            frame_index: id,
            pts_us: u64::from(id) * 16667,
            keyframe: sync,
            data: vec![id as u8],
        }
    }

    #[test]
    fn back_pressure_resets_the_whole_gop_and_orders_input_recovery() {
        let s = Shared::new(false);
        s.ready(1920, 1080, true);
        s.video(v(1, true));
        for i in 2..=VIDEO_LIMIT as u32 + 1 {
            s.video(v(i, false));
        }
        assert!(s.take_refresh());
        s.video(v(9, false));
        s.video(v(10, true));
        let next = || s.recv(Duration::ZERO);
        assert!(matches!(next(), Some(Event::Ready { .. })));
        assert!(matches!(next(), Some(Event::InputPaused(true))));
        assert!(matches!(next(),Some(Event::Video(f)) if f.frame_index==10));
        assert!(matches!(next(), Some(Event::InputPaused(false))));
        assert!(next().is_none());
    }

    #[test]
    fn audio_overload_does_not_drop_video_or_delay_close() {
        let s = Shared::new(true);
        s.video(v(1, true));
        for i in 0..100 {
            s.audio(vec![i]);
        }
        assert_eq!(s.lock().events.len(), AUDIO_LIMIT + 2);
        assert!(matches!(s.recv(Duration::ZERO), Some(Event::Video(_))));
        s.close("end".into());
        s.close("later".into());
        assert!(matches!(s.recv(Duration::ZERO),Some(Event::Closed(s)) if s=="end"));
    }
}
