//! Mouse capabilities can change after the display has been attached.
use super::input::Motion;
use super::{Channel, Error, Result, u16_at, u32_at};
use std::sync::{Arc, Mutex};

const SERVER: u32 = 1;
const CLIENT: u32 = 2;

// The server forwards absolute events to the guest. Start the agent
// stream and announce only mouse support, never clipboard or transfers.
#[derive(Default)]
struct Agent {
    connected: bool,
    tokens: u32,
    pending: bool,
}
impl Agent {
    fn handle(&mut self, kind: u16, b: &[u8]) -> Result<(bool, bool)> {
        let connected = match kind {
            103 => {
                self.tokens = u32_at(b, 20)?;
                u32_at(b, 16)? != 0
            }
            107 => true,
            108 => {
                self.connected = false;
                self.pending = false;
                return Ok((false, false));
            }
            110 => {
                self.tokens = self.tokens.saturating_add(u32_at(b, 0)?);
                false
            }
            115 => {
                self.tokens = u32_at(b, 0)?;
                true
            }
            _ => return Ok((false, false)),
        };
        let start = connected && !self.connected;
        if start {
            self.connected = true;
            self.pending = true;
        }
        let announce = self.pending && self.tokens > 0;
        if announce {
            self.pending = false;
            self.tokens -= 1;
        }
        Ok((start, announce))
    }
}

fn mouse_capabilities() -> [u8; 28] {
    let mut data = [0; 28];
    data[0] = 1; // VD_AGENT_PROTOCOL (little-endian u32)
    data[4] = 6; // VD_AGENT_ANNOUNCE_CAPABILITIES
    // opaque u64 is zero
    data[16] = 8; // payload bytes
    data[20] = 1; // request the agent's capabilities
    data[24] = 1; // VD_AGENT_CAP_MOUSE_STATE
    data
}

pub(super) struct MouseNegotiation {
    pub motion: Arc<Mutex<Motion>>,
    requested: bool,
    preferred: u32,
    supported: u32,
    current: u32,
    agent: Agent,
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
            let (start, announce) = self.agent.handle(kind, b)?;
            if start {
                main.send(106, &u32::MAX.to_le_bytes()).await?;
            }
            if announce {
                main.send(107, &mouse_capabilities()).await?;
            }
            if (start || announce || kind == 108)
                && std::env::var_os("SCRCTL_SPICE_MOUSE_TRACE").is_some()
            {
                eprintln!("SPICE mouse agent start={start} announce={announce}");
            }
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
    fn agent_waits_for_credit_and_announces_once_per_connection() {
        let mut agent = Agent::default();
        let mut init = [0; 32];
        init[16] = 1;
        assert_eq!(agent.handle(103, &init).unwrap(), (true, false));
        assert_eq!(
            agent.handle(110, &1u32.to_le_bytes()).unwrap(),
            (false, true)
        );
        assert_eq!(
            agent.handle(110, &4u32.to_le_bytes()).unwrap(),
            (false, false)
        );
        assert_eq!(agent.handle(108, &[]).unwrap(), (false, false));
        assert_eq!(
            agent.handle(115, &1u32.to_le_bytes()).unwrap(),
            (true, true)
        );
        assert_eq!(agent.handle(107, &[]).unwrap(), (false, false));
        assert!(agent.handle(115, &[0]).is_err());
        let data = mouse_capabilities();
        assert_eq!(u32_at(&data, 4).unwrap(), 6);
        assert_eq!(u32_at(&data, 16).unwrap() as usize, data.len() - 20);
        assert_eq!(u32_at(&data, 24).unwrap(), 1);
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
