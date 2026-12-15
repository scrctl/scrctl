//! Portable SPICE 2.2 client. Each channel owns a verified TLS transport.
//! Only the primary display surface is shared with the renderer. A bounded
//! event stream carries damage and cursor changes without copying full frames.
mod viewer;
mod wire;
use std::sync::{Arc, Mutex};
use thiserror::Error;
use tokio::{sync::mpsc, task::JoinSet};
pub use viewer::Viewer;
use wire::{Channel, Endpoint, u16_at, u32_at};

#[derive(Debug, Error)]
pub enum Error {
    #[error("SPICE input is disabled or unsupported")]
    Input,
    #[error("Invalid SPICE endpoint or ticket")]
    Configuration,
    #[error("Invalid SPICE CA certificate")]
    Certificate,
    #[error("SPICE TLS connection or certificate verification failed")]
    Tls,
    #[error("SPICE proxy rejected the connection. Download a fresh .vv file.")]
    Proxy,
    #[error("SPICE ticket rejected")]
    Authentication,
    #[error("Unsupported SPICE version or capabilities")]
    Version,
    #[error("Invalid SPICE message")]
    Protocol,
    #[error("Unsupported SPICE message {0}")]
    Unsupported(u16),
    #[error("Unsupported SPICE image encoding {0}")]
    Encoding(u8),
    #[error("SPICE connection closed")]
    Closed,
    #[error("SPICE connection timed out")]
    Timeout,
    #[error("SPICE network error: {0}")]
    Network(#[from] std::io::Error),
}
pub type Result<T> = std::result::Result<T, Error>;
mod agent;
mod control;
mod main_channel;
use main_channel::MouseNegotiation;
async fn attach(
    ep: &Endpoint,
    view_only: bool,
) -> Result<(Channel, Channel, u32, Vec<(u8, u8)>, MouseNegotiation)> {
    let mut main = ep.link(0, 1, 0).await?;
    let (id, init) = main.next().await?;
    if id != 103 {
        return Err(Error::Protocol);
    }
    let session = u32_at(&init, 0)?;
    let mut mouse = MouseNegotiation::new(view_only);
    mouse.handle(&main, id, &init).await?;
    main.send(104, &[]).await?;
    let channels = loop {
        let (id, list) = main.next().await?;
        match id {
            104 => {
                let count = u32_at(&list, 0)? as usize;
                if count > 256 || list.len() != 4 + 2 * count {
                    return Err(Error::Protocol);
                }
                break list[4..]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| (c[0], c[1]))
                    .collect::<Vec<_>>();
            }
            _ => mouse.handle(&main, id, &list).await?,
        }
    };
    if !channels.contains(&(2, 0)) {
        return Err(Error::Protocol);
    }
    let display = ep.link(session, 2, 0).await?;
    // Prefer raw updates until compressed paths have passed end-to-end tests.
    if display.compression {
        display.send(103, &[1]).await?;
    }
    let mut init = [0u8; 14];
    init[10..].copy_from_slice(&(1024 * 1024i32).to_le_bytes());
    display.send(101, &init).await?;
    Ok((main, display, session, channels, mouse))
}

mod cursor;
mod display;
mod input;
use input::Input;
pub use rfb_codec::{CursorShape, Rect};

