//! Portable SPICE 2.2 client. Each channel owns a verified TLS transport.
//! Only the primary display surface is shared with the renderer. A bounded
//! event stream carries damage and cursor changes without copying full frames.
pub mod proxmox;
mod viewer;
mod wire;
use std::sync::{Arc, Mutex};
use thiserror::Error;
use tokio::{sync::mpsc, task::JoinSet};
pub use viewer::Viewer;
use wire::{Channel, Endpoint, u16_at, u32_at};

#[derive(Debug, Error)]
pub enum Error {
    #[error("SPICE tunnel connection failed")]
    Tunnel,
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
use rfb_io::{
    BoxedTransport,
    route::{Capability, Route, RouteError},
};

async fn dial(route: &Route, host: &str, port: u16) -> Result<BoxedTransport> {
    if !route.capabilities().contains(&Capability::TcpStream) {
        return Err(Error::Tunnel);
    }
    route.tcp(host, port).await.map_err(|e| match e {
        RouteError::Io(e) => Error::Network(e),
        RouteError::Conflict | RouteError::Tunnel(_) | RouteError::Ssh(_) => Error::Tunnel,
    })
}
pub type Result<T> = std::result::Result<T, Error>;
mod agent;
mod control;
mod playback;
mod transfer;
pub use playback::AudioPacket;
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
    mouse.handle(&main.writer, id, &init).await?;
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
            _ => mouse.handle(&main.writer, id, &list).await?,
        }
    };
    if !channels.contains(&(2, 0)) {
        return Err(Error::Protocol);
    }
    let display = attach_display(ep, session, 0).await?;
    Ok((main, display, session, channels, mouse))
}
async fn attach_display(ep: &Endpoint, session: u32, channel: u8) -> Result<Channel> {
    let display = ep.link(session, 2, channel).await?;
    // AUTO_LZ lets the server choose between LZ and QUIC without a shared GLZ dictionary.
    if display.peer_caps & (1 << 6) != 0 {
        display.send(103, &[3]).await?;
    }
    // Only servers with PREF_VIDEO_CODEC_TYPE know the preference message.
    // Count, H.264, MJPEG. The server decides which available encoder to run.
    if display.avc && display.peer_caps & (1 << 12) != 0 {
        display.send(105, &[2, 3, 1]).await?;
    }
    let mut init = [0u8; 14];
    init[10..].copy_from_slice(&(1024 * 1024i32).to_le_bytes());
    // Independent channel caches must not alias.
    init[0] = channel;
    init[9] = channel;
    display.send(101, &init).await?;
    Ok(display)
}

mod cursor;
mod desktop;
mod display;
mod events;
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
        upload: bool,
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
    traffic: rfb_io::traffic::Traffic,
    display: Arc<Mutex<desktop::Desktop>>,
    events: tokio::sync::Mutex<events::Events>,
    input: Option<mpsc::Sender<Input>>,
    mode_requests: mpsc::Sender<bool>,
    agent_commands: mpsc::Sender<control::Request>,
    control: Arc<control::Control>,
    audio: Option<playback::Audio>,
    worker: tokio::task::JoinHandle<()>,
}
impl Drop for Session {
    fn drop(&mut self) {
        if let Some(audio) = &self.audio {
            audio.stop();
        }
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
        Self::connect_via(host, port, ticket, ca, view_only, Route::Direct).await
    }

