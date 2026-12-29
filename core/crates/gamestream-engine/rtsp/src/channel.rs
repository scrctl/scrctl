//! One encrypted RTSP transaction per TCP connection.

use crate::{Config, Error};
use aes_gcm::{AeadInOut, Aes128Gcm, KeyInit};
use std::{
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream},
    time::{Duration, Instant},
};

const ENCRYPTED: u32 = 1 << 31;
const HEADER_LEN: usize = 24;
// Sunshine receives a request in a fixed 2048-byte buffer. Its SDP response
// is variable, but it must still fit in a bounded allocation.
const REQUEST_LIMIT: usize = 2048;
const RESPONSE_LIMIT: usize = 64 * 1024;

pub(crate) struct Channel {
    peer: SocketAddr,
    deadline: Instant,
    cipher: Aes128Gcm,
}

impl Channel {
    pub fn new(config: &Config<'_>) -> Result<Self, Error> {
        let deadline = Instant::now()
            .checked_add(config.timeout)
            .ok_or(Error::InvalidConfig("invalid timeout"))?;
        Ok(Self {
            peer: config.peer,
            deadline,
            cipher: Aes128Gcm::new(config.key.into()),
        })
    }

    pub fn exchange(
        &self,
        method: &'static str,
        sequence: u32,
        request: &str,
    ) -> Result<String, Error> {
        if HEADER_LEN + request.len() >= REQUEST_LIMIT {
            return Err(Error::InvalidConfig("request exceeds Sunshine's buffer"));
        }
        let size = ENCRYPTED | request.len() as u32;
        let mut frame = vec![0; HEADER_LEN];
        frame[..4].copy_from_slice(&size.to_be_bytes());
        frame[4..8].copy_from_slice(&sequence.to_be_bytes());
        frame.extend_from_slice(request.as_bytes());
        let tag = self
            .cipher
            .encrypt_inout_detached(
                &nonce(sequence, b'C').into(),
                &[],
                (&mut frame[HEADER_LEN..]).into(),
            )
            .map_err(|_| Error::Encryption("request encryption failed"))?;
        frame[8..HEADER_LEN].copy_from_slice(&tag);

        let io_error = |source: io::Error| match source.kind() {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => Error::Timeout,
            _ => Error::Io { method, source },
        };
        let timeout = remaining(self.deadline).map_err(io_error)?;
        let mut socket = Socket {
            stream: TcpStream::connect_timeout(&self.peer, timeout).map_err(io_error)?,
            deadline: self.deadline,
        };
        socket.write_all(&frame).map_err(io_error)?;

        let mut header = [0; 8];
        socket.read_exact(&mut header).map_err(io_error)?;
        let length = u32::from_be_bytes(header[..4].try_into().unwrap());
        if length & ENCRYPTED == 0 {
            return Err(Error::Encryption("expected an encrypted RTSP response"));
        }
        if header[4..] != sequence.to_be_bytes() {
            return Err(Error::Protocol("unexpected encrypted response sequence"));
        }
        let size = (length & !ENCRYPTED) as usize;
        if !(1..=RESPONSE_LIMIT).contains(&size) {
            return Err(Error::Protocol("invalid encrypted response size"));
        }
        let mut tag = [0u8; 16];
        socket.read_exact(&mut tag).map_err(io_error)?;
        let mut body = vec![0; size];
        socket.read_exact(&mut body).map_err(io_error)?;
        self.cipher
            .decrypt_inout_detached(
                &nonce(sequence, b'H').into(),
                &[],
                body.as_mut_slice().into(),
                &tag.into(),
            )
            .map_err(|_| Error::Encryption("RTSP response authentication failed"))?;
        String::from_utf8(body).map_err(|_| Error::Protocol("invalid RTSP text"))
    }
}

// The wire header uses network order. Sunshine's GCM nonce uses little-endian
// counter bytes followed by six zeros and an origin/protocol discriminator.
fn nonce(sequence: u32, origin: u8) -> [u8; 12] {
    let mut nonce = [0; 12];
    nonce[..4].copy_from_slice(&sequence.to_le_bytes());
    nonce[10..].copy_from_slice(&[origin, b'R']);
    nonce
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|time| !time.is_zero())
        .ok_or_else(|| io::ErrorKind::TimedOut.into())
}

// Reapply the shared deadline on each partial read/write, including read_exact's
// retries, so a peer sending one byte at a time cannot extend the handshake.
struct Socket {
    stream: TcpStream,
    deadline: Instant,
}

impl Read for Socket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream
            .set_read_timeout(Some(remaining(self.deadline)?))?;
        self.stream.read(buf)
    }
}

impl Write for Socket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream
            .set_write_timeout(Some(remaining(self.deadline)?))?;
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}
