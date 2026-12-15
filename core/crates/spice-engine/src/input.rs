use super::*;
use wire::Writer;

/// RFB keysyms represent logical keys. SPICE inputs carry AT set 1 key
/// transitions. Explicit modifiers remain authoritative.
pub(crate) fn keycode(sym: u32, down: bool) -> Result<u32> {
    let code = match sym {
        0xff1b => 1,
        0xff08 => 14,
        0xff09 => 15,
        0xff0d => 28,
        0xffe3 => 29,
        0xffe1 => 42,
        0xffe2 => 54,
        0xffe9 => 56,
        0xffe5 => 58,
        0xffbe..=0xffc7 => sym - 0xffbe + 59,
        0xffc8 => 87,
        0xffc9 => 88,
        0xff7f => 69,
        0xff14 => 70,
        0xff50 => 0x47e0,
        0xff51 => 0x4be0,
        0xff52 => 0x48e0,
        0xff53 => 0x4de0,
        0xff54 => 0x50e0,
        0xff55 => 0x49e0,
        0xff56 => 0x51e0,
        0xff57 => 0x4fe0,
        0xff63 => 0x52e0,
        0xffff => 0x53e0,
        0xffeb | 0xffe7 => 0x5be0,
        0xffec | 0xffe8 => 0x5ce0,
        0xffea => 0x38e0,
        0xffe4 => 0x1de0,
        32 => 57,
        33..=126 => {
            let c = (sym as u8).to_ascii_lowercase();
            let mut found = None;
            for (start, row) in [
                (2, &b"1234567890-="[..]),
                (2, b"!@#$%^&*()_+"),
                (16, b"qwertyuiop[]"),
                (26, b"{}"),
                (30, b"asdfghjkl;'\x60"),
                (39, b":\"~"),
                (43, b"\\zxcvbnm,./"),
                (43, b"|"),
                (51, b"<>?"),
            ] {
                if let Some(i) = row.iter().position(|v| *v == c) {
                    found = Some(start + i as u32);
                    break;
                }
            }
            found.ok_or(Error::Input)?
        }
        _ => return Err(Error::Input),
    };
    Ok(if down {
        code
    } else {
        code | if code > 255 { 0x8000 } else { 0x80 }
    })
}
pub(crate) fn needs_shift(sym: u32) -> bool {
    sym < 128
        && ((sym as u8).is_ascii_uppercase() || b"~!@#$%^&*()_+{}|:\"<>?".contains(&(sym as u8)))
}

