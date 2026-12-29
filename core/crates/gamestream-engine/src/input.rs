//! The UI never owns the ENet peer. Release only keys actually sent to the host.
//! In particular, a network interruption must never rewrite the view-only preference.

use gamestream_control::{ControlChannel, ControlError, GamepadState};
use std::collections::{BTreeSet, VecDeque};
use std::time::{Duration, Instant};

const INPUT_LIMIT: usize = 128;
const TEXT_BYTES: usize = 4096;
const GAMEPADS: u8 = 4;
// Recreating a virtual controller can take seconds on Windows. On video
// loss, neutralize immediately but let the UI reclaim its slots after IDR.
const PAD_RECOVERY: Duration = Duration::from_millis(1500);

#[derive(Debug, PartialEq)]
pub enum Input {
    Absolute {
        x: u16,
        y: u16,
        width: u16,
        height: u16,
    },
    Relative {
        dx: i16,
        dy: i16,
    },
    Button {
        button: u8,
        pressed: bool,
    },
    Scroll {
        vertical: i16,
        horizontal: i16,
    },
    Key {
        vk: u16,
        pressed: bool,
        modifiers: u8,
    },
    Text(String),
    /// An entire physical pad snapshot, or None for an unplugged device.
    Gamepad {
        index: u8,
        state: Option<GamepadState>,
    },
    /// Return inputs to neutral without unplugging active pads.
    Release,
    /// Stop controlling the host, including unplugging all virtual pads.
    Reset,
}

#[derive(Default)]
pub(crate) struct Presses {
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u8>,
    pads: u16,
}

impl Presses {
    fn observe(&mut self, input: &Input) {
        match input {
            Input::Key { vk, pressed, .. } => {
                if *pressed {
                    self.keys.insert(*vk);
                } else {
                    self.keys.remove(vk);
                }
            }
            Input::Button { button, pressed } => {
                if *pressed {
                    self.buttons.insert(*button);
                } else {
                    self.buttons.remove(button);
                }
            }
            Input::Release => {
                self.buttons.clear();
                self.keys.clear();
            }
            Input::Reset => *self = Self::default(),
            _ => {}
        }
    }

    fn any(&self) -> bool {
        !self.buttons.is_empty() || !self.keys.is_empty()
    }

    pub fn send(&mut self, channel: &mut ControlChannel, input: Input) -> Result<(), ControlError> {
        match &input {
            Input::Key {
                vk,
                pressed,
                modifiers,
            } => channel.key(*vk, *pressed, *modifiers)?,
            Input::Button { button, pressed } => channel.mouse_button(*button, *pressed)?,
            Input::Relative { dx, dy } => channel.mouse_relative(*dx, *dy)?,
            Input::Absolute {
                x,
                y,
                width,
                height,
            } => channel.mouse_absolute(*x, *y, *width, *height)?,
            Input::Scroll {
                vertical,
                horizontal,
            } => channel.scroll(*vertical, *horizontal)?,
            Input::Text(text) => channel.text(text)?,
            Input::Gamepad { index, state } => {
                if *index >= GAMEPADS {
                    return Ok(());
                }
                let bit = 1 << index;
                if state.is_none() && self.pads & bit == 0 {
                    return Ok(());
                }
                let mask = if state.is_some() {
                    self.pads | bit
                } else {
                    self.pads & !bit
                };
                channel.gamepad(*index, mask, state.unwrap_or_default())?;
                self.pads = mask;
            }
            Input::Release | Input::Reset => {
                for &button in &self.buttons {
                    channel.mouse_button(button, false)?;
                }
                for &key in &self.keys {
                    channel.key(key, false, 0)?;
                }
                for index in 0..GAMEPADS {
                    let bit = 1 << index;
                    if self.pads & bit != 0 {
                        if matches!(input, Input::Reset) {
                            self.pads &= !bit;
                        }
                        channel.gamepad(index, self.pads, GamepadState::default())?;
                    }
                }
            }
        }
        self.observe(&input);
        Ok(())
    }
}

