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
    pub(super) fn display(&self, event: &Event) -> Result<()> {
        if !matches!(event, Event::Resized(..) | Event::Layout(..)) {
            return Ok(());
        }
        let mut state = self.0.lock().map_err(|_| Error::Closed)?;
        let size = match event {
            Event::Layout(w, h, heads) => {
                state.multiple = heads.len() != 1 || heads[0].id != 0;
                (*w, *h)
            }
            Event::Resized(w, h) => (*w, *h),
            _ => unreachable!(),
        };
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
        if !self.supports_desktop_resize() {
            return Ok(false);
        }
        if self.size() == Some((width, height)) {
            return Ok(true);
        }
        match self.agent_request(Command::Resize(width, height)).await {
            Err(Error::Timeout) => Ok(false),
            other => other,
        }
    }
}
