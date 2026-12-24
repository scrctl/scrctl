//! Input for the explicitly interactive, authenticated viewer. Eight-byte
//! headers with bounded UTF-8 text for one session.
use crate::apple_input::keysym_to_apple_keycode;
use crate::session::{Session, SessionError};
use std::io::Read;
use std::time::Duration;
use tokio::time::Instant;

#[derive(Debug, PartialEq)]
pub enum Input {
    Pointer {
        buttons: u8,
        x: u16,
        y: u16,
        dx: i32,
        dy: i32,
    },
    Key {
        down: bool,
        symbol: u32,
    },
    Release,
    PictureLoss,
    Refresh,
    Orientation(bool),
    Resize(u16, u16),
    Desktop(u16, u16),
    DecodedStrip(u16),
    Paste(String),
    Sharing(u32),
    RequestClipboard(u32),
    Clipboard {
        generation: u32,
        explicit: bool,
        text: String,
    },
    Ignore,
}

fn symbol(code: u16) -> Option<u32> {
    // Use the same physical ANSI positions as normal Apple sessions.
    // Shift is a separate transition, including for punctuation.
    b"abcdefghijklmnopqrstuvwxyz0123456789 -=[]\\;',./\x60"
        .iter()
        .copied()
        .map(u32::from)
        .chain([0xff0d])
        .chain(0xff08..=0xffff)
        .find(|&key| keysym_to_apple_keycode(key) == Some(code))
}

fn parse(record: [u8; 8], width: u16, height: u16) -> Option<Input> {
    let [kind, flags, a, b, c, d, u, v] = record;
    let x = u16::from_be_bytes([a, b]);
    let y = u16::from_be_bytes([c, d]);
    let dx = i32::from(u as i8);
    let dy = i32::from(v as i8);
    match kind {
        1 if flags <= 7 && x < width && y < height && dx.abs() <= 32 && dy.abs() <= 32 => {
            Some(Input::Pointer {
                buttons: flags,
                x,
                y,
                dx,
                dy,
            })
        }
        2 if flags <= 1 && record[4..] == [0; 4] => {
            Some(symbol(x).map_or(Input::Ignore, |symbol| Input::Key {
                down: flags != 0,
                symbol,
            }))
        }
        4 if record[1..] == [0; 7] => Some(Input::PictureLoss),
        3 if record[1..] == [0; 7] => Some(Input::Release),
        _ => None,
    }
}

// Session input record. Generation zero disables sharing. Nonzero
// generations are issued only by a foreground controlling window.
pub const MAX_TEXT: usize = 4088;

/// Accept exactly one complete input record. Never borrow bytes from another event.
pub fn parse_record(mut data: &[u8], size: (u16, u16)) -> Option<Input> {
    if data == [10, 0, 0, 0, 0, 0, 0, 0] {
        return Some(Input::Refresh);
    }
    if let [8, portrait @ 0..=1, 0, 0, 0, 0, 0, 0] = data {
        return Some(Input::Orientation(*portrait == 1));
    }
    // Local decoder report only. Never send a resize for this record.
    if let [11, 0, a, b, c, d, 0, 0] = data {
        let w = u16::from_be_bytes([*a, *b]);
        let h = u16::from_be_bytes([*c, *d]);
        return ((1..=2160).contains(&w.min(h)) && w.max(h) <= 3840)
            .then_some(Input::Desktop(w, h));
    }
    if let [9, 0, a, b, c, d, 0, 0] = data {
        let w = u16::from_be_bytes([*a, *b]);
        let h = u16::from_be_bytes([*c, *d]);
        return (w.min(h) >= 320
            && w.max(h) <= 2560
            && w % 2 == 0
            && h % 2 == 0
            && u32::from(w) * u32::from(h) <= 3_145_728)
            .then_some(Input::Resize(w, h));
    }
    let event = read_event(&mut data, Some(size))?;
    data.is_empty().then_some(event)
}

pub fn read_event(source: &mut impl Read, control: Option<(u16, u16)>) -> Option<Input> {
    let mut record = [0; 8];
    source.read_exact(&mut record).ok()?;
    if record[..6] == [7, 0, 0, 0, 0, 0] {
        return Some(Input::DecodedStrip(u16::from_be_bytes([
            record[6], record[7],
        ])));
    }
    let Some((width, height)) = control else {
        return (record == [4, 0, 0, 0, 0, 0, 0, 0]).then_some(Input::PictureLoss);
    };
    let paste = record[0] == 6 && record[1..6] == [0; 5];
    if paste || (record[0] == 5 && record[1] <= 1) {
        let explicit = record[1] == 1;
        let generation = u32::from_be_bytes(record[2..6].try_into().ok()?);
        let len = usize::from(u16::from_be_bytes([record[6], record[7]]));
        if len == 0 && !paste {
            return if explicit {
                (generation != 0).then_some(Input::RequestClipboard(generation))
            } else {
                Some(Input::Sharing(generation))
            };
        }
        if len == 0 || len > MAX_TEXT || (!paste && generation == 0) {
            return None;
        }
        let mut bytes = vec![0; len];
        source.read_exact(&mut bytes).ok()?;
        let text = String::from_utf8(bytes).ok()?;
        if text.contains('\0') {
            return None;
        }
        if paste {
            return Some(Input::Paste(text));
        }
        return Some(Input::Clipboard {
            generation,
            explicit,
            text,
        });
    }
    parse(record, width, height)
}

