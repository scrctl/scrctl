//! UDP inside a userspace IP stack. No host sockets or relay processes.
use smoltcp::{
    iface::{Interface, SocketHandle, SocketSet},
    socket::udp,
    wire::{IpAddress, IpEndpoint},
};
use std::{io, net::Ipv4Addr, sync::Arc};
use tokio::sync::{Notify, mpsc};

pub struct Datagram {
    incoming: mpsc::Receiver<Vec<u8>>,
    outgoing: mpsc::Sender<Vec<u8>>,
    wake: Arc<Notify>,
    _owner: Arc<dyn Send + Sync>,
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "tunnel datagram socket closed")
}

impl Datagram {
    pub async fn recv(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        let bytes = self.incoming.recv().await.ok_or_else(closed)?;
        let n = bytes.len().min(dst.len());
        dst[..n].copy_from_slice(&bytes[..n]);
        Ok(n)
    }

    pub async fn send(&self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > 65507 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "UDP payload too large",
            ));
        }
        self.outgoing
            .send(bytes.to_vec())
            .await
            .map_err(|_| closed())?;
        self.wake.notify_one();
        Ok(bytes.len())
    }
}

impl Drop for Datagram {
    fn drop(&mut self) {
        self.incoming.close();
        self.wake.notify_one();
    }
}

struct Binding {
    socket: SocketHandle,
    port: u16,
    peer: IpEndpoint,
    incoming: mpsc::Sender<Vec<u8>>,
    outgoing: mpsc::Receiver<Vec<u8>>,
}

#[derive(Default)]
pub struct DatagramSet(Vec<Binding>);

impl DatagramSet {
    pub fn bind(
        &mut self,
        iface: &Interface,
        sockets: &mut SocketSet<'static>,
        peer: Ipv4Addr,
        port: u16,
        wake: Arc<Notify>,
        owner: Arc<dyn Send + Sync>,
    ) -> io::Result<Datagram> {
        self.reap(sockets);
        if port == 0 || peer.is_unspecified() || peer.is_multicast() || peer.is_broadcast() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        if self.0.iter().any(|b| b.port == port) {
            return Err(io::Error::from(io::ErrorKind::AddrInUse));
        }
        let addr = IpAddress::from(peer);
        let local = iface
            .get_source_address(&addr)
            .ok_or(io::ErrorKind::AddrNotAvailable)?;
        let buffer =
            || udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 64], vec![0; 128 * 1024]);
        let mut socket = udp::Socket::new(buffer(), buffer());
        socket
            .bind((local, port))
            .map_err(|_| io::ErrorKind::AddrNotAvailable)?;
        let (tx, incoming) = mpsc::channel(512);
        let (outgoing, rx) = mpsc::channel(32);
        self.0.push(Binding {
            socket: sockets.add(socket),
            port,
            peer: IpEndpoint::new(addr, port),
            incoming: tx,
            outgoing: rx,
        });
        Ok(Datagram {
            incoming,
            outgoing,
            wake,
            _owner: owner,
        })
    }

    fn reap(&mut self, sockets: &mut SocketSet<'static>) {
        self.0.retain(|binding| {
            if binding.incoming.is_closed() {
                sockets.remove(binding.socket);
                false
            } else {
                true
            }
        });
    }

    pub fn pump(&mut self, sockets: &mut SocketSet<'static>) {
        self.reap(sockets);
        for binding in &mut self.0 {
            let socket = sockets.get_mut::<udp::Socket>(binding.socket);
            while let Ok((data, meta)) = socket.recv() {
                if meta.endpoint == binding.peer {
                    // Never stall TCP or grow the queue for a slow video consumer.
                    let _ = binding.incoming.try_send(data.to_vec());
                }
            }
            while socket.can_send() {
                let Ok(bytes) = binding.outgoing.try_recv() else {
                    break;
                };
                let _ = socket.send_slice(&bytes, binding.peer);
            }
        }
    }
}
