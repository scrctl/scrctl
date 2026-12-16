//! Optional RFB 3.889 record framing for the single-display media client.
//! This legacy format does not authenticate the peer. Restrict initial
//! use to trusted networks. Never retry in cleartext.
//! Wire reference: iShareScreen docs/apple_vnc_rfc.md sections 5-6.
//! Tested with type 30. Later rekeys are not supported and must fail closed.
use aes::Aes128;
use aes::cipher::{Block, BlockDecrypt, BlockEncrypt, KeyInit};
use sha1::{Digest, Sha1};
use std::io;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use zeroize::Zeroizing;

const TRAILER: usize = 20;
const BLOCK: usize = 16;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid Apple control record")
}

pub(crate) struct Direction {
    cipher: Aes128,
    iv: Zeroizing<[u8; BLOCK]>,
    sequence: u32,
}

impl Direction {
    fn new(key: &[u8; BLOCK], iv: &[u8; BLOCK]) -> Self {
        Self {
            cipher: Aes128::new(key.into()),
            iv: Zeroizing::new(*iv),
            sequence: 0,
        }
    }

    fn advance(&mut self) -> io::Result<()> {
        self.sequence = self.sequence.checked_add(1).ok_or_else(invalid)?;
        Ok(())
    }

    pub(crate) fn seal(&mut self, body: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
        if body.is_empty() || body.len() > 65520 - 2 - TRAILER {
            return Err(invalid());
        }
        let length = (body.len() + 2 + TRAILER).next_multiple_of(BLOCK);
        let mut wire = Zeroizing::new(vec![0; length + 2]);
        wire[..2].copy_from_slice(&(length as u16).to_be_bytes());
        let (data, tag) = wire[2..].split_at_mut(length - TRAILER);
        data[..2].copy_from_slice(&(body.len() as u16).to_be_bytes());
        data[2..2 + body.len()].copy_from_slice(body);
        getrandom::fill(&mut data[2 + body.len()..])
            .map_err(|_| io::Error::other("record padding"))?;
        tag.copy_from_slice(
            &Sha1::new()
                .chain_update(self.sequence.to_be_bytes())
                .chain_update(data)
                .finalize(),
        );
        for b in wire[2..].as_chunks_mut::<BLOCK>().0 {
            for (byte, prev) in b.iter_mut().zip(self.iv.iter()) {
                *byte ^= prev;
            }
            self.cipher
                .encrypt_block(Block::<Aes128>::from_mut_slice(b));
            self.iv.copy_from_slice(b);
        }
        self.advance()?;
        Ok(wire)
    }

    fn open<'a>(&mut self, data: &'a mut [u8]) -> io::Result<&'a [u8]> {
        if data.len() < 32 || !data.len().is_multiple_of(BLOCK) {
            return Err(invalid());
        }
        for b in data.as_chunks_mut::<BLOCK>().0 {
            let prev = *self.iv;
            self.iv.copy_from_slice(b);
            self.cipher
                .decrypt_block(Block::<Aes128>::from_mut_slice(b));
            for (byte, x) in b.iter_mut().zip(prev) {
                *byte ^= x;
            }
        }
        let (data, tag) = data.split_at(data.len() - TRAILER);
        let check = Sha1::new()
            .chain_update(self.sequence.to_be_bytes())
            .chain_update(data)
            .finalize();
        if !bool::from(tag.ct_eq(&check)) {
            return Err(invalid());
        }
        let n = usize::from(u16::from_be_bytes([data[0], data[1]]));
        if n == 0 || !(n + 2..n + 2 + BLOCK).contains(&data.len()) {
            return Err(invalid());
        }
        self.advance()?;
        Ok(&data[2..2 + n])
    }
}

/// Reconstruct the RFB byte stream only after a full record passes its
/// integrity check. Partial reads survive cancellation of reader_task's
/// select branches, including a split two-byte length.
pub(crate) struct Reader<R> {
    inner: R,
    rx: Direction,
    packet: Zeroizing<Vec<u8>>,
    filled: usize,
    plain: std::ops::Range<usize>,
}

impl<R> Reader<R> {
    pub(crate) fn new(inner: R, rx: Direction) -> Self {
        Self {
            inner,
            rx,
            packet: Zeroizing::new(vec![0; 2]),
            filled: 0,
            plain: 0..0,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for Reader<R> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        out: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        use std::task::{Poll, ready};
        let this = self.get_mut();
        if out.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            if !this.plain.is_empty() {
                let end = this.plain.start + out.remaining().min(this.plain.len());
                out.put_slice(&this.packet[this.plain.start..end]);
                this.plain.start = end;
                if this.plain.is_empty() {
                    use zeroize::Zeroize;
                    this.packet.zeroize();
                    this.packet.resize(2, 0);
                    this.filled = 0;
                }
                return Poll::Ready(Ok(()));
            }
            let mut buf = tokio::io::ReadBuf::new(&mut this.packet[this.filled..]);
            ready!(std::pin::Pin::new(&mut this.inner).poll_read(cx, &mut buf))?;
            if buf.filled().is_empty() {
                return Poll::Ready(if this.filled == 0 && this.packet.len() == 2 {
                    Ok(())
                } else {
                    Err(invalid())
                });
            }
            this.filled += buf.filled().len();
            if this.filled != this.packet.len() {
                continue;
            }
            if this.filled == 2 {
                let n = usize::from(u16::from_be_bytes([this.packet[0], this.packet[1]]));
                if n < 32 || !n.is_multiple_of(BLOCK) {
                    return Poll::Ready(Err(invalid()));
                }
                this.packet.resize(n, 0);
                this.filled = 0;
            } else {
                let body = this.rx.open(&mut this.packet)?;
                this.plain = 2..2 + body.len();
            }
        }
    }
}

