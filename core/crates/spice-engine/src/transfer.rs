//! Single-file vdagent uploads. The caller owns the reader (including Android
//! content URIs). START and each write wait for credit before the next read.
//! The final DATA packet is not an acknowledgement: only the guest can finish.
use super::{Error, Result, Session, agent, control, u32_at};
use std::time::Duration;
use tokio::{
    sync::oneshot,
    time::{self, Instant},
};

const START: u32 = 10;
pub(super) const STATUS: u32 = 11;
const DATA: u32 = 12;
const CAN_SEND_DATA: u32 = 0;
const CANCELLED: u32 = 1;
const SUCCESS: u32 = 3;
const DISABLED: u32 = 7;

const MAX_WRITE: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(30);
// Each DATA fits in one token, so cancelling cannot leave a partial message.
const PER_PACKET: usize = agent::CHUNK - agent::HEADER - 12;
type Reply = oneshot::Sender<Result<bool>>;

pub(super) enum Command {
    Start(u32, String, u64),
    Write(u32, Vec<u8>),
    Finish(u32),
    Cancel(u32),
}

impl Session {
    async fn upload_command(&self, command: Command) -> Result<()> {
        if self.input.is_none() {
            return Err(Error::Input);
        }
        let (tx, rx) = oneshot::channel();
        time::timeout(TIMEOUT, async {
            self.agent_commands
                .send((control::Command::Upload(command), tx))
                .await
                .map_err(|_| Error::Closed)?;
            if rx.await.map_err(|_| Error::Closed)?? {
                Ok(())
            } else {
                Err(Error::Input)
            }
        })
        .await
        .map_err(|_| Error::Timeout)?
    }

    /// Pass a fresh, nonzero transfer ID and a basename, never a local path.
    /// Returns only after CAN_SEND_DATA and the first data token are available.
    pub async fn start_upload(&self, id: u32, name: String, size: u64) -> Result<()> {
        if !valid_name(&name) || id == 0 {
            return Err(Error::Input);
        }
        self.upload_command(Command::Start(id, name, size)).await
    }

    /// Supply at most 64 KiB per call. Wait for the write before reading again.
    pub async fn write_upload(&self, id: u32, chunk: Vec<u8>) -> Result<()> {
        if chunk.is_empty() || chunk.len() > MAX_WRITE {
            return Err(Error::Input);
        }
        self.upload_command(Command::Write(id, chunk)).await
    }

    /// For a zero-byte file this also sends the required empty DATA packet.
    pub async fn finish_upload(&self, id: u32) -> Result<()> {
        self.upload_command(Command::Finish(id)).await
    }

    pub async fn cancel_upload(&self, id: u32) -> Result<()> {
        self.upload_command(Command::Cancel(id)).await
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name.trim() == name
        && !name.ends_with('.')
        && !name.contains(['/', '\\', ':'])
        && !name.chars().any(char::is_control)
}

enum Phase {
    Announce(String),
    Permission,
    Ready,
    Writing(Vec<u8>, usize),
    AwaitSuccess,
    Confirmed,
}

struct Active {
    id: u32,
    remaining: u64,
    phase: Phase,
    reply: Option<Reply>,
    deadline: Instant,
}

impl Active {
    fn answer(&mut self, result: Result<bool>) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(result);
        }
    }
}

#[derive(Default)]
pub(super) struct Transfer {
    active: Option<Active>,
    cancel: Option<u32>,
    pub(super) disabled: bool,
}

impl Transfer {
    pub(super) fn apply(&mut self, command: Command, reply: Reply) {
        if reply.is_closed() {
            return;
        }
        if let Command::Start(id, name, size) = command {
            if self.active.is_some() || self.cancel.is_some() || id == 0 || !valid_name(&name) {
                let _ = reply.send(Err(Error::Input));
                return;
            }
            self.active = Some(Active {
                id,
                remaining: size,
                phase: Phase::Announce(name),
                reply: Some(reply),
                deadline: Instant::now() + TIMEOUT,
            });
            return;
        }
        let Some(upload) = &mut self.active else {
            let _ = reply.send(Err(Error::Input));
            return;
        };
        if let Command::Cancel(id) = command {
            if id == upload.id && !matches!(upload.phase, Phase::Confirmed) {
                self.abort(Error::Input);
                let _ = reply.send(Ok(true));
            } else {
                let _ = reply.send(Err(Error::Input));
            }
            return;
        }
        if upload.reply.is_some() {
            let _ = reply.send(Err(Error::Input));
            return;
        }
        match command {
            Command::Write(id, bytes)
                if id == upload.id
                    && matches!(upload.phase, Phase::Ready)
                    && !bytes.is_empty()
                    && bytes.len() <= MAX_WRITE
                    && bytes.len() as u64 <= upload.remaining =>
            {
                upload.phase = Phase::Writing(bytes, 0);
            }
            Command::Finish(id) if id == upload.id => match upload.phase {
                Phase::Ready if upload.remaining == 0 => {
                    upload.phase = Phase::Writing(Vec::new(), 0)
                }
                Phase::AwaitSuccess => (),
                Phase::Confirmed => {
                    self.active = None;
                    let _ = reply.send(Ok(true));
                    return;
                }
                _ => {
                    self.abort(Error::Input);
                    let _ = reply.send(Err(Error::Input));
                    return;
                }
            },
            _ => {
                let _ = reply.send(Err(Error::Input));
                return;
            }
        }
        upload.reply = Some(reply);
        upload.deadline = Instant::now() + TIMEOUT;
    }