    pub async fn connect_via(
        host: String,
        port: u16,
        ticket: String,
        ca: Option<&str>,
        view_only: bool,
        route: Route,
    ) -> Result<Self> {
        let mut ep = Endpoint::new(host, port, ticket, ca)?;
        ep.route = route;
        Self::connect_endpoint(ep, view_only).await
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
        let traffic = ep.traffic.clone();
        let (mut main, mut video, id, list, mut mouse) = attach(&ep, view_only).await?;
        let ids: std::collections::BTreeSet<_> = list
            .iter()
            .filter_map(|&(k, n)| (k == 2).then_some(n))
            .collect();
        if ids.len() > 8 {
            return Err(Error::Unsupported(2));
        }
        let mut state = display::Display::default();
        let (w, h) = loop {
            let (kind, b) = video.next().await?;
            if let Some(Event::Resized(w, h)) = state.message(kind, &b)? {
                break (w, h);
            }
        };
        let display = Arc::new(Mutex::new(desktop::Desktop::new(state)));
        let (tx, rx) = mpsc::channel(32);
        emit(&tx, Event::Connected(w, h)).await?;
        let mut tasks = JoinSet::<Result<()>>::new();
        let input = if !view_only && list.contains(&(3, 0)) {
            let ch = ep.link(id, 3, 0).await?;
            let (itx, irx) = mpsc::channel(64);
            tasks.spawn(input::run(ch, irx, mouse.motion.clone(), display.clone()));
            Some(itx)
        } else {
            None
        };
        let mut videos = vec![(0, video)];
        for &n in &ids {
            if n != 0 {
                videos.push((n, attach_display(&ep, id, n).await?));
            }
            if list.contains(&(4, n)) {
                tasks.spawn(cursor::run(
                    ep.link(id, 4, n).await?,
                    tx.clone(),
                    mouse.motion.clone(),
                    display.clone(),
                    n,
                ));
            }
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
                    upload: status.upload,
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
                            _ = mouse.agent.upload_timeout() => {
                                mouse.agent.expire_upload();
                                mouse.flush(&writer).await?;
                            }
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
                bridge.prune_resize(&mut mouse.agent)?;
                mouse.handle(&main.writer, kind, &b).await?;
                if interactive {
                    bridge.update(&mut mouse.agent)?;
                    let status = mouse.agent.status();
                    if old != status {
                        emit(
                            &notify,
                            Event::Agent {
                                clipboard: status.clipboard,
                                resize: status.resize,
                                upload: status.upload,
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
        // Serialize layout, damage and publication in the same order across channels.
        let paint = Arc::new(tokio::sync::Mutex::new(()));
        for (n, mut video) in videos {
            let outgoing = tx.clone();
            let surface = display.clone();
            let changes = control.clone();
            let paint = paint.clone();
            tasks.spawn(async move {
                loop {
                    let (kind, b) = video.next().await?;
                    let _order = paint.lock().await;
                    let events = if matches!(kind, 123 | 316) {
                        desktop::Desktop::video(&surface, n, kind, b).await?
                    } else {
                        // Publish geometry and its resize eligibility as one snapshot.
                        let mut desktop = surface.lock().map_err(|_| Error::Closed)?;
                        let events = desktop.message(n, kind, &b)?;
                        changes.display(&events)?;
                        events
                    };
                    #[cfg(target_os = "android")]
                    let video_frame = matches!(kind, 123 | 316) && !events.is_empty();
                    for event in events {
                        // Surface destruction precedes recreation. Zero is not
                        // a valid desktop geometry for the native renderers.
                        if matches!(event, Event::Resized(0, _) | Event::Layout(0, _, _)) {
                            continue;
                        }
                        emit(&outgoing, event).await?;
                    }
                    #[cfg(target_os = "android")]
                    if video_frame {
                        // A Frame event references the latest surface. Give readers
                        // a turn before decoding another buffered video packet.
                        drop(_order);
                        tokio::task::yield_now().await;
                    }
                }
            });
        }
        let audio = list.contains(&(5, 0)).then(|| playback::Audio::new(ep, id));
        let audio_stop = audio.clone();
        let closer = control.clone();
        let worker = tokio::spawn(async move {
            let reason = match tasks.join_next().await {
                Some(Ok(Err(err))) => err,
                _ => Error::Closed,
            };
            closer.close();
            if let Some(audio) = audio_stop {
                audio.stop();
            }
            tasks.shutdown().await;
            let _ = emit(&tx, Event::Disconnected(reason)).await;
        });
        Ok(Self {
            traffic,
            display,
            events: tokio::sync::Mutex::new(events::Events::new(rx)),
            input,
            mode_requests,
            control,
            agent_commands,
            audio,
            worker,
        })
    }
    pub fn traffic(&self) -> (u64, u64) {
        self.traffic.totals()
    }
    pub fn disconnect(&self) {
        self.control.close();
        if let Some(audio) = &self.audio {
            audio.stop();
        }
        self.worker.abort();
    }
    /// Consecutive pending frame notifications can share a single read of
    /// the latest pixels. The sequence can jump, but damage covers the batch.
    pub async fn next_event(&self) -> Option<Event> {
        self.events.lock().await.recv().await
    }
    pub fn size(&self) -> Option<(u16, u16)> {
        self.display.lock().ok()?.size()
    }
    pub fn copy_region(&self, rect: Rect, scale: u16) -> Option<Vec<u8>> {
        self.display.lock().ok()?.copy_region(rect, scale)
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
        if dx.unsigned_abs() > 128 || dy.unsigned_abs() > 128 {
            return Err(Error::Input);
        }
        self.send(Input::Wheel(dx, dy, x, y)).await
    }
}