/// Both directions and Apple input must switch generations together.
pub(crate) struct Activated {
    pub rx: Direction,
    pub tx: Direction,
    pub input: Zeroizing<[u8; BLOCK]>,
}

pub(crate) async fn negotiate(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    key: &[u8; 16],
    viewer: &[u8],
) -> io::Result<Activated> {
    stream.write_all(viewer).await?;
    stream
        .write_all(&[
            0x12, 0, 0, 1, 0, 1, 0, 1, 0, 0, 0, 1, 0x12, 0, 0, 2, 0, 1, 0, 0,
        ])
        .await?;
    stream.flush().await?;
    let mut header = [0u8; 16];
    stream.read_exact(&mut header).await?;
    if header != [0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 0x4f] {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected Apple encryption acknowledgement",
        ));
    }
    let _generation = stream.read_u32().await?;
    let wrap = Aes128::new(key.into());
    let mut next = Zeroizing::new([0; BLOCK]);
    let mut iv = Zeroizing::new([0; BLOCK]);
    for b in [&mut *next, &mut *iv] {
        stream.read_exact(b).await?;
        wrap.decrypt_block(Block::<Aes128>::from_mut_slice(b));
    }
    Ok(Activated {
        rx: Direction::new(&next, &iv),
        tx: Direction::new(&next, &iv),
        input: next,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_records_reject_damage_and_replay() {
        let new = || Direction::new(&[0x42; 16], &[3; 16]);
        let (mut sender, mut reader) = (new(), new());
        for n in [1, 10, 11, 16, 128, 65498] {
            let body = vec![7; n];
            let mut wire = sender.seal(&body).unwrap();

            assert_eq!(reader.open(&mut wire[2..]).unwrap(), body);
        }
        let mut record = new().seal(b"hello").unwrap();
        let mut replay = record.clone();
        let mut reader = new();
        reader.open(&mut record[2..]).unwrap();
        assert!(reader.open(&mut replay[2..]).is_err());
        let mut bad = new().seal(b"example").unwrap();
        bad[3] ^= 1;
        assert!(new().open(&mut bad[2..]).is_err());
        assert!(new().seal(&[0; 65500]).is_err());
    }

    #[tokio::test]
    async fn split_records_and_truncated_streams() {
        let new = || Direction::new(&[42; 16], &[5; 16]);
        let mut tx = new();
        let (mut w, r) = tokio::io::duplex(1);
        let task = tokio::spawn(async move {
            for part in [b"abc".as_slice(), b"defg"] {
                w.write_all(&tx.seal(part).unwrap()).await.unwrap();
            }
        });
        let mut reader = Reader::new(r, new());
        let mut all = Vec::new();
        reader.read_to_end(&mut all).await.unwrap();
        task.await.unwrap();
        assert_eq!(all, b"abcdefg");
        for broken in [vec![0], vec![0, 0], vec![0, 32, 3], vec![0, 33]] {
            assert!(
                Reader::new(broken.as_slice(), new())
                    .read_u8()
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn activation_changes_both_records_and_input_together() {
        let (mut a, mut b) = tokio::io::duplex(256);
        let old = [3u8; 16];
        let key = [7u8; 16];
        let iv = [21u8; 16];
        b.write_all(&[
            0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 0x4f, 0, 0, 0, 1,
        ])
        .await
        .unwrap();
        for mut block in [key, iv] {
            Aes128::new((&old).into()).encrypt_block(Block::<Aes128>::from_mut_slice(&mut block));
            b.write_all(&block).await.unwrap();
        }
        let mut active = negotiate(&mut a, &old, &[33]).await.unwrap();
        assert_eq!(*active.input, key);
        let mut wire = Direction::new(&key, &iv).seal(b"reply").unwrap();
        assert_eq!(active.rx.open(&mut wire[2..]).unwrap(), b"reply");
        let mut out = active.tx.seal(b"request").unwrap();
        assert_eq!(
            Direction::new(&key, &iv).open(&mut out[2..]).unwrap(),
            b"request"
        );
    }

    #[tokio::test]
    async fn plaintext_is_not_a_negotiation_fallback() {
        let (mut a, mut b) = tokio::io::duplex(256);
        b.write_all(&[0; 16]).await.unwrap();
        assert!(negotiate(&mut a, &[1; 16], &[33]).await.is_err());
    }
}
