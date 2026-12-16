use super::{DisplayScreen, SessionEvent, SessionFailure, SessionFailureKind};
use spice_engine::{Error, Event};
fn kind(e: &Error) -> SessionFailureKind {
    match e {
        Error::Configuration | Error::Certificate | Error::Input => {
            SessionFailureKind::InvalidInput
        }
        Error::Proxy | Error::Authentication => SessionFailureKind::AuthenticationFailed,
        Error::Tunnel => SessionFailureKind::Tunnel,
        Error::Closed => SessionFailureKind::Closed,
        Error::Network(_) | Error::Timeout => SessionFailureKind::Network,
        Error::Version => SessionFailureKind::UnsupportedVersion,
        Error::Encoding(_) => SessionFailureKind::Decode,
        Error::Tls | Error::Unsupported(_) | Error::Protocol => SessionFailureKind::Protocol,
    }
}
pub(super) fn failure(e: Error) -> SessionFailure {
    SessionFailure::Session {
        kind: kind(&e),
        reason: e.to_string(),
    }
}
impl From<Event> for SessionEvent {
    fn from(event: Event) -> Self {
        match event {
            Event::Connected(width, height) => Self::Connected {
                width,
                height,
                name: "SPICE".into(),
            },
            Event::Frame(sequence, rects) => Self::Frame {
                sequence,
                rects: rects.into_iter().map(Into::into).collect(),
            },
            Event::Resized(width, height) => Self::Resized { width, height },
            Event::Layout(width, height, heads) => Self::DesktopLayout {
                width,
                height,
                screens: heads
                    .into_iter()
                    .map(|head| DisplayScreen {
                        id: head.id,
                        x: head.rect.x,
                        y: head.rect.y,
                        width: head.rect.width,
                        height: head.rect.height,
                        flags: head.flags,
                    })
                    .collect(),
            },
            Event::Agent {
                clipboard,
                resize,
                upload,
            } => Self::SpiceAgent {
                clipboard,
                resize,
                upload,
            },
            Event::Clipboard(text) => Self::Clipboard { text },
            Event::MouseMode {
                absolute,
                can_absolute,
                can_relative,
            } => Self::SpiceMouseMode {
                absolute,
                can_absolute,
                can_relative,
            },
            Event::Position(x, y) => Self::PointerPosition { x, y },
            Event::Cursor(c) => Self::Cursor {
                hotspot_x: c.hotspot_x,
                hotspot_y: c.hotspot_y,
                width: c.width,
                height: c.height,
                pixels: c.pixels,
            },
            Event::Disconnected(e) => Self::Disconnected {
                kind: kind(&e),
                reason: e.to_string(),
            },
        }
    }
}