    // Polled by the main channel's select loop, including while no packets
    // arrive. Dropping a caller future revokes a pending upload immediately.
    pub(super) async fn timeout(&mut self) {
        let Some(upload) = &mut self.active else {
            return std::future::pending().await;
        };
        let timer = time::sleep_until(upload.deadline);
        if let Some(reply) = &mut upload.reply {
            tokio::select! {
                _ = timer => (),
                _ = reply.closed() => (),
            }
        } else {
            timer.await;
        }
    }

    pub(super) fn abort(&mut self, error: Error) {
        if let Some(mut upload) = self.active.take() {
            if !matches!(upload.phase, Phase::Announce(_) | Phase::Confirmed) {
                self.cancel = Some(upload.id);
            }
            upload.answer(Err(error));
        }
    }

    pub(super) fn status(&mut self, data: &[u8]) -> Result<()> {
        let id = u32_at(data, 0)?;
        let result = u32_at(data, 4)?;
        let Some(upload) = &mut self.active else {
            return Ok(());
        };
        if upload.id != id || matches!(upload.phase, Phase::Announce(_)) {
            return Ok(());
        }
        match result {
            CAN_SEND_DATA if matches!(upload.phase, Phase::Permission) => {
                upload.phase = Phase::Ready;
            }
            CAN_SEND_DATA => (), // Never grant a second writer.
            SUCCESS if matches!(upload.phase, Phase::AwaitSuccess) => {
                if upload.reply.is_some() {
                    upload.answer(Ok(true));
                    self.active = None;
                } else {
                    upload.phase = Phase::Confirmed;
                }
            }
            SUCCESS if matches!(upload.phase, Phase::Confirmed) => (),
            _ => {
                self.disabled |= result == DISABLED;
                upload.answer(Err(Error::Input));
                self.active = None;
            }
        }
        Ok(())
    }

