//! Mouse capabilities can change after the display has been attached.
use super::input::Motion;
use super::{Channel, Error, Result, u16_at, u32_at};
use std::sync::{Arc, Mutex};

const SERVER: u32 = 1;
const CLIENT: u32 = 2;

use super::agent::Agent;

pub(super) struct MouseNegotiation {
    pub motion: Arc<Mutex<Motion>>,
    requested: bool,
    preferred: u32,
    supported: u32,
    current: u32,
    pub agent: Agent,
    view_only: bool,
}

impl MouseNegotiation {
    pub fn new(view_only: bool) -> Self {
        Self {
            motion: Default::default(),
            requested: false,
            supported: 0,
            current: 0,
            preferred: if std::env::var_os("SCRCTL_SPICE_RELATIVE_MOUSE").as_deref()
                == Some(std::ffi::OsStr::new("1"))
            {
                SERVER
            } else {
                CLIENT
            },
            agent: Agent::default(),
            view_only,
        }
    }

    // Only use absolute packets after the server acknowledges the switch.
    fn update(&mut self, supported: u32, current: u32) -> Result<bool> {
        if !matches!(current, SERVER | CLIENT) {
            return Err(Error::Protocol);
        }
        self.current = current;
        self.supported = supported;
        self.motion
            .lock()
            .map_err(|_| Error::Closed)?
            .set_mode(current == CLIENT);
        let want = !self.view_only && current != self.preferred && supported & self.preferred != 0;
        let request = want && !self.requested;
        self.requested = want;
        if std::env::var_os("SCRCTL_SPICE_MOUSE_TRACE").is_some() {
            eprintln!(
                "SPICE mouse supported={supported} current={current} preferred={} request={request}",
                self.preferred
            );
        }
        Ok(request)
    }

    pub fn event(&self) -> super::Event {
        super::Event::MouseMode {
            absolute: self.current == CLIENT,
            can_absolute: self.supported & CLIENT != 0,
            can_relative: self.supported & SERVER != 0,
        }
    }

    pub fn select(&mut self, absolute: bool) -> Option<u16> {
        let mode = if absolute { CLIENT } else { SERVER };
        if self.view_only || self.supported & mode == 0 {
            return None;
        }
        self.preferred = mode;
        self.requested = self.current != mode;
        self.requested.then_some(mode as u16)
    }

    pub async fn handle(&mut self, main: &Channel, kind: u16, b: &[u8]) -> Result<()> {
        let request = match kind {
            103 => self.update(u32_at(b, 8)?, u32_at(b, 12)?)?,
            105 => self.update(u16_at(b, 0)?.into(), u16_at(b, 2)?.into())?,
            104 | 106..=110 | 113 | 115..=118 => false,
            _ => return Err(Error::Unsupported(kind)),
        };
        if request {
            main.send(105, &(self.preferred as u16).to_le_bytes())
                .await?;
        }
        if !self.view_only {
            let old = self.agent.status();
            self.agent.handle(kind, b)?;
            self.flush(&main.writer).await?;
            let status = self.agent.status();
            if old != status && std::env::var_os("SCRCTL_SPICE_MOUSE_TRACE").is_some() {
                eprintln!("SPICE agent {status:?}");
            }
        }
        Ok(())
    }

    pub async fn flush(&mut self, writer: &super::wire::Writer) -> Result<()> {
        while let Some((kind, data)) = self.agent.next_packet() {
            writer.send(kind, &data).await?;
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
        mouse.preferred = CLIENT;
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

    #[test]
    fn relative_override_also_waits_for_server_confirmation() {
        let mut mouse = MouseNegotiation::new(false);
        mouse.preferred = SERVER;
        assert!(mouse.update(SERVER | CLIENT, CLIENT).unwrap());
        assert!(mouse.motion.lock().unwrap().absolute);
        assert!(!mouse.update(SERVER | CLIENT, SERVER).unwrap());
        assert!(!mouse.motion.lock().unwrap().absolute);
    }

    #[test]
    fn manual_switch_preserves_actual_mode_until_ack() {
        let mut m = MouseNegotiation::new(false);
        m.preferred = CLIENT;
        m.update(3, CLIENT).unwrap();
        assert_eq!(m.select(false), Some(1));
        assert!(m.motion.lock().unwrap().absolute);
        assert!(!m.update(3, SERVER).unwrap());
        assert!(!m.motion.lock().unwrap().absolute);
        assert_eq!(m.select(true), Some(2));
        assert!(!m.update(3, CLIENT).unwrap());
        assert!(m.update(SERVER, SERVER).is_ok());
        assert_eq!(m.select(true), None);
        assert!(!m.motion.lock().unwrap().absolute);
    }
}
