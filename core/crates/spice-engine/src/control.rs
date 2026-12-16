//! Session control is serialized with agent messages. Display changes,
//! including those made by another client, arrive on the display channel.
use super::{Error, Event, Result, Session, agent::Agent};
use std::{sync::Mutex, time::Duration};
use tokio::sync::oneshot;

pub(super) enum Command {
    Upload(super::transfer::Command),
    Sharing(bool),
    Send(String, bool),
    Request,
    Resize(u16, u16),
}

pub(super) type Request = (Command, oneshot::Sender<Result<bool>>);

type PendingResize = ((u16, u16), oneshot::Sender<Result<bool>>);

#[derive(Default)]
struct State {
    disabled: bool,
    multiple: bool,
    enabled: bool,
    pending: Option<PendingResize>,
}

impl State {
    fn can_resize(&self) -> bool {
        self.enabled && !self.multiple && !self.disabled
    }
    fn finish(&mut self, ok: bool) {
        if let Some((_, reply)) = self.pending.take() {
            let _ = reply.send(Ok(ok));
        }
    }
}

#[derive(Default)]
pub(super) struct Control(Mutex<State>);

impl Control {
    pub(super) fn update(&self, agent: &mut Agent) -> Result<()> {
        let mut state = self.0.lock().map_err(|_| Error::Closed)?;
        state.enabled = agent.status().resize;
        if !state.can_resize() || agent.take_resize_reply() == Some(false) {
            state.finish(false);
        }
        Ok(())
    }

    pub(super) fn prune_resize(&self, agent: &mut Agent) -> Result<()> {
        let mut state = self.0.lock().map_err(|_| Error::Closed)?;
        if !state.can_resize() || !state.pending.as_ref().is_some_and(|(_, r)| !r.is_closed()) {
            state.finish(false);
            agent.cancel_resize();
        }
        Ok(())
    }
    pub(super) fn display(&self, events: &[Event]) -> Result<()> {
        // Desktop publishes Resized followed by Layout for each geometry change.
        // The combined width of two heads may happen to match a pending request.
        let Some((size, heads)) = events.iter().find_map(|event| match event {
            Event::Layout(w, h, heads) if *w != 0 && *h != 0 => Some(((*w, *h), heads)),
            _ => None,
        }) else {
            return Ok(());
        };
        let mut state = self.0.lock().map_err(|_| Error::Closed)?;
        state.multiple = heads.len() != 1 || heads[0].id != 0;
        if !state.can_resize() {
            state.finish(false);
        } else if state
            .pending
            .as_ref()
            .is_some_and(|(target, _)| *target == size)
        {
            state.finish(true);
        }
        Ok(())
    }

    pub(super) fn close(&self) {
        if let Ok(mut state) = self.0.lock() {
            state.disabled = true;
            state.finish(false);
        }
    }

    pub(super) fn apply(&self, agent: &mut Agent, (command, reply): Request) {
        if reply.is_closed() {
            return;
        }
        let result = match command {
            Command::Upload(cmd) => return agent.upload(cmd, reply),
            Command::Sharing(enabled) => agent.set_sharing(enabled).map(|_| true),
            Command::Send(text, automatic) => agent.send_clipboard(&text, automatic).map(|_| true),
            Command::Request => agent.request_clipboard(),
            Command::Resize(w, h) => {
                let Ok(mut state) = self.0.lock() else {
                    let _ = reply.send(Err(Error::Closed));
                    return;
                };
                if !state.can_resize()
                    || state.pending.as_ref().is_some_and(|(_, r)| !r.is_closed())
                {
                    Ok(false)
                } else {
                    match agent.resize(w, h) {
                        Ok(()) => {
                            state.pending = Some(((w, h), reply));
                            return;
                        }
                        Err(e) => Err(e),
                    }
                }
            }
        };
        let _ = reply.send(result);
    }
}

impl Session {
    async fn agent_request(&self, cmd: Command) -> Result<bool> {
        if self.input.is_none() {
            return Err(Error::Input);
        }
        let (tx, rx) = oneshot::channel();
        tokio::time::timeout(Duration::from_secs(6), async {
            self.agent_commands
                .send((cmd, tx))
                .await
                .map_err(|_| Error::Closed)?;
            rx.await.map_err(|_| Error::Closed)?
        })
        .await
        .map_err(|_| Error::Timeout)?
    }

    pub async fn set_clipboard_sharing(&self, enabled: bool) -> Result<()> {
        if !enabled && self.input.is_none() {
            return Ok(());
        }
        self.agent_request(Command::Sharing(enabled))
            .await
            .map(|_| ())
    }

    pub async fn request_clipboard(&self) -> Result<bool> {
        self.agent_request(Command::Request).await
    }

    pub async fn send_clipboard(&self, text: String, automatic: bool) -> Result<()> {
        if text.len() > 1024 * 1024 {
            return Err(Error::Input);
        }
        self.agent_request(Command::Send(text, automatic))
            .await
            .map(|_| ())
    }

    pub fn supports_desktop_resize(&self) -> bool {
        self.input.is_some() && self.control.0.lock().is_ok_and(|s| s.can_resize())
    }

    pub async fn set_desktop_size(&self, width: u16, height: u16) -> Result<bool> {
        {
            let desktop = self.display.lock().map_err(|_| Error::Closed)?;
            if !self.supports_desktop_resize() {
                return Ok(false);
            }
            if desktop.size() == Some((width, height)) {
                return Ok(true);
            }
        }
        match self.agent_request(Command::Resize(width, height)).await {
            Err(Error::Timeout) => Ok(false),
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Rect, Screen};

    fn head(id: u32, x: u16, width: u16) -> Screen {
        Screen {
            id,
            rect: Rect {
                x,
                y: 0,
                width,
                height: 720,
            },
            flags: 0,
        }
    }

    fn request(control: &Control) -> oneshot::Receiver<Result<bool>> {
        let (tx, rx) = oneshot::channel();
        let mut state = control.0.lock().unwrap();
        state.enabled = true;
        state.pending = Some(((1280, 720), tx));
        rx
    }

    #[test]
    fn aggregate_size_cannot_acknowledge_a_single_monitor_resize() {
        let control = Control::default();
        for screens in [
            vec![head(0, 0, 640), head(1, 640, 640)],
            vec![head(1, 0, 1280)],
            vec![],
        ] {
            let mut rx = request(&control);
            control
                .display(&[Event::Resized(1280, 720), Event::Layout(1280, 720, screens)])
                .unwrap();
            assert!(!rx.try_recv().unwrap().unwrap());
            assert!(!control.0.lock().unwrap().can_resize());
        }
        control
            .display(&[Event::Layout(1280, 720, vec![head(0, 0, 1280)])])
            .unwrap();
        assert!(control.0.lock().unwrap().can_resize());
    }

    #[test]
    fn temporary_surface_loss_waits_for_the_replacement_layout() {
        let control = Control::default();
        let mut rx = request(&control);
        control
            .display(&[Event::Resized(0, 0), Event::Layout(0, 0, vec![])])
            .unwrap();
        control.display(&[Event::Resized(1280, 720)]).unwrap();
        control
            .display(&[Event::Layout(1024, 720, vec![head(0, 0, 1024)])])
            .unwrap();
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        control
            .display(&[
                Event::Resized(1280, 720),
                Event::Layout(1280, 720, vec![head(0, 0, 1280)]),
            ])
            .unwrap();
        assert!(rx.try_recv().unwrap().unwrap());
    }
}