pub(crate) enum Input {
    Key(bool, u32, bool),
    Pointer(u8, u16, u16),
    Relative(u8, i32, i32, i32),
    Wheel(i32, i32, u16, u16),
}
// SPICE server mode expects deltas. Seed the first movement from the
// visible guest cursor. Never feed delayed cursor echoes into a drag.
#[derive(Default)]
pub(super) struct Motion {
    pub absolute: bool,
    origin: Option<(u16, u16)>,
    last: Option<(u16, u16)>,
}
impl Motion {
    pub fn set_mode(&mut self, absolute: bool) {
        if self.absolute != absolute {
            self.absolute = absolute;
            self.origin = None;
            self.last = None;
        }
    }
    pub fn observe(&mut self, position: Option<(u16, u16)>) {
        if !self.absolute && self.last.is_none() {
            self.origin = position;
        }
    }
    fn target(&mut self, x: u16, y: u16) -> Option<(bool, i32, i32)> {
        let prev = self.last.replace((x, y)).or(self.origin);
        if prev == Some((x, y)) {
            return None;
        }
        if self.absolute {
            Some((true, x.into(), y.into()))
        } else {
            let (px, py) = prev?;
            Some((
                false,
                i32::from(x) - i32::from(px),
                i32::from(y) - i32::from(py),
            ))
        }
    }
}
struct Pointer {
    desktop: Arc<Mutex<desktop::Desktop>>,
    motion: Arc<Mutex<Motion>>,
    buttons: u8,
}
impl Pointer {
    async fn button(&mut self, io: &Writer, index: u8, pressed: bool) -> Result<()> {
        let bit = 1 << (index - 1);
        if pressed {
            self.buttons |= bit;
        } else {
            self.buttons &= !bit;
        }
        io.send(if pressed { 113 } else { 114 }, &[index, self.buttons, 0])
            .await
    }
    async fn position(&mut self, io: &Writer, x: u16, y: u16) -> Result<()> {
        let movement = self.motion.lock().map_err(|_| Error::Closed)?.target(x, y);
        let Some((absolute, x, y)) = movement else {
            return Ok(());
        };
        if absolute {
            let local = self
                .desktop
                .lock()
                .map_err(|_| Error::Closed)?
                .pointer(x as u16, y as u16);
            if let Some((channel, lx, ly)) = local {
                self.movement(io, Some(channel), lx.into(), ly.into())
                    .await?;
            }
            Ok(())
        } else {
            self.movement(io, None, x, y).await
        }
    }
    async fn movement(&self, io: &Writer, absolute: Option<u8>, x: i32, y: i32) -> Result<()> {
        let mut packet = [0u8; 11];
        packet[8] = self.buttons;
        packet[..4].copy_from_slice(&x.to_le_bytes());
        packet[4..8].copy_from_slice(&y.to_le_bytes());
        if let Some(id) = absolute {
            packet[10] = id;
            io.send(112, &packet).await
        } else {
            io.send(111, &packet[..10]).await
        }
    }
    async fn buttons(&mut self, io: &Writer, mask: u8) -> Result<()> {
        for i in 0..5 {
            let bit = 1 << i;
            if (self.buttons ^ mask) & bit != 0 {
                self.button(io, i + 1, mask & bit != 0).await?;
            }
        }
        Ok(())
    }
    async fn wheel(&mut self, io: &Writer, steps: i32) -> Result<()> {
        let index = if steps > 0 { 5 } else { 4 };
        for _ in 0..steps.unsigned_abs() {
            self.button(io, index, true).await?;
            self.button(io, index, false).await?;
        }
        Ok(())
    }
}
pub(crate) async fn run(
    mut channel: Channel,
    mut rx: mpsc::Receiver<Input>,
    motion: Arc<Mutex<Motion>>,
    desktop: Arc<Mutex<desktop::Desktop>>,
) -> Result<()> {
    let io = channel.writer.clone();
    let mut ptr = Pointer {
        motion,
        desktop,
        buttons: 0,
    };
    let reader = async {
        loop {
            match channel.next().await?.0 {
                101 | 102 | 111 => (),
                id => return Err(Error::Unsupported(id)),
            }
        }
    };
    let sender = async {
        let mut synthetic_shift = None;
        let mut physical_shift = 0u8;
        while let Some(input) = rx.recv().await {
            match input {
                Input::Key(down, code, shifted) => {
                    // Mobile text entry can give us a shifted US keysym
                    // without a physical modifier event.
                    let key = code & !0x80;
                    if key == 42 || key == 54 {
                        let bit = if key == 42 { 1 } else { 2 };
                        if down {
                            physical_shift |= bit;
                        } else {
                            physical_shift &= !bit;
                        }
                    }
                    if down && shifted && physical_shift == 0 && synthetic_shift.is_none() {
                        io.send(101, &42u32.to_le_bytes()).await?;
                        synthetic_shift = Some(key);
                    }
                    io.send(if down { 101 } else { 102 }, &code.to_le_bytes())
                        .await?;
                    if !down && synthetic_shift == Some(key) {
                        synthetic_shift = None;
                        if physical_shift & 1 == 0 {
                            io.send(102, &170u32.to_le_bytes()).await?;
                        }
                    }
                }
                Input::Pointer(mask, x, y) => {
                    ptr.position(&io, x, y).await?;
                    ptr.buttons(&io, mask).await?;
                }
                Input::Relative(mask, dx, dy, wheel) => {
                    let absolute = ptr.motion.lock().map_err(|_| Error::Closed)?.absolute;
                    if absolute {
                        // Late events after renegotiation may only release buttons.
                        ptr.buttons(&io, mask & ptr.buttons).await?;
                        continue;
                    }
                    if dx != 0 || dy != 0 {
                        ptr.movement(&io, None, dx, dy).await?;
                    }
                    ptr.buttons(&io, mask).await?;
                    ptr.wheel(&io, wheel).await?;
                }
                Input::Wheel(horizontal, vertical, x, y) => {
                    ptr.position(&io, x, y).await?;
                    ptr.wheel(&io, vertical).await?;
                    // SPICE buttons 6/7 are back/forward. Applications that
                    // support Shift+wheel can still scroll horizontally.
                    if horizontal != 0 {
                        let borrow_shift = physical_shift == 0 && synthetic_shift.is_none();
                        if borrow_shift {
                            io.send(101, &42u32.to_le_bytes()).await?;
                        }
                        ptr.wheel(&io, horizontal).await?;
                        if borrow_shift {
                            io.send(102, &170u32.to_le_bytes()).await?;
                        }
                    }
                }
            }
        }
        Err(Error::Closed)
    };
    tokio::select! {r=reader=>r,r=sender=>r}
}
#[test]
fn scan_codes() {
    for c in 32..=126 {
        assert!(keycode(c, true).is_ok());
    }
    assert_eq!(keycode(0xff51, false).unwrap(), 0xcbe0);
    assert_eq!(keycode(65, true).unwrap(), 30);
    assert!(needs_shift(65) && needs_shift(33) && !needs_shift(97));
    assert_eq!(keycode(98, false).unwrap(), 176);
    assert!(keycode(0x1001234, true).is_err());
}

#[test]
fn relative_origin_and_mode_switch() {
    let mut motion = Motion::default();
    motion.observe(Some((300, 200)));
    assert_eq!(motion.target(250, 220), Some((false, -50, 20)));
    motion.observe(Some((290, 205)));
    assert_eq!(motion.target(260, 220), Some((false, 10, 0)));
    motion.set_mode(true);
    assert_eq!(motion.target(260, 220), Some((true, 260, 220)));
    assert_eq!(motion.target(260, 220), None);
    motion.set_mode(false);
    assert_eq!(motion.target(260, 220), None);
    assert_eq!(motion.target(272, 232), Some((false, 12, 12)));
}