    /// Called with one available token after the previous writer has returned.
    pub(super) fn next_packet(&mut self) -> Option<Vec<u8>> {
        if self.active.as_ref().is_some_and(|upload| {
            Instant::now() >= upload.deadline || upload.reply.as_ref().is_some_and(Reply::is_closed)
        }) {
            self.abort(Error::Timeout);
        }
        if let Some(id) = self.cancel.take() {
            let mut body = id.to_le_bytes().to_vec();
            body.extend(CANCELLED.to_le_bytes());
            return Some(agent::packet(STATUS, &body));
        }
        let upload = self.active.as_mut()?;
        let mut body = upload.id.to_le_bytes().to_vec();
        match &mut upload.phase {
            Phase::Announce(name) => {
                // GLib key file, including the terminator used by spice-gtk.
                body.extend(
                    format!(
                        "[vdagent-file-xfer]\nname={name}\nsize={}\n\0",
                        upload.remaining
                    )
                    .as_bytes(),
                );
                upload.phase = Phase::Permission;
                Some(agent::packet(START, &body))
            }
            Phase::Ready => {
                upload.answer(Ok(true));
                None
            }
            Phase::Writing(bytes, offset) => {
                let n = (bytes.len() - *offset).min(PER_PACKET);
                body.extend((n as u64).to_le_bytes());
                body.extend(&bytes[*offset..*offset + n]);
                *offset += n;
                upload.remaining -= n as u64;
                if *offset == bytes.len() {
                    if upload.remaining == 0 {
                        upload.phase = Phase::AwaitSuccess;
                        // An empty DATA originates from finish_upload, which must
                        // stay pending until the guest confirms success.
                        if n != 0 {
                            upload.answer(Ok(true));
                        }
                    } else {
                        upload.phase = Phase::Ready;
                    }
                }
                Some(agent::packet(DATA, &body))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent::Agent;
    use tokio::sync::oneshot::{Receiver, error::TryRecvError};

    fn connected(credits: u32, caps: u32) -> Agent {
        let mut a = Agent::default();
        a.handle(115, &(credits + 1).to_le_bytes()).unwrap();
        assert_eq!(a.next_packet().unwrap().0, 106);
        assert_eq!(u32_at(&packet(&mut a), 4).unwrap(), 6);
        let mut body = 0u32.to_le_bytes().to_vec();
        body.extend(caps.to_le_bytes());
        a.handle(109, &agent::packet(6, &body)).unwrap();
        a
    }

    fn packet(a: &mut Agent) -> Vec<u8> {
        let (kind, packet) = a.next_packet().unwrap();
        assert_eq!(kind, 107);
        assert!(packet.len() <= agent::CHUNK);
        assert_eq!(
            u32_at(&packet, 16).unwrap() as usize,
            packet.len() - agent::HEADER
        );
        packet
    }

    fn call(a: &mut Agent, command: Command) -> Receiver<Result<bool>> {
        let (tx, rx) = oneshot::channel();
        a.upload(command, tx);
        rx
    }

    fn status(a: &mut Agent, id: u32, result: u32) {
        let mut body = id.to_le_bytes().to_vec();
        body.extend(result.to_le_bytes());
        let message = agent::packet(STATUS, &body);
        for chunk in message.chunks(7) {
            a.handle(109, chunk).unwrap();
        }
    }

    fn allow(a: &mut Agent, size: u64) {
        let mut started = call(a, Command::Start(1, "a".into(), size));
        packet(a);
        status(a, 1, CAN_SEND_DATA);
        assert!(a.next_packet().is_none());
        assert!(started.try_recv().unwrap().unwrap());
    }

    #[test]
    fn permission_and_tokens_gate_each_read_and_success_requires_the_final_status() {
        let mut a = connected(1, 1);
        let mut start = call(&mut a, Command::Start(9, "传输.txt".into(), 2021));
        let mut expected = 9u32.to_le_bytes().to_vec();
        expected.extend("[vdagent-file-xfer]\nname=传输.txt\nsize=2021\n\0".as_bytes());
        assert_eq!(packet(&mut a), agent::packet(START, &expected));
        assert!(
            call(&mut a, Command::Write(9, vec![1]))
                .try_recv()
                .unwrap()
                .is_err()
        );
        status(&mut a, 2, CAN_SEND_DATA);
        assert!(matches!(start.try_recv(), Err(TryRecvError::Empty)));
        status(&mut a, 9, CAN_SEND_DATA);
        assert!(a.next_packet().is_none());
        assert!(matches!(start.try_recv(), Err(TryRecvError::Empty)));
        a.handle(110, &1u32.to_le_bytes()).unwrap();
        assert!(a.next_packet().is_none());
        assert!(start.try_recv().unwrap().unwrap());
        let mut write = call(&mut a, Command::Write(9, vec![0x2a; 2020]));
        let first = packet(&mut a);
        assert_eq!(first.len(), 2048);
        assert_eq!(u32_at(&first, 4).unwrap(), DATA);
        assert_eq!(u32_at(&first, 20).unwrap(), 9);
        assert_eq!(&first[24..32], &2016u64.to_le_bytes());
        assert_eq!(&first[32..], &[0x2a; 2016]);
        assert!(a.next_packet().is_none());
        assert!(matches!(write.try_recv(), Err(TryRecvError::Empty)));
        a.handle(110, &1u32.to_le_bytes()).unwrap();
        assert_eq!(&packet(&mut a)[32..], &[0x2a; 4]);
        assert!(a.next_packet().is_none());
        assert!(matches!(write.try_recv(), Err(TryRecvError::Empty)));
        a.handle(110, &1u32.to_le_bytes()).unwrap();
        assert!(a.next_packet().is_none());
        assert!(write.try_recv().unwrap().unwrap());
        let mut last = call(&mut a, Command::Write(9, vec![99]));
        assert_eq!(&packet(&mut a)[32..], &[99]);
        assert!(last.try_recv().unwrap().unwrap());
        let mut finish = call(&mut a, Command::Finish(9));
        status(&mut a, 3, SUCCESS);
        assert!(matches!(finish.try_recv(), Err(TryRecvError::Empty)));
        status(&mut a, 9, SUCCESS);
        assert!(finish.try_recv().unwrap().unwrap());
    }

    #[test]
    fn unsupported_and_unsafe_names_are_rejected_before_start() {
        for caps in [0, 1 << 13] {
            let mut a = connected(5, caps);
            assert!(!a.status().upload);
            assert!(
                call(&mut a, Command::Start(1, "a".into(), 1))
                    .try_recv()
                    .unwrap()
                    .is_err()
            );
            assert!(a.next_packet().is_none());
        }
        let mut a = connected(5, 1);
        for name in [
            "",
            ".",
            "..",
            "../a",
            "a\\b",
            "c:d",
            " x",
            "a\0b",
            "a\nsize=5",
        ] {
            assert!(
                call(&mut a, Command::Start(1, name.into(), 1))
                    .try_recv()
                    .unwrap()
                    .is_err()
            );
        }
        assert!(a.next_packet().is_none());
        let mut start = call(&mut a, Command::Start(1, "a".into(), 1));
        packet(&mut a);
        status(&mut a, 1, DISABLED);
        assert!(start.try_recv().unwrap().is_err());
        assert!(!a.status().upload);
    }

    #[test]
    fn size_mismatch_early_success_and_rejection_cannot_complete_an_upload() {
        let mut a = connected(10, 1);
        allow(&mut a, 1);
        assert!(
            call(&mut a, Command::Write(1, vec![0, 0]))
                .try_recv()
                .unwrap()
                .is_err()
        );
        assert!(
            call(&mut a, Command::Finish(1))
                .try_recv()
                .unwrap()
                .is_err()
        );
        assert_eq!(u32_at(&packet(&mut a), 24).unwrap(), CANCELLED);
        for code in [SUCCESS, CANCELLED, 2, 4, 5, 6] {
            let mut started = call(&mut a, Command::Start(10 + code, "file".into(), 400));
            packet(&mut a);
            status(&mut a, 10 + code, code);
            assert!(started.try_recv().unwrap().is_err());
            assert!(a.next_packet().is_none());
        }
    }

    #[test]
    fn empty_file_sends_one_empty_data_and_still_needs_success() {
        let mut a = connected(2, 1);
        allow(&mut a, 0);
        let mut finish = call(&mut a, Command::Finish(1));
        let empty = packet(&mut a);
        assert_eq!(u32_at(&empty, 4).unwrap(), DATA);
        assert_eq!(&empty[24..], &[0; 8]);
        assert!(matches!(finish.try_recv(), Err(TryRecvError::Empty)));
        status(&mut a, 1, SUCCESS);
        assert!(finish.try_recv().unwrap().unwrap());
    }

    #[test]
    fn guest_may_acknowledge_the_final_data_before_finish_is_called() {
        let mut a = connected(2, 1);
        allow(&mut a, 1);
        let mut write = call(&mut a, Command::Write(1, vec![1]));
        packet(&mut a);
        assert!(write.try_recv().unwrap().unwrap());
        status(&mut a, 1, SUCCESS);
        assert!(
            call(&mut a, Command::Finish(1))
                .try_recv()
                .unwrap()
                .unwrap()
        );
        assert!(
            call(&mut a, Command::Finish(1))
                .try_recv()
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn cancel_discards_the_unsent_tail_and_does_not_spend_missing_credit() {
        let mut a = connected(2, 1);
        allow(&mut a, MAX_WRITE as u64);
        let mut write = call(&mut a, Command::Write(1, vec![1; MAX_WRITE]));
        packet(&mut a);
        assert!(
            call(&mut a, Command::Cancel(1))
                .try_recv()
                .unwrap()
                .unwrap()
        );
        assert!(write.try_recv().unwrap().is_err());
        assert!(a.next_packet().is_none());
        a.handle(110, &10u32.to_le_bytes()).unwrap();
        let cancel = packet(&mut a);
        assert_eq!(u32_at(&cancel, 4).unwrap(), STATUS);
        assert_eq!(u32_at(&cancel, 24).unwrap(), CANCELLED);
        assert!(a.next_packet().is_none());
    }

    #[tokio::test]
    async fn dropped_request_and_timeout_cancel_without_more_server_input() {
        let mut a = connected(6, 1);
        let start = call(&mut a, Command::Start(1, "a".into(), 1));
        packet(&mut a);
        drop(start);
        time::timeout(Duration::from_millis(100), a.upload_timeout())
            .await
            .unwrap();
        a.expire_upload();
        assert_eq!(u32_at(&packet(&mut a), 24).unwrap(), CANCELLED);
        let mut start = call(&mut a, Command::Start(2, "b".into(), 1));
        packet(&mut a);
        a.expire_upload();
        assert!(matches!(start.try_recv(), Ok(Err(Error::Timeout))));
        assert_eq!(u32_at(&packet(&mut a), 24).unwrap(), CANCELLED);
    }
}