#[derive(Debug)]
pub struct Screen {
    pub id: u32,
    pub rect: Rect,
    pub flags: u32,
}
pub enum Event {
    Connected(u16, u16),
    Frame(u64, Vec<Rect>),
    Resized(u16, u16),
    Layout(u16, u16, Vec<Screen>),
    Cursor(CursorShape),
    Position(u16, u16),
    Agent {
        clipboard: bool,
        resize: bool,
    },
    Clipboard(String),
    MouseMode {
        absolute: bool,
        can_absolute: bool,
        can_relative: bool,
    },
    Disconnected(Error),
}
pub struct Session {
    display: Arc<Mutex<display::Display>>,
    events: tokio::sync::Mutex<mpsc::Receiver<Event>>,
    input: Option<mpsc::Sender<Input>>,
    mode_requests: mpsc::Sender<bool>,
    agent_commands: mpsc::Sender<control::Request>,
    control: Arc<control::Control>,
    worker: tokio::task::JoinHandle<()>,
}
impl Drop for Session {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

async fn emit(tx: &mpsc::Sender<Event>, e: Event) -> Result<()> {
    tx.send(e).await.map_err(|_| Error::Closed)
}
impl Session {
    pub async fn connect(
        host: String,
        port: u16,
        ticket: String,
        ca: Option<&str>,
        view_only: bool,
    ) -> Result<Self> {
        Self::connect_endpoint(Endpoint::new(host, port, ticket, ca)?, view_only).await
    }
    async fn connect_endpoint(ep: Endpoint, view_only: bool) -> Result<Self> {
        tokio::time::timeout(
            std::time::Duration::from_secs(25),
            Self::start(ep, view_only),
        )
        .await
        .map_err(|_| Error::Timeout)?
    }
    async fn start(ep: Endpoint, view_only: bool) -> Result<Self> {
        let (mut main, mut video, id, list, mut mouse) = attach(&ep, view_only).await?;
        if list.iter().any(|&(kind, n)| kind == 2 && n != 0) {
            return Err(Error::Unsupported(2));
        }
        let mut state = display::Display::default();
        let (w, h) = loop {
            let (kind, b) = video.next().await?;
            if let Some(Event::Resized(w, h)) = state.message(kind, &b)? {
                break (w, h);
            }
        };
        let display = Arc::new(Mutex::new(state));
        let (tx, rx) = mpsc::channel(32);
        emit(&tx, Event::Connected(w, h)).await?;
        let mut tasks = JoinSet::<Result<()>>::new();
        let input = if !view_only && list.contains(&(3, 0)) {
            let ch = ep.link(id, 3, 0).await?;
            let (itx, irx) = mpsc::channel(64);
            tasks.spawn(input::run(ch, irx, mouse.motion.clone()));
            Some(itx)
        } else {
            None
        };
        if list.contains(&(4, 0)) {
            tasks.spawn(cursor::run(
                ep.link(id, 4, 0).await?,
                tx.clone(),
                mouse.motion.clone(),
            ));
        }
        let (mode_requests, mut changes) = mpsc::channel(4);
        let (agent_commands, mut requests) = mpsc::channel(8);
        let control = Arc::new(control::Control::default());
        let bridge = control.clone();
        let notify = tx.clone();
        let interactive = input.is_some();
        if interactive {
            emit(&tx, mouse.event()).await?;
            bridge.update(&mut mouse.agent)?;
            let status = mouse.agent.status();
            emit(
                &tx,
                Event::Agent {
                    clipboard: status.clipboard,
                    resize: status.resize,
                },
            )
            .await?;
        }
        tasks.spawn(async move {
            let writer = main.writer.clone();
            loop {
                // Do not cancel a partially read TLS message on a user request.
                let (kind, b) = {
                    let packet = main.next();
                    tokio::pin!(packet);
                    loop {
                        tokio::select! {
                            result = &mut packet => break result?,
                            request = requests.recv() => {
                                bridge.apply(&mut mouse.agent, request.ok_or(Error::Closed)?);
                                mouse.flush(&writer).await?;
                            }
                            request = changes.recv() => {
                                let absolute = request.ok_or(Error::Closed)?;
                                if let Some(mode) = mouse.select(absolute) {
                                    writer.send(105, &mode.to_le_bytes()).await?;
                                }
                            }
                        }
                    }
                };
                let old = mouse.agent.status();
                mouse.handle(&main, kind, &b).await?;
                if interactive {
                    bridge.update(&mut mouse.agent)?;
                    let status = mouse.agent.status();
                    if old != status {
                        emit(
                            &notify,
                            Event::Agent {
                                clipboard: status.clipboard,
                                resize: status.resize,
                            },
                        )
                        .await?;
                    }
                    if let Some(text) = mouse.agent.take_clipboard() {
                        emit(&notify, Event::Clipboard(text)).await?;
                    }
                }
                if interactive && kind == 105 {
                    emit(&notify, mouse.event()).await?;
                }
            }
        });
        let outgoing = tx.clone();
        let surface = display.clone();
        let changes = control.clone();
        tasks.spawn(async move {
            loop {
                let (kind, b) = video.next().await?;
                let event = surface
                    .lock()
                    .map_err(|_| Error::Closed)?
                    .message(kind, &b)?;
                if let Some(e) = event {
                    changes.display(&e)?;
                    emit(&outgoing, e).await?;
                }
            }
        });
        let closer = control.clone();
        let worker = tokio::spawn(async move {
            let reason = match tasks.join_next().await {
                Some(Ok(Err(err))) => err,
                _ => Error::Closed,
            };
            closer.close();
            tasks.shutdown().await;
            let _ = emit(&tx, Event::Disconnected(reason)).await;
        });
        Ok(Self {
            display,
            events: tokio::sync::Mutex::new(rx),
            input,
            mode_requests,
            control,
            agent_commands,
            worker,
        })
    }
    pub fn disconnect(&self) {
        self.control.close();
        self.worker.abort();
    }
    pub async fn next_event(&self) -> Option<Event> {
        self.events.lock().await.recv().await
    }
    pub fn size(&self) -> Option<(u16, u16)> {
        let display = self.display.lock().ok()?;
        let f = display.frame.as_ref()?;
        Some((f.width(), f.height()))
    }
    pub fn copy_region(&self, rect: Rect, scale: u16) -> Option<Vec<u8>> {
        rfb_codec::copy_region_scaled_from(self.display.lock().ok()?.frame.as_ref()?, rect, scale)
    }
    async fn send(&self, msg: Input) -> Result<()> {
        self.input
            .as_ref()
            .ok_or(Error::Input)?
            .send(msg)
            .await
            .map_err(|_| Error::Closed)
    }
    pub async fn send_key(&self, down: bool, sym: u32) -> Result<()> {
        self.send(Input::Key(
            down,
            input::keycode(sym, down)?,
            input::needs_shift(sym),
        ))
        .await
    }
    pub async fn request_mouse_mode(&self, absolute: bool) -> Result<()> {
        self.input.as_ref().ok_or(Error::Input)?;
        self.mode_requests
            .send(absolute)
            .await
            .map_err(|_| Error::Closed)
    }
    pub async fn send_relative(&self, mask: u8, dx: i32, dy: i32, wheel: i32) -> Result<()> {
        if mask & !7 != 0 || wheel.unsigned_abs() > 128 {
            return Err(Error::Input);
        }
        self.send(Input::Relative(mask, dx, dy, wheel)).await
    }
    pub async fn send_pointer(&self, mask: u8, x: u16, y: u16) -> Result<()> {
        self.send(Input::Pointer(mask, x, y)).await
    }
    pub async fn send_scroll(&self, x: u16, y: u16, dx: i32, dy: i32) -> Result<()> {
        if (dx != 0 && dy == 0) || dy.unsigned_abs() > 128 {
            return Err(Error::Input);
        }
        self.send(Input::Wheel(dy, x, y)).await
    }
}
