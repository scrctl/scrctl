use clap::{Parser, ValueEnum};
use rfb_engine::handshake::MacSessionChoice;
use rfb_engine::session::{
    AppleFrameUpdateMode, CursorShape, Event, FrameDiagnostics, Session, SessionConfig,
};
#[cfg(feature = "sdl3")]
#[path = "desktop/window.rs"]
mod window;

use std::{
    env,
    error::Error,
    ffi::OsString,
    io,
    time::{Duration, Instant},
};

#[derive(Parser)]
#[command(about = "View and control a remote desktop")]
struct Args {
    /// Remote hostname or IP address.
    host: String,
    /// Remote RFB port.
    #[arg(long, default_value_t = 5900, value_parser = clap::value_parser!(u16).range(1..))]
    port: u16,
    /// Verify the first framebuffer update and disconnect.
    #[arg(long)]
    probe: bool,
    /// Request approval from the person using the remote Mac.
    #[arg(long)]
    request_permission: bool,
    /// Display the remote desktop without sending input.
    #[arg(long, alias = "no-control")]
    #[cfg_attr(not(feature = "sdl3"), allow(dead_code))]
    view_only: bool,
    /// Choose automatic, live, or on-demand framebuffer updates.
    #[arg(long, value_enum)]
    frame_update: Option<FrameUpdate>,
    /// Print desktop encoding, receive speed, TCP backlog and publish rate.
    #[arg(long)]
    stats: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum FrameUpdate {
    Auto,
    Live,
    OnDemand,
}

impl FrameUpdate {
    fn configure(self, config: &mut SessionConfig) {
        // Apple uses the cursor subscription for live and on-demand updates.
        config.local_cursor = config.apple_session;
        config.apple_frame_updates = match self {
            Self::Live => AppleFrameUpdateMode::ServerDriven,
            _ => AppleFrameUpdateMode::OnDemand,
        };
        config.continuous_updates = !matches!(self, Self::OnDemand);
        config.automatic_frame_updates = matches!(self, Self::Auto);
    }
}

pub fn run(apple: bool, args: impl Iterator<Item = OsString>) -> Result<i32, Box<dyn Error>> {
    let name = if apple {
        "scrctl --target-type mac"
    } else {
        "scrctl --target-type vnc"
    };
    let args = Args::parse_from(std::iter::once(OsString::from(name)).chain(args));
    if args.request_permission && !apple {
        return Err("--request-permission requires --target-type mac".into());
    }
    #[cfg(not(feature = "sdl3"))]
    if !args.probe {
        return Err("Interactive desktop viewing requires a build with SDL3; use --probe to check the connection".into());
    }
    let mut config = SessionConfig::new(args.host, args.port);
    config.apple_session = apple;
    config.adaptive_dct = apple;
    if let Some(mode) = args.frame_update {
        mode.configure(&mut config);
    }
    let connect_timeout = if args.request_permission {
        config.mac_session_choice = Some(MacSessionChoice::Guest);
        println!("Requesting screen sharing permission from the remote Mac…");
        Duration::from_secs(120)
    } else {
        config.username = env::var("SCRCTL_USERNAME").ok();
        config.password = env::var("SCRCTL_PASSWORD").ok();
        Duration::from_secs(15)
    };

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let session = tokio::time::timeout(connect_timeout, Session::connect(config))
            .await
            .map_err(|_| {
                if args.request_permission {
                    "Timed out connecting or waiting for screen sharing approval"
                } else {
                    "Timed out connecting to the remote desktop"
                }
            })??;
        let mut monitor = DesktopMonitor::new(&session, args.frame_update, args.stats);
        let result = if args.probe {
            probe(&session, &mut monitor).await
        } else {
            #[cfg(feature = "sdl3")]
            {
                window::run(&session, args.view_only, &mut monitor).await
            }
            #[cfg(not(feature = "sdl3"))]
            unreachable!()
        };
        session.disconnect().await;
        result.map(|()| 0)
    })
}

async fn probe(session: &Session, monitor: &mut DesktopMonitor) -> Result<(), Box<dyn Error>> {
    let frame = monitor.ready(session).await?;
    let (width, height) = frame.size;
    println!("First frame: {width}x{height}");
    monitor.report_stats(session, StatsReport::Probe).await;
    Ok(())
}

struct FirstFrame {
    size: (u16, u16),
    #[cfg_attr(not(feature = "sdl3"), allow(dead_code))]
    cursor: Option<CursorShape>,
}