pub(crate) struct Queue {
    local: Presses,
    view_only: bool,
    wait_for_up: bool,
    pad_down: u16,
    wait_for_center: u16,
    sent_pads: u16,
    recovering: Option<(Instant, u16)>,
    pub paused: bool,
    pending: VecDeque<Input>,
}

impl Queue {
    pub fn new(view_only: bool) -> Self {
        Self {
            local: Presses::default(),
            view_only,
            wait_for_up: false,
            pad_down: 0,
            wait_for_center: 0,
            sent_pads: 0,
            recovering: None,
            paused: true,
            pending: VecDeque::new(),
        }
    }

    fn stop(&mut self) {
        self.recovering = None;
        self.wait_for_up = self.local.any();
        self.wait_for_center = self.pad_down;
        self.pending.clear();
        self.pending.push_back(Input::Reset);
    }

    pub fn pause(&mut self) {
        if !self.paused {
            self.paused = true;
            if self.sent_pads == 0 || self.view_only || self.pending.contains(&Input::Reset) {
                self.stop();
            } else {
                self.wait_for_up = self.local.any();
                self.wait_for_center = self.pad_down;
                self.pending.clear();
                self.pending.push_back(Input::Release);
                self.recovering = Some((Instant::now() + PAD_RECOVERY, self.sent_pads));
            }
        }
    }

    pub fn set_view_only(&mut self, enabled: bool) {
        if self.view_only != enabled {
            self.view_only = enabled;
            if enabled {
                self.stop();
            }
        }
    }

    pub fn pop(&mut self) -> Option<Input> {
        self.pop_at(Instant::now())
    }

    fn pop_at(&mut self, now: Instant) -> Option<Input> {
        if let Some((deadline, mask)) = self.recovering
            && now >= deadline
        {
            let index = mask.trailing_zeros() as u8;
            self.sent_pads &= !(1 << index);
            let rest = mask & self.sent_pads;
            self.recovering = (rest != 0).then_some((deadline, rest));
            return Some(Input::Gamepad { index, state: None });
        }
        while let Some(next) = self.pending.pop_front() {
            if let Input::Gamepad { index, state } = &next {
                let bit = 1 << index;
                if let Some((deadline, mask)) = self.recovering
                    && mask & bit != 0
                {
                    // The UI may deliver its pause notification after Core
                    // has already received the recovery keyframe. Only a
                    // snapshot actually sent to the host reclaims the slot.
                    if state.is_none() {
                        continue;
                    }
                    let rest = mask & !bit;
                    self.recovering = (rest != 0).then_some((deadline, rest));
                }
                if state.is_some() {
                    self.sent_pads |= bit;
                } else {
                    self.sent_pads &= !bit;
                }
            } else if matches!(next, Input::Reset) {
                self.sent_pads = 0;
            }
            return Some(next);
        }
        None
    }

