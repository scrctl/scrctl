//! Mouse capabilities can change after the display has been attached.
use super::input::Motion;
use super::{Channel, Error, Result, u16_at, u32_at};
use std::sync::{Arc, Mutex};

const SERVER: u32 = 1;
const CLIENT: u32 = 2;

pub(super) struct MouseNegotiation {
    pub motion: Arc<Mutex<Motion>>,
    requested: bool,
    view_only: bool,
}

impl MouseNegotiation {
    pub fn new(view_only: bool) -> Self {
        Self {
            motion: Default::default(),
            requested: false,
            view_only,
        }
    }

    // Only use absolute packets after the server acknowledges the switch.
    fn update(&mut self, supported: u32, current: u32) -> Result<bool> {
        if !matches!(current, SERVER | CLIENT) {
            return Err(Error::Protocol);
        }
        self.motion
            .lock()
            .map_err(|_| Error::Closed)?
            .set_mode(current == CLIENT);
        let want = !self.view_only && current == SERVER && supported & CLIENT != 0;
        let request = want && !self.requested;
        self.requested = want;
        if std::env::var_os("SCRCTL_SPICE_MOUSE_TRACE").is_some() {
            eprintln!(
                "SPICE mouse supported={supported} current={current} request_client={request}"
            );
        }
        Ok(request)
    }

    pub async fn handle(&mut self, main: &Channel, kind: u16, b: &[u8]) -> Result<()> {
        let request = match kind {
            103 => self.update(u32_at(b, 8)?, u32_at(b, 12)?)?,
            105 => self.update(u16_at(b, 0)?.into(), u16_at(b, 2)?.into())?,
            104 | 106..=110 | 113 | 115..=118 => false,
            _ => return Err(Error::Unsupported(kind)),
        };
        if request {
            main.send(105, &(CLIENT as u16).to_le_bytes()).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_tablet_waits_for_ack_and_rearms_on_disconnect() {
        let mut mouse = MouseNegotiation::new(false);
        assert!(!mouse.update(SERVER, SERVER).unwrap());
        assert!(mouse.update(SERVER | CLIENT, SERVER).unwrap());
        assert!(!mouse.update(SERVER | CLIENT, SERVER).unwrap());
        assert!(!mouse.motion.lock().unwrap().absolute);
        assert!(!mouse.update(SERVER | CLIENT, CLIENT).unwrap());
        assert!(mouse.motion.lock().unwrap().absolute);
        assert!(!mouse.update(SERVER, SERVER).unwrap());
        assert!(!mouse.motion.lock().unwrap().absolute);
        assert!(mouse.update(SERVER | CLIENT, SERVER).unwrap());
        assert!(
            !MouseNegotiation::new(true)
                .update(SERVER | CLIENT, SERVER)
                .unwrap()
        );
    }
}