enum StatsReport {
    Probe,
    #[cfg_attr(not(feature = "sdl3"), allow(dead_code))]
    Interval,
}

struct DesktopMonitor {
    requested: Option<FrameUpdate>,
    reported_live: Option<bool>,
    stats: Option<(Instant, FrameDiagnostics)>,
}

impl DesktopMonitor {
    fn new(session: &Session, requested: Option<FrameUpdate>, stats: bool) -> Self {
        Self {
            requested,
            reported_live: None,
            stats: stats.then(|| {
                session.set_frame_diagnostics_enabled(true);
                (
                    Instant::now(),
                    session.frame_diagnostics().expect("enabled diagnostics"),
                )
            }),
        }
    }

    async fn ready(&mut self, session: &Session) -> Result<FirstFrame, Box<dyn Error>> {
        let mut cursor = None;
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                match next_event(session).await? {
                    Event::Frame { .. } => return Ok::<_, io::Error>(()),
                    Event::Cursor(shape) => cursor = Some(shape),
                    _ => {}
                }
            }
        })
        .await??;

        if matches!(self.requested, Some(FrameUpdate::Live)) {
            tokio::time::timeout(Duration::from_secs(3), async {
                while !session.frame_updates_live().await {
                    if let Ok(event) = tokio::time::timeout(Duration::from_millis(25), next_event(session)).await
                        && let Event::Cursor(shape) = event?
                    {
                        cursor = Some(shape);
                    }
                }
                Ok::<_, io::Error>(())
            })
            .await
            .map_err(|_| "--frame-update live requires server-supported live updates; no subscription became active")??;
        }
        if self.requested.is_some() {
            self.report_mode(session.frame_updates_live().await);
        }
        let size = session
            .size()
            .ok_or_else(|| io::Error::other("missing framebuffer size"))?;
        Ok(FirstFrame { size, cursor })
    }

    fn report_mode(&mut self, live: bool) {
        if self.requested.is_some() && self.reported_live != Some(live) {
            eprintln!("Frame updates: {}", mode_label(live));
            self.reported_live = Some(live);
        }
    }

    async fn report_stats(&mut self, session: &Session, report: StatsReport) {
        let Some((start, previous)) = &self.stats else {
            return;
        };
        let now = Instant::now();
        let elapsed = now.duration_since(*start);
        if matches!(report, StatsReport::Interval) && elapsed < Duration::from_secs(1) {
            return;
        }
        let Some(current) = session.frame_diagnostics() else {
            return;
        };
        let encoding = if current.recent_pixel_encodings.is_empty() {
            "none".to_owned()
        } else {
            current.recent_pixel_encodings.join(",")
        };
        let queue = current
            .pending_tcp_bytes
            .map_or_else(|| "unknown".to_owned(), |bytes| format!("{bytes} B"));
        let mode = if current.live_paused == Some(true) {
            "live (paused)"
        } else {
            mode_label(session.frame_updates_live().await)
        };
        let bytes = current
            .received_bytes
            .saturating_sub(previous.received_bytes);
        let updates = current
            .received_updates
            .saturating_sub(previous.received_updates);
        let published = current
            .published_updates
            .saturating_sub(previous.published_updates);
        let activity = match report {
            StatsReport::Probe => {
                format!("received={bytes} B, updates={updates}, Core published={published}")
            }
            StatsReport::Interval => {
                let seconds = elapsed.as_secs_f64();
                let bytes_per_second = bytes as f64 / seconds;
                let updates_per_second = updates as f64 / seconds;
                let published_per_second = published as f64 / seconds;
                format!(
                    "receive={bytes_per_second:.0} B/s, updates={updates_per_second:.1}/s, Core published={published_per_second:.1}/s"
                )
            }
        };
        eprintln!("RFB stats: mode={mode}, encoding={encoding}, TCP queue={queue}, {activity}");
        self.stats = Some((now, current));
    }
}

fn mode_label(live: bool) -> &'static str {
    if live { "live" } else { "on-demand" }
}

async fn next_event(session: &Session) -> io::Result<Event> {
    match session.next_event().await {
        Some(Event::Disconnected { reason, .. }) => Err(io::Error::other(reason)),
        Some(event) => Ok(event),
        None => Err(io::Error::other(
            "session ended before the first frame or update subscription",
        )),
    }
}