#[derive(Default)]
pub struct Held {
    keys: Vec<u32>,
    pointer: Option<(u16, u16)>,
    pub sharing: u32,
}

impl Held {
    #[cfg(feature = "portable-media")]
    pub(super) fn idle(&self) -> bool {
        self.keys.is_empty() && self.pointer.is_none()
    }

    pub async fn send(&mut self, session: &Session, event: Input) -> Result<(), SessionError> {
        match event {
            Input::Pointer {
                buttons,
                x,
                y,
                dx,
                dy,
            } => {
                self.pointer = (buttons != 0).then_some((x, y));
                if dx == 0 && dy == 0 {
                    session.send_pointer(buttons, x, y).await?;
                } else {
                    session
                        .send_scroll_with_buttons(buttons, x, y, dx, dy)
                        .await?;
                }
            }
            Input::Key { down, symbol } => {
                if down {
                    if !self.keys.contains(&symbol) {
                        self.keys.push(symbol);
                    }
                } else if let Some(index) = self.keys.iter().position(|&k| k == symbol) {
                    self.keys.remove(index);
                } else {
                    return Ok(());
                }
                session.send_key(down, symbol).await?;
            }
            Input::Sharing(generation) => {
                if self.sharing != generation {
                    session.set_clipboard_sharing(generation != 0).await?;
                    self.sharing = generation;
                }
            }
            Input::RequestClipboard(generation) => {
                if generation != 0 && generation == self.sharing {
                    session.request_clipboard().await?;
                }
            }
            Input::Clipboard {
                generation,
                explicit,
                text,
            } => {
                if generation != 0 && generation == self.sharing {
                    match session.send_clipboard(&text, !explicit).await {
                        Ok(()) | Err(SessionError::InvalidInput(_)) => {}
                        Err(e) => return Err(e),
                    }
                }
            }
            Input::Paste(text) => {
                // One explicit commit, independent of bidirectional sharing.
                if self.keys.is_empty() && self.pointer.is_none() {
                    session.paste_apple_text(&text).await?;
                }
            }
            Input::Release => self.release(session).await?,
            Input::Orientation(_)
            | Input::Desktop(_, _)
            | Input::Resize(_, _)
            | Input::Ignore
            | Input::Refresh
            | Input::PictureLoss
            | Input::DecodedStrip(_) => {}
        }
        Ok(())
    }

    pub async fn release(&mut self, session: &Session) -> Result<(), SessionError> {
        if let Some((x, y)) = self.pointer.take() {
            session.send_pointer(0, x, y).await?;
        }
        while let Some(symbol) = self.keys.pop() {
            session.send_key(false, symbol).await?;
        }
        Ok(())
    }
}

/// One pending PLI across a burst. A second loss after a successful
/// refresh may still be inside the previous 250 ms pacing interval.
pub struct PictureLossPacer {
    pub next: Instant,
    pub pending: bool,
}

impl PictureLossPacer {
    pub fn new(now: Instant) -> Self {
        Self {
            next: now,
            pending: false,
        }
    }

    pub fn request(&mut self) {
        self.pending = true;
    }