    pub fn push(&mut self, input: Input) {
        match &input {
            Input::Absolute { width, height, .. }
                if !(2..=32768).contains(width) || !(2..=32768).contains(height) =>
            {
                return;
            }
            Input::Button { button, .. } if !(1..=5).contains(button) => return,
            Input::Key { vk, .. } if !(1..=255).contains(vk) => return,
            Input::Text(s) if s.is_empty() || s.len() > TEXT_BYTES || s.contains('\0') => return,
            Input::Reset => {
                self.local = Presses::default();
                self.stop();
                return;
            }
            Input::Release => {
                self.local = Presses::default();
                self.wait_for_up = false;
                self.wait_for_center = self.pad_down;
                // Don't let a focus/keyboard transition cancel a queued
                // detach or replace an explicit stop with a weaker release.
                self.pending.retain(|item| {
                    matches!(item, Input::Reset | Input::Gamepad { state: None, .. })
                });
                if !self.pending.contains(&Input::Reset) {
                    self.pending.push_front(Input::Release);
                }
                return;
            }
            Input::Gamepad { index, state } => {
                if *index >= GAMEPADS {
                    return;
                }
                let bit = 1 << index;
                let held = state.is_some_and(|p| p != GamepadState::default());
                if held {
                    self.pad_down |= bit;
                } else {
                    self.pad_down &= !bit;
                    self.wait_for_center &= !bit;
                }
                if self.view_only || self.paused {
                    self.wait_for_center |= self.pad_down;
                    return;
                }
                if self.wait_for_center & bit != 0 {
                    return;
                }
                // Coalesce only adjacent axis samples for the same pad.
                // Preserve every button edge, trigger transition and unplug.
                if let (
                    Some(Input::Gamepad {
                        index: prev,
                        state: Some(old),
                    }),
                    Some(new),
                ) = (self.pending.back_mut(), state)
                    && *prev == *index
                    && old.buttons == new.buttons
                    && old.left_trigger == new.left_trigger
                    && old.right_trigger == new.right_trigger
                {
                    *old = *new;
                    return;
                }
            }
            _ => {}
        }
        self.local.observe(&input);
        if !matches!(input, Input::Gamepad { .. })
            && (self.view_only || self.paused || self.wait_for_up)
        {
            self.wait_for_up = self.local.any();
            return;
        }
        // Keep adjacent motion compact. Never move motion across a button edge.
        match (self.pending.back_mut(), &input) {
            (Some(prev @ Input::Absolute { .. }), Input::Absolute { .. }) => {
                *prev = input;
                return;
            }
            (Some(Input::Relative { dx: x, dy: y }), Input::Relative { dx, dy }) => {
                if let (Some(nx), Some(ny)) = (x.checked_add(*dx), y.checked_add(*dy)) {
                    *x = nx;
                    *y = ny;
                    return;
                }
            }
            _ => {}
        }
        // Losing an arbitrary 'up' could strand a button on the remote host.
        if self.pending.len() >= INPUT_LIMIT {
            self.stop();
        } else {
            self.pending.push_back(input);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn left(pressed: bool) -> Input {
        Input::Button { button: 1, pressed }
    }
    fn motion() -> Input {
        Input::Relative { dx: 3, dy: 2 }
    }

    fn pad(index: u8, buttons: u32, left_x: i16) -> Input {
        Input::Gamepad {
            index,
            state: Some(GamepadState {
                buttons,
                left_x,
                ..Default::default()
            }),
        }
    }

    #[test]
    fn video_pause_releases_immediately_and_only_unplugs_missing_slots() {
        let mut q = Queue::new(false);
        q.paused = false;
        for slot in 0..4 {
            q.push(pad(slot, 1, 123));
            assert_eq!(q.pop(), Some(pad(slot, 1, 123)));
        }
        q.pause();
        let deadline = Instant::now() + PAD_RECOVERY;
        assert_eq!(q.pop(), Some(Input::Release));
        q.paused = false;
        q.push(Input::Gamepad {
            index: 0,
            state: None,
        });
        q.push(pad(0, 0, 0));
        assert_eq!(q.pop(), Some(pad(0, 0, 0)));
        assert_eq!(q.pop(), None);
        for slot in 1..4 {
            assert_eq!(
                q.pop_at(deadline),
                Some(Input::Gamepad {
                    index: slot,
                    state: None
                })
            );
        }
        assert_eq!(q.pop_at(deadline), None);
        assert_eq!(q.sent_pads, 1);
        q.pause();
        q.set_view_only(true);
        assert_eq!(q.pop(), Some(Input::Reset));
        assert_eq!(q.sent_pads, 0);
        assert!(q.pop_at(deadline + PAD_RECOVERY).is_none());
    }

    #[test]
    fn snapshots_merge_axis_changes_but_never_button_edges_or_slots() {
        let mut q = Queue::new(false);
        q.paused = false;
        q.push(pad(4, 1, 0));
        q.push(pad(0, 1, 1200));
        q.push(pad(0, 1, 2600));
        q.push(pad(0, 0, 2600));
        q.push(pad(3, 0, -9000));
        q.push(pad(0, 0, 0));
        assert_eq!(q.pop(), Some(pad(0, 1, 2600)));
        assert_eq!(q.pop(), Some(pad(0, 0, 2600)));
        assert_eq!(q.pop(), Some(pad(3, 0, -9000)));
        assert_eq!(q.pop(), Some(pad(0, 0, 0)));
        assert_eq!(q.pop(), None);
    }

    #[test]
    fn waiting_for_one_pad_to_center_never_blocks_keyboard_mouse_or_other_pads() {
        let mut q = Queue::new(false);
        q.paused = false;
        q.push(pad(1, 0, 234));
        q.pause();
        q.push(Input::Release);
        q.paused = false;
        q.push(pad(1, 1, 134));
        q.push(motion());
        q.push(pad(0, 1, 0));
        assert_eq!(q.pop(), Some(Input::Reset));
        assert_eq!(q.pop(), Some(motion()));
        assert_eq!(q.pop(), Some(pad(0, 1, 0)));
        assert_eq!(q.pop(), None);
        q.push(pad(1, 0, 0));
        q.push(pad(1, 1, 0));
        assert_eq!(q.pop(), Some(pad(1, 0, 0)));
        assert_eq!(q.pop(), Some(pad(1, 1, 0)));
        q.set_view_only(true);
        q.push(pad(1, 1, 0));
        q.push(Input::Gamepad {
            index: 1,
            state: None,
        });
        q.set_view_only(false);
        q.push(pad(1, 2, 0));
        assert_eq!(q.pop(), Some(Input::Reset));
        assert_eq!(q.pop(), Some(pad(1, 2, 0)));
        assert!(q.pop().is_none());
    }

    #[test]
    fn focus_release_cannot_erase_a_pending_unplug() {
        let mut q = Queue::new(false);
        q.paused = false;
        q.push(pad(2, 0, 23));
        q.push(Input::Gamepad {
            index: 2,
            state: None,
        });
        q.push(Input::Release);
        assert_eq!(q.pop(), Some(Input::Release));
        assert_eq!(
            q.pop(),
            Some(Input::Gamepad {
                index: 2,
                state: None
            })
        );
        assert_eq!(q.pop(), None);
    }

    #[test]
    fn pause_releases_drag_and_does_not_replay_held_input() {
        let mut q = Queue::new(false);
        q.paused = false;
        q.push(left(true));
        assert_eq!(q.pop(), Some(left(true)));
        q.push(motion());
        q.pause();
        q.paused = false;
        q.push(motion());
        q.push(left(false));
        assert_eq!(q.pop(), Some(Input::Reset));
        assert_eq!(q.pop(), None);
        q.push(left(true));
        assert_eq!(q.pop(), Some(left(true)));
    }

    #[test]
    fn release_during_loss_and_explicit_observe_are_independent() {
        let mut q = Queue::new(false);
        q.paused = false;
        q.push(left(true));
        q.pause();
        q.push(left(false));
        q.paused = false;
        q.push(motion());
        assert_eq!(q.pop(), Some(Input::Reset));
        assert_eq!(q.pop(), Some(motion()));
        q.set_view_only(true);
        q.pause();
        q.paused = false;
        q.push(Input::Text("hidden".into()));
        assert_eq!(q.pop(), Some(Input::Reset));
        assert_eq!(q.pop(), None);
        q.set_view_only(false);
        q.push(motion());
        assert_eq!(q.pop(), Some(motion()));
    }

    #[test]
    fn overload_and_motion_keep_button_edges_safe() {
        let mut q = Queue::new(false);
        q.paused = false;
        q.push(motion());
        q.push(motion());
        q.push(left(true));
        assert_eq!(q.pop(), Some(Input::Relative { dx: 6, dy: 4 }));
        for _ in 0..INPUT_LIMIT {
            q.push(Input::Text("x".into()));
        }
        q.push(left(false));
        assert_eq!(q.pop(), Some(Input::Reset));
        assert!(q.pop().is_none());
    }
}
