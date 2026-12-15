//! Input for the explicitly interactive, authenticated viewer. Only fixed-size
//! records on the launcher's private stdin after the account handshake.
use rfb_engine::apple_input::keysym_to_apple_keycode;
use rfb_engine::session::{Session, SessionError};
use std::io::Read;
use tokio::sync::mpsc;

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

pub fn listen(
    mut source: impl Read + Send + 'static,
    control: Option<(u16, u16)>,
) -> mpsc::Receiver<Input> {
    let (tx, rx) = mpsc::channel(64);
    // An OS thread keeps partial reads intact across tokio::select! cancellation.
    std::thread::spawn(move || {
        let (width, height) = control.unwrap_or_default();
        let mut record = [0; 8];
        while source.read_exact(&mut record).is_ok() {
            let Some(event) = parse(record, width, height) else {
                break;
            };
            if control.is_none() && event != Input::PictureLoss {
                break;
            }
            if tx.blocking_send(event).is_err() {
                break;
            }
        }
    });
    rx
}

#[derive(Default)]
pub struct Held {
    keys: Vec<u32>,
    pointer: Option<(u16, u16)>,
}

impl Held {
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
            Input::Release => self.release(session).await?,
            Input::Ignore | Input::PictureLoss => {}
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn feedback_only_pipe_never_delivers_input() {
        let data = [[4, 0, 0, 0, 0, 0, 0, 0], [2, 1, 0, 0, 0, 0, 0, 0]].concat();
        let mut rx = listen(std::io::Cursor::new(data), None);
        assert_eq!(rx.blocking_recv(), Some(Input::PictureLoss));
        assert_eq!(rx.blocking_recv(), None);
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
