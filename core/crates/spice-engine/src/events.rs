//! A frame event describes damage to the latest shared pixels. Every
//! draw still runs in order, but a slow reader need only copy those pixels
//! once. All other event types are ordering barriers.
use super::{Event, Rect};
use tokio::sync::mpsc;

pub(super) struct Events {
    rx: mpsc::Receiver<Event>,
    pending: Option<Event>,
}

impl Events {
    pub(super) fn new(rx: mpsc::Receiver<Event>) -> Self {
        Self { rx, pending: None }
    }

    pub(super) async fn recv(&mut self) -> Option<Event> {
        let first = match self.pending.take() {
            Some(event) => event,
            None => self.rx.recv().await?,
        };
        let Event::Frame(mut sequence, mut damage) = first else {
            return Some(first);
        };
        // Snapshot the backlog. Never wait for another frame, or keep
        // draining as fast as the producer can refill the bounded channel.
        for _ in 0..self.rx.len() {
            match self.rx.try_recv() {
                Ok(Event::Frame(newest, rects)) => {
                    sequence = newest;
                    merge(&mut damage, rects);
                }
                Ok(event) => {
                    self.pending = Some(event);
                    break;
                }
                Err(_) => break,
            }
        }
        Some(Event::Frame(sequence, damage))
    }
}

// Keep sparse updates separate, especially across monitors. If a burst
// contains too many clips, copying the bounding box is still lossless.
const MAX_DAMAGE: usize = 64;

fn covers(a: Rect, b: Rect) -> bool {
    a.x <= b.x && a.y <= b.y && a.x + a.width >= b.x + b.width && a.y + a.height >= b.y + b.height
}

fn enclosing(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    Rect {
        x,
        y,
        width: (a.x + a.width).max(b.x + b.width) - x,
        height: (a.y + a.height).max(b.y + b.height) - y,
    }
}

fn merge(damage: &mut Vec<Rect>, rects: Vec<Rect>) {
    // All rectangles have already been validated against the same desktop.
    if damage.len() + rects.len() > MAX_DAMAGE {
        let area = damage.drain(..).chain(rects).reduce(enclosing);
        damage.extend(area);
        return;
    }
    for rect in rects {
        if !damage.iter().any(|&old| covers(old, rect)) {
            damage.retain(|&old| !covers(rect, old));
            damage.push(rect);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: u16, width: u16) -> Rect {
        Rect {
            x,
            y: 1,
            width,
            height: 2,
        }
    }

    #[tokio::test]
    async fn latest_sequence_includes_sparse_damage_and_does_not_wait() {
        let (tx, rx) = mpsc::channel(32);
        let mut events = Events::new(rx);
        for n in 1..=30 {
            let r = if n == 1 {
                rect(100, 5)
            } else {
                rect(0, n as u16)
            };
            tx.try_send(Event::Frame(n, vec![r])).unwrap();
        }
        let Some(Event::Frame(30, dirty)) = events.recv().await else {
            panic!()
        };
        assert_eq!(dirty, [rect(100, 5), rect(0, 30)]);
        assert_eq!(events.rx.len(), 0);
        tx.try_send(Event::Frame(31, vec![rect(9, 1)])).unwrap();
        drop(tx);
        assert!(matches!(events.recv().await, Some(Event::Frame(31, _))));
        assert!(events.recv().await.is_none());
    }

    #[tokio::test]
    async fn control_and_geometry_events_are_barriers() {
        let (tx, rx) = mpsc::channel(16);
        let mut events = Events::new(rx);
        let frame = |n| Event::Frame(n, vec![rect(10, 3)]);
        for e in [
            frame(1),
            frame(2),
            Event::Position(1, 2),
            frame(3),
            Event::Resized(32, 32),
            Event::Layout(32, 32, vec![]),
            frame(4),
            frame(5),
            Event::Disconnected(super::super::Error::Closed),
        ] {
            tx.try_send(e).unwrap();
        }
        drop(tx);
        assert!(matches!(events.recv().await, Some(Event::Frame(2, _))));
        assert!(matches!(events.recv().await, Some(Event::Position(1, 2))));
        assert!(matches!(events.recv().await, Some(Event::Frame(3, _))));
        assert!(matches!(events.recv().await, Some(Event::Resized(32, 32))));
        assert!(matches!(
            events.recv().await,
            Some(Event::Layout(32, 32, _))
        ));
        assert!(matches!(events.recv().await, Some(Event::Frame(5, _))));
        assert!(matches!(events.recv().await, Some(Event::Disconnected(_))));
        assert!(events.recv().await.is_none());
    }

    #[test]
    fn repeated_full_frames_stay_small_and_clip_bursts_are_bounded() {
        let mut dirty = vec![rect(0, 1920)];
        for _ in 0..32 {
            merge(&mut dirty, vec![rect(0, 1920), rect(100, 12)]);
        }
        assert_eq!(dirty, [rect(0, 1920)]);
        merge(&mut dirty, vec![rect(65534, 1); MAX_DAMAGE]);
        assert_eq!(dirty, [rect(0, 65535)]);
    }
}
