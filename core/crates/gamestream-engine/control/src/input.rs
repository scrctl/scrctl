//! Control v2 authenticates input as part of the enclosing message. The
//! embedded GameStream input record uses a big-endian byte count excluding
//! the count itself and a little-endian event identifier.

use crate::{ControlChannel, ControlError};

const INPUT: u16 = 0x0206;
const KEYBOARD: u8 = 2;
const MOUSE: u8 = 3;
const TEXT_LIMIT: usize = 32;

impl ControlChannel {
    /// Pixel coordinates relative to the streamed image. The host expects
    /// inclusive axis maxima in signed 16-bit fields.
    pub fn mouse_absolute(
        &mut self,
        x: u16,
        y: u16,
        width: u16,
        height: u16,
    ) -> Result<(), ControlError> {
        if !(2..=32768).contains(&width) || !(2..=32768).contains(&height) {
            return Err(ControlError::InvalidInput(
                "invalid absolute mouse dimensions",
            ));
        }
        let (right, bottom) = (width - 1, height - 1);
        let mut body = [0; 10];
        body[..2].copy_from_slice(&x.min(right).to_be_bytes());
        body[2..4].copy_from_slice(&y.min(bottom).to_be_bytes());
        body[6..8].copy_from_slice(&right.to_be_bytes());
        body[8..].copy_from_slice(&bottom.to_be_bytes());
        self.input(MOUSE, 0x05, &body)
    }

    pub fn mouse_relative(&mut self, dx: i16, dy: i16) -> Result<(), ControlError> {
        let [a, b] = dx.to_be_bytes();
        let [c, d] = dy.to_be_bytes();
        self.input(MOUSE, 0x07, &[a, b, c, d])
    }

    /// Button numbers 1 through 5 mean left, middle, right, X1 and X2.
    pub fn mouse_button(&mut self, button: u8, pressed: bool) -> Result<(), ControlError> {
        if !(1..=5).contains(&button) {
            return Err(ControlError::InvalidInput("unknown mouse button"));
        }
        self.input(MOUSE, if pressed { 0x08 } else { 0x09 }, &[button])
    }

    /// High-resolution wheel units. One notch is 120, positive up or right.
    pub fn scroll(&mut self, vertical: i16, horizontal: i16) -> Result<(), ControlError> {
        self.session()?;
        if vertical != 0 {
            let [a, b] = vertical.to_be_bytes();
            self.input(MOUSE, 0x0a, &[a, b, a, b, 0, 0])?;
        }
        if horizontal != 0 {
            self.input(MOUSE, 0x5500_0001, &horizontal.to_be_bytes())?;
        }
        Ok(())
    }

    /// Win32 virtual key and modifier bits (Shift 1, Ctrl 2, Alt 4, Meta 8,
    /// extended scan code 16). Physical keys and text are separate operations.
    pub fn key(&mut self, vk: u16, pressed: bool, modifiers: u8) -> Result<(), ControlError> {
        if !(1..=255).contains(&vk) {
            return Err(ControlError::InvalidInput("invalid virtual key"));
        }
        let [lo, hi] = vk.to_le_bytes();
        let body = [0, lo, hi, modifiers, 0, 0];
        self.input(KEYBOARD, if pressed { 0x03 } else { 0x04 }, &body)
    }

    /// A packet never splits a UTF-8 scalar or includes zero padding.
    pub fn text(&mut self, mut text: &str) -> Result<(), ControlError> {
        self.session()?;
        if text.contains('\0') {
            return Err(ControlError::InvalidInput("embedded NUL in text"));
        }
        while !text.is_empty() {
            let (chunk, remaining) = text.split_at(text.floor_char_boundary(TEXT_LIMIT));
            self.input(KEYBOARD, 0x17, chunk.as_bytes())?;
            text = remaining;
        }
        Ok(())
    }

    pub(super) fn input(
        &mut self,
        channel: u8,
        event: u32,
        body: &[u8],
    ) -> Result<(), ControlError> {
        let mut record = [0; 8 + TEXT_LIMIT];
        let payload = record
            .get_mut(..8 + body.len())
            .ok_or(ControlError::InvalidFrame)?;
        payload[..4].copy_from_slice(&(4 + body.len() as u32).to_be_bytes());
        payload[4..8].copy_from_slice(&event.to_le_bytes());
        payload[8..].copy_from_slice(body);
        self.send(channel, INPUT, payload)
    }
}
