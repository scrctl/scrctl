//! Bounded per-session queues. The UI never blocks on network I/O. Only the
//! decoder thread calls next_event. Cancellation does not acquire its lock.
use rfb_engine::apple_media::{
    viewer::{self, Output},
    viewer_input::{Input, parse_record},
};
use std::{
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    runtime::Runtime,
    sync::{mpsc, oneshot},
};

#[derive(uniffi::Enum)]
pub enum HpEvent {
    Ready {
        ssrc: u32,
        payload: u8,
        tiled: bool,
    },
    Video {
        packet: Vec<u8>,
    },
    Clipboard {
        generation: u32,
        text: Option<String>,
    },
    Idle,
}

#[derive(uniffi::Object)]
pub struct HpSession {
    services: std::sync::Weak<viewer::Services>,
    traffic: viewer::Traffic,
    size: (u16, u16),
    runtime: &'static Runtime,
    commands: mpsc::Sender<Input>,
    events: Mutex<mpsc::Receiver<Output>>,
    cancel: Mutex<Option<oneshot::Sender<()>>>,
    closed: AtomicBool,
}

fn runtime() -> Option<&'static Runtime> {
    static RUNTIME: OnceLock<Option<Runtime>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("scrctl-media")
                .enable_all()
                .build()
                .ok()
        })
        .as_ref()
}

#[uniffi::export]
impl HpSession {
    #[uniffi::constructor]
    pub fn open(
        host: String,
        size: String,
        username: String,
        password: String,
    ) -> Result<Arc<Self>, super::SessionFailure> {
        Self::open_via(host, size, username, password, None)
    }

    #[uniffi::constructor]
    pub fn open_via(
        host: String,
        size: String,
        username: String,
        password: String,
        route: Option<Arc<super::NetworkRoute>>,
    ) -> Result<Arc<Self>, super::SessionFailure> {
        use rfb_io::route::{Capability, Route};
        let route = route.map_or(Route::Direct, |network| network.0.clone());
        if ![Capability::TcpStream, Capability::UdpDatagrams]
            .iter()
            .all(|c| route.capabilities().contains(c))
        {
            return Err(super::SessionFailure::Session {
                kind: super::SessionFailureKind::Tunnel,
                reason: "Mac high performance requires TCP and UDP".into(),
            });
        }
        let invalid = || super::SessionFailure::Session {
            kind: super::SessionFailureKind::InvalidInput,
            reason: "Unsupported Mac high performance session".into(),
        };
        let dynamic = size.ends_with('d');
        let hidpi = size.contains("@2");
        let (addr, w, h) = viewer::target(&host, &size).map_err(|_| invalid())?;
        if [&username, &password]
            .iter()
            .any(|s| !(1..=63).contains(&s.len()) || s.contains('\0'))
        {
            return Err(invalid());
        }
        let runtime = runtime().ok_or_else(invalid)?;
        let (commands, rx) = mpsc::channel(128);
        let (tx, events) = mpsc::channel(512);
        let (cancel, stop) = oneshot::channel();
        let traffic = viewer::Traffic::default();
        let counters = traffic.clone();
        let services = Arc::new(viewer::Services::default());
        let weak = Arc::downgrade(&services);
        // Keep the media reader and its local notification handler on one
        // thread. Neither needs to be Sync or move across executor workers.
        std::thread::Builder::new()
            .name("scrctl-sdr".into())
            .spawn(move || {
                let _ = runtime.block_on(viewer::run(
                    addr,
                    ((w, h), hidpi, dynamic),
                    (username, password),
                    route,
                    rx,
                    (tx, counters, services),
                    stop,
                ));
            })
            .map_err(|_| invalid())?;
        Ok(Arc::new(Self {
            services: weak,
            traffic,
            // The serial viewer validates each pointer against the latest
            // decoded desktop. A server may substitute even a fixed size.
            size: (3840, 3840),
            runtime,
            commands,
            events: Mutex::new(events),
            cancel: Mutex::new(Some(cancel)),
            closed: AtomicBool::new(false),
        }))
    }

