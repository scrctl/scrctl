//! GameStream multi-controller input and Sunshine's controller arrival record.

use crate::{ControlChannel, ControlError};

const SLOT_COUNT: u8 = 4;
const GAMEPAD_CHANNEL: u8 = 0x10;
const ARRIVAL: u32 = 0x5500_0004;
const STATE: u32 = 0x0c;

/// An XInput-style snapshot. Positive Y points up on both sticks.
/// Sunshine carries the upper 16 button bits separately from the base mask.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct GamepadState {
    pub buttons: u32,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub left_x: i16,
    pub left_y: i16,
    pub right_x: i16,
    pub right_y: i16,
}

impl ControlChannel {
    /// Update one of four zero-based controller slots. Clear its active bit to
    /// detach it. Other slots in the mask need their own updates on arrival
    /// and removal, even if their state is neutral.
    pub fn gamepad(
        &mut self,
        index: u8,
        active_mask: u16,
        state: GamepadState,
    ) -> Result<(), ControlError> {
        if index >= SLOT_COUNT || active_mask >= (1 << SLOT_COUNT) {
            return Err(ControlError::InvalidInput("invalid gamepad slot or mask"));
        }
        let bit = 1 << index;
        let channel = GAMEPAD_CHANNEL + index;
        // Order the arrival before the first snapshot on this pad's channel.
        // Report the Xbox family, analog triggers and standard buttons including
        // Guide (0xF7FF). We do not advertise rumble or sensor capabilities.
        let active = active_mask & bit != 0;
        if active && self.session()?.announced_gamepads & bit == 0 {
            self.input(channel, ARRIVAL, &[index, 1, 1, 0, 0xff, 0xf7, 0, 0])?;
            self.session()?.announced_gamepads |= bit;
        }
        let report = state.report(index, active_mask);
        self.input(channel, STATE, &report)?;
        if !active {
            self.session()?.announced_gamepads &= !bit;
        }
        Ok(())
    }
}

impl GamepadState {
    fn report(self, index: u8, active_mask: u16) -> [u8; 26] {
        // An explicit neutral report can also clear a retained controller from
        // an earlier session, even if we never announced it on this connection.
        let mut body = [0; 26];
        body[0] = 26;
        body[2] = index;
        body[4..6].copy_from_slice(&active_mask.to_le_bytes());
        body[6] = 20;
        body[20] = 0x9c;
        body[24] = 0x55;
        if active_mask & (1 << index) != 0 {
            let buttons = self.buttons.to_le_bytes();
            body[8..10].copy_from_slice(&buttons[..2]);
            body[10] = self.left_trigger;
            body[11] = self.right_trigger;
            let axes = [self.left_x, self.left_y, self.right_x, self.right_y].map(i16::to_le_bytes);
            body[12..20].copy_from_slice(axes.as_flattened());
            body[22..24].copy_from_slice(&buttons[2..]);
        }
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_axes_trigger_extremes_and_split_buttons_are_little_endian() {
        let state = GamepadState {
            buttons: 0x0021_9503,
            left_trigger: 0,
            right_trigger: 255,
            left_x: i16::MIN,
            left_y: i16::MAX,
            right_x: -2,
            right_y: 0x1234,
        };
        assert_eq!(
            hex::encode(state.report(3, 0b1011)),
            "1a0003000b001400039500ff0080ff7ffeff34129c0021005500"
        );
        assert_eq!(
            hex::encode(state.report(3, 0b0011)),
            "1a000300030014000000000000000000000000009c0000005500"
        );
    }
}