    pub fn take_due(&mut self, now: Instant) -> bool {
        if !self.pending || now < self.next {
            return false;
        }
        self.pending = false;
        self.next = now + Duration::from_millis(250);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_refresh_is_distinct_from_loss() {
        let size = (1920, 1080);
        assert_eq!(
            parse_record(&[10, 0, 0, 0, 0, 0, 0, 0], size),
            Some(Input::Refresh)
        );
        assert_eq!(parse_record(&[10, 0, 0, 0, 0, 0, 0, 1], size), None);
        assert_eq!(
            parse_record(&[11, 0, 6, 64, 4, 192, 0, 0], size),
            Some(Input::Desktop(1600, 1216))
        );
        assert_eq!(parse_record(&[11, 0, 0, 0, 4, 192, 0, 0], size), None);
        assert_eq!(
            parse_record(&[4, 0, 0, 0, 0, 0, 0, 0], size),
            Some(Input::PictureLoss)
        );
    }

    #[test]
    fn paste_is_a_single_control_only_utf8_commit() {
        let size = (1920, 1080);
        let mut msg = vec![6, 0, 0, 0, 0, 0, 0, 7];
        assert!(parse_record(&msg, size).is_none());
        msg.extend_from_slice("中🍎".as_bytes());
        assert!(read_event(&mut msg.as_slice(), None).is_none());
        assert_eq!(parse_record(&msg, size), Some(Input::Paste("中🍎".into())));
        for i in [1, 5, 7, 8] {
            let mut bad = msg.clone();
            bad[i] = 1;
            assert!(parse_record(&bad, size).is_none());
        }
        assert!(parse_record(&[6, 0, 0, 0, 0, 0, 0, 0], size).is_none());
        assert!(parse_record(&[6, 0, 0, 0, 0, 0, 0, 1, 0], size).is_none());
    }

    #[test]
    fn rejects_partial_or_concatenated_records() {
        let size = (1280, 720);
        assert!(parse_record(&[3, 0, 0], size).is_none());
        assert!(parse_record(&[3, 0, 0, 0, 0, 0, 0, 0, 0], size).is_none());
        assert_eq!(
            parse_record(&[3, 0, 0, 0, 0, 0, 0, 0], size),
            Some(Input::Release)
        );
    }
    #[test]
    fn clipboard_requires_control_and_a_complete_bounded_utf8_record() {
        let text = "文本🍎";
        let mut msg = vec![5, 0, 0, 0, 0, 9, 0, text.len() as u8];
        msg.extend_from_slice(text.as_bytes());
        let control = Some((1280, 720));
        assert!(read_event(&mut msg.as_slice(), None).is_none());
        assert_eq!(
            read_event(&mut msg.as_slice(), control),
            Some(Input::Clipboard {
                generation: 9,
                explicit: false,
                text: text.into()
            })
        );
        for end in 0..msg.len() {
            assert!(read_event(&mut &msg[..end], control).is_none());
        }
        for data in [
            vec![5, 0, 0, 0, 0, 0, 0, 1, 65],
            vec![5, 0, 0, 0, 0, 9, 0, 1, 255],
            vec![5, 0, 0, 0, 0, 9, 0, 1, 0],
            vec![5, 0, 0, 0, 0, 9, 255, 255],
        ] {
            assert!(read_event(&mut data.as_slice(), control).is_none());
        }
        let mut wire = &b"\x05\0\0\0\0\x09\0\0\x05\0\0\0\0\0\0\0"[..];
        assert_eq!(read_event(&mut wire, control), Some(Input::Sharing(9)));
        assert_eq!(read_event(&mut wire, control), Some(Input::Sharing(0)));
    }

    #[test]
    fn manual_copy_and_send_require_control_and_a_nonzero_generation() {
        let control = Some((1280, 720));
        let request = [5, 1, 0, 0, 0, 9, 0, 0];
        assert_eq!(
            read_event(&mut request.as_slice(), control),
            Some(Input::RequestClipboard(9))
        );
        assert_eq!(read_event(&mut request.as_slice(), None), None);
        for invalid in [[5, 1, 0, 0, 0, 0, 0, 0], [5, 2, 0, 0, 0, 9, 0, 0]] {
            assert_eq!(read_event(&mut invalid.as_slice(), control), None);
        }
        let manual = [5, 1, 0, 0, 0, 9, 0, 1, b'x'];
        assert_eq!(read_event(&mut manual.as_slice(), None), None);
        assert_eq!(
            read_event(&mut manual.as_slice(), control),
            Some(Input::Clipboard {
                generation: 9,
                explicit: true,
                text: "x".into()
            })
        );
    }

    #[test]
    fn feedback_only_pipe_never_delivers_input() {
        let data = [[4, 0, 0, 0, 0, 0, 0, 0], [2, 1, 0, 0, 0, 0, 0, 0]].concat();
        let mut source = data.as_slice();
        assert_eq!(read_event(&mut source, None), Some(Input::PictureLoss));
        assert_eq!(read_event(&mut source, None), None);
        assert_eq!(parse([4, 1, 0, 0, 0, 0, 0, 0], 0, 0), None);
    }

    #[test]
    fn event_limits_and_wheel_sign() {
        assert_eq!(
            parse([1, 5, 14, 255, 8, 111, 255, 2], 3840, 2160),
            Some(Input::Pointer {
                buttons: 5,
                x: 3839,
                y: 2159,
                dx: -1,
                dy: 2
            })
        );
        for bad in [
            [1, 0, 15, 0, 0, 0, 0, 0],
            [1, 0, 0, 0, 8, 112, 0, 0],
            [1, 8, 0, 0, 0, 0, 0, 0],
            [1, 0, 0, 0, 0, 0, 128, 0],
            [2, 2, 0, 0, 0, 0, 0, 0],
            [3, 0, 0, 0, 0, 0, 0, 1],
        ] {
            assert_eq!(parse(bad, 3840, 2160), None);
        }
        assert_eq!(
            parse([3, 0, 0, 0, 0, 0, 0, 0], 1280, 720),
            Some(Input::Release)
        );
    }

    #[test]
    fn physical_key_map_does_not_inject_shift() {
        for (code, key) in [
            (0, 97),
            (18, 49),
            (36, 0xff0d),
            (55, 0xffe7),
            (56, 0xffe1),
            (123, 0xff51),
        ] {
            assert_eq!(symbol(code), Some(key));
        }
        assert_eq!(symbol(0xffff), None);
    }
}