    /// Claim once after Ready. Shares the authenticated transport and its lifetime.
    pub fn take_services(&self) -> Option<Arc<super::RemoteSession>> {
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        let services = self.services.upgrade()?;
        let session = services.session.get()?.clone();
        let (tx, events) = mpsc::channel(128);
        services.events.set(tx).ok()?;
        Some(Arc::new(super::RemoteSession {
            session: super::Backend::Rfb(session, Some(tokio::sync::Mutex::new(events))),
        }))
    }

    /// 0 automatic, 1 economy, 2 quality, or 1000..60000 kb/s.
    pub fn set_bandwidth_preference(&self, value: u16) {
        self.traffic.preference.store(value, Ordering::Relaxed);
    }

    /// Last RCTL estimate sent, zero until the first report.
    pub fn reported_kbps(&self) -> u16 {
        self.traffic.reported.load(Ordering::Relaxed)
    }

    pub fn traffic_totals(&self) -> crate::TrafficTotals {
        self.traffic.totals().into()
    }
    pub fn submit(&self, record: Vec<u8>) -> bool {
        !self.closed.load(Ordering::Acquire)
            && parse_record(&record, self.size)
                .is_some_and(|input| self.commands.try_send(input).is_ok())
    }

    /// Zero waits for data or disconnect. A positive timeout allows the
    /// decoder to expire a missing marker even when the desktop goes idle.
    pub fn next_event(&self, wait_ms: u32) -> Option<HpEvent> {
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        let mut events = self.events.try_lock().ok()?;
        let msg = match events.try_recv() {
            Ok(msg) => msg,
            Err(mpsc::error::TryRecvError::Disconnected) => return None,
            Err(mpsc::error::TryRecvError::Empty) => {
                let received = self.runtime.block_on(async {
                    if wait_ms == 0 {
                        Ok(events.recv().await)
                    } else {
                        tokio::time::timeout(Duration::from_millis(wait_ms.into()), events.recv())
                            .await
                    }
                });
                match received {
                    Ok(msg) => msg?,
                    Err(_) => return Some(HpEvent::Idle),
                }
            }
        };
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        Some(match msg {
            Output::Ready {
                ssrc,
                payload,
                tiled,
            } => HpEvent::Ready {
                ssrc,
                payload,
                tiled,
            },
            Output::Video(packet) => HpEvent::Video { packet },
            Output::Clipboard { generation, text } => HpEvent::Clipboard { generation, text },
        })
    }

    pub fn disconnect(&self) {
        self.closed.store(true, Ordering::Release);
        if let Ok(mut slot) = self.cancel.lock()
            && let Some(cancel) = slot.take()
        {
            let _ = cancel.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_routes_do_not_start_workers() {
        assert!(HpSession::open("127.0.0.1".into(), "4k".into(), "a".into(), "b".into()).is_err());
        assert!(HpSession::open("10.0.0.1".into(), "720p".into(), "a".into(), "".into()).is_err());
    }
    #[test]
    fn cancel_wakes_idle_decoder_without_admitting_stale_input() {
        let runtime = runtime().unwrap();
        let (commands, _rx) = mpsc::channel(1);
        let (tx, events) = mpsc::channel(1);
        let (cancel, stop) = oneshot::channel();
        let hp = Arc::new(HpSession {
            services: Default::default(),
            traffic: Default::default(),
            size: (1280, 720),
            runtime,
            commands,
            events: Mutex::new(events),
            cancel: Mutex::new(Some(cancel)),
            closed: AtomicBool::new(false),
        });
        tx.try_send(Output::Ready {
            ssrc: 123,
            payload: 96,
            tiled: false,
        })
        .unwrap();
        assert!(matches!(
            hp.next_event(0),
            Some(HpEvent::Ready { ssrc: 123, .. })
        ));
        assert!(matches!(hp.next_event(1), Some(HpEvent::Idle)));
        let release = vec![3, 0, 0, 0, 0, 0, 0, 0];
        assert!(hp.submit(release.clone()));
        assert!(!hp.submit(release.clone()));
        runtime.spawn(async move {
            let _ = stop.await;
            drop(tx);
        });
        let reader = hp.clone();
        let worker = std::thread::spawn(move || reader.next_event(1500));
        std::thread::sleep(Duration::from_millis(15));
        hp.disconnect();
        hp.disconnect();
        assert!(worker.join().unwrap().is_none());
        assert!(!hp.submit(release));
        assert!(hp.next_event(0).is_none());
    }
}
