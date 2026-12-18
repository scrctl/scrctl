//! Cumulative transport bytes scoped to one session and its channels.
use std::{
    io,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
#[derive(Default, Clone)]
pub struct Traffic {
    pub received: Arc<AtomicU64>,
    pub sent: Arc<AtomicU64>,
}
impl Traffic {
    pub fn totals(&self) -> (u64, u64) {
        (
            self.received.load(Ordering::Relaxed),
            self.sent.load(Ordering::Relaxed),
        )
    }
    pub fn receive(&self, n: usize) {
        self.received.fetch_add(n as u64, Ordering::Relaxed);
    }
    pub fn send(&self, n: usize) {
        self.sent.fetch_add(n as u64, Ordering::Relaxed);
    }
    pub fn wrap(&self, inner: crate::BoxedTransport) -> crate::BoxedTransport {
        Box::new(Meter(inner, self.clone()))
    }
}
struct Meter(crate::BoxedTransport, Traffic);
impl AsyncRead for Meter {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.0).poll_read(cx, buf);
        if result.is_ready() {
            self.1.receive(buf.filled().len() - before);
        }
        result
    }
}
impl AsyncWrite for Meter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        src: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.0).poll_write(cx, src);
        if let Poll::Ready(Ok(n)) = result {
            self.1.send(n);
        }
        result
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}
#[cfg(test)]
#[tokio::test]
async fn traffic_is_per_session_and_adds_channels() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let traffic = Traffic::default();
    let independent = Traffic::default();
    for _ in 0..2 {
        let (client, mut other) = tokio::io::duplex(4);
        let mut stream = traffic.wrap(Box::new(client));
        other.write_all(b"abc").await.unwrap();
        stream.read_exact(&mut [0; 3]).await.unwrap();
        assert_eq!(stream.write(b"abcdef").await.unwrap(), 4);
    }
    assert_eq!(traffic.totals(), (6, 8));
    assert_eq!(independent.totals(), (0, 0));
}
