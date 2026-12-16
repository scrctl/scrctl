//! Main-channel vdagent protocol. All integers are little-endian. The SPICE
//! server removes VDIChunkHeader, so a stream starts at VDAgentMessage.
//! See spice-protocol/spice/vd_agent.h and spice-gtk/src/channel-main.c.
use super::{Error, Result, transfer, u32_at};
use std::collections::VecDeque;

pub(super) const HEADER: usize = 20;
pub(super) const CHUNK: usize = 2048; // VD_AGENT_MAX_DATA_SIZE
const MAX_TEXT: usize = 1024 * 1024;
const MAX_BODY: usize = MAX_TEXT + 8; // selection and type

const MONITORS: u32 = 2;
const REPLY: u32 = 3;
const CLIPBOARD: u32 = 4;
const CAPS: u32 = 6;
const GRAB: u32 = 7;
const REQUEST: u32 = 8;
const RELEASE: u32 = 9;
const MAX_CLIPBOARD: u32 = 14;
const UTF8: u32 = 1;

const CAP_MOUSE: u32 = 1;
const CAP_MONITORS: u32 = 1 << 1;
const CAP_REPLY: u32 = 1 << 2;
const CAP_DEMAND: u32 = 1 << 5;
const CAP_SELECTION: u32 = 1 << 6;
const CAP_CRLF: u32 = 1 << 9;
const CAP_MAX_CLIPBOARD: u32 = 1 << 10;
const CAP_XFER_DISABLED: u32 = 1 << 13;
const CAP_XFER_DETAILED_ERRORS: u32 = 1 << 14;
const CAP_NO_RELEASE_ON_REGRAB: u32 = 1 << 16;
const CAP_GRAB_SERIAL: u32 = 1 << 17;
const OUR_CAPS: u32 = CAP_MOUSE
    | CAP_MONITORS
    | CAP_REPLY
    | CAP_DEMAND
    | CAP_SELECTION
    | CAP_XFER_DETAILED_ERRORS
    | CAP_NO_RELEASE_ON_REGRAB
    | CAP_GRAB_SERIAL;

/// Capabilities reported by this guest, independent of local sharing policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub connected: bool,
    pub clipboard: bool,
    pub resize: bool,
    /// No positive upload capability exists. START still needs guest permission.
    pub upload: bool,
}

pub(super) fn packet(kind: u32, data: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(HEADER + data.len());
    bytes.extend(1u32.to_le_bytes());
    bytes.extend(kind.to_le_bytes());
    bytes.extend(0u64.to_le_bytes());
    bytes.extend((data.len() as u32).to_le_bytes());
    bytes.extend(data);
    bytes
}

struct Pending {
    kind: u32,
    bytes: Vec<u8>,
    offset: usize,
}

#[derive(Default)]
pub(super) struct Agent {
    connected: bool,
    start: bool,
    tokens: u32,
    caps: u32,
    incoming: Vec<u8>,
    outgoing: VecDeque<Pending>,
    sharing: bool,
    serial: u32,
    local: Option<String>,
    remote_offer: bool,
    requested: bool,
    received: Option<String>,
    last_received: Option<String>,
    resize_sent: bool,
    resize_reply: Option<bool>,
    transfer: transfer::Transfer,
}

impl Agent {
    pub(super) fn status(&self) -> Status {
        Status {
            connected: self.connected,
            clipboard: self.caps & CAP_DEMAND != 0,
            resize: self.caps & CAP_MONITORS != 0,
            upload: self.connected
                && self.caps != 0
                && self.caps & CAP_XFER_DISABLED == 0
                && !self.transfer.disabled,
        }
    }

    pub(super) fn handle(&mut self, kind: u16, body: &[u8]) -> Result<()> {
        let connect = match kind {
            103 => {
                self.tokens = u32_at(body, 20)?;
                u32_at(body, 16)? != 0
            }
            107 => true,
            108 => {
                // Old AGENT_CONNECTED peers keep the channel's remaining credit.
                // AGENT_CONNECTED_TOKENS replaces it with the new allocation.
                *self = Self {
                    sharing: self.sharing,
                    tokens: self.tokens,
                    ..Self::default()
                };
                false
            }
            109 if self.connected => return self.receive(body),
            110 => {
                self.tokens = self.tokens.saturating_add(u32_at(body, 0)?);
                false
            }
            115 => {
                self.tokens = u32_at(body, 0)?;
                true
            }
            _ => false,
        };
        if connect && !self.connected {
            self.connected = true;
            self.start = true;
            self.announce(true)?;
        }
        Ok(())
    }

    fn announce(&mut self, request: bool) -> Result<()> {
        let mut data = u32::from(request).to_le_bytes().to_vec();
        data.extend(OUR_CAPS.to_le_bytes());
        self.queue(CAPS, &data)
    }

    fn queue(&mut self, kind: u32, data: &[u8]) -> Result<()> {
        // Bound both message count and memory while the server withholds tokens.
        let queued: usize = self.outgoing.iter().map(|p| p.bytes.len()).sum();
        if data.len() > MAX_BODY
            || self.outgoing.len() >= 32
            || queued + HEADER + data.len() > 2 * (HEADER + MAX_BODY)
        {
            return Err(Error::Input);
        }
        let bytes = packet(kind, data);
        self.outgoing.push_back(Pending {
            kind,
            bytes,
            offset: 0,
        });
        Ok(())
    }

    pub(super) fn next_packet(&mut self) -> Option<(u16, Vec<u8>)> {
        if std::mem::take(&mut self.start) {
            return Some((106, u32::MAX.to_le_bytes().to_vec()));
        }
        if self.tokens == 0 {
            return None;
        }
        let Some(msg) = self.outgoing.front_mut() else {
            let data = self.transfer.next_packet()?;
            self.tokens -= 1;
            return Some((107, data));
        };
        let end = (msg.offset + CHUNK).min(msg.bytes.len());
        let data = msg.bytes[msg.offset..end].to_vec();
        self.tokens -= 1;
        msg.offset = end;
        if end == msg.bytes.len() {
            match msg.kind {
                MONITORS => self.resize_sent = true,
                REQUEST => self.requested = true,
                GRAB if self.caps & CAP_GRAB_SERIAL != 0 => {
                    self.serial = self.serial.wrapping_add(1)
                }
                _ => (),
            }
            self.outgoing.pop_front();
        }
        Some((107, data))
    }

    fn receive(&mut self, mut data: &[u8]) -> Result<()> {
        if data.len() > CHUNK {
            return Err(Error::Protocol);
        }
        while !data.is_empty() {
            if self.incoming.len() < HEADER {
                let count = (HEADER - self.incoming.len()).min(data.len());
                self.incoming.extend_from_slice(&data[..count]);
                data = &data[count..];
                if self.incoming.len() != HEADER {
                    break;
                }
            }
            let size = u32_at(&self.incoming, 16)? as usize;
            if u32_at(&self.incoming, 0)? != 1 || size > MAX_BODY {
                return Err(Error::Protocol);
            }
            let count = (HEADER + size - self.incoming.len()).min(data.len());
            self.incoming.extend_from_slice(&data[..count]);
            data = &data[count..];
            if self.incoming.len() == HEADER + size {
                let message = std::mem::take(&mut self.incoming);
                self.message(u32_at(&message, 4)?, &message[HEADER..])?;
            }
        }
        Ok(())
    }

    fn message(&mut self, kind: u32, data: &[u8]) -> Result<()> {
        match kind {
            CAPS => {
                if !data.len().is_multiple_of(4) {
                    return Err(Error::Protocol);
                }
                let request = u32_at(data, 0)? != 0;
                let caps = if data.len() >= 8 { u32_at(data, 4)? } else { 0 };
                if (caps ^ self.caps) & (CAP_DEMAND | CAP_SELECTION | CAP_GRAB_SERIAL) != 0 {
                    self.forget_clipboard();
                    self.serial = 0;
                }
                self.caps = caps;
                if !self.status().upload {
                    self.transfer.abort(Error::Input);
                }
                if request {
                    self.announce(false)?;
                }
                if caps & (CAP_DEMAND | CAP_MAX_CLIPBOARD) == (CAP_DEMAND | CAP_MAX_CLIPBOARD) {
                    self.queue(MAX_CLIPBOARD, &(MAX_TEXT as u32).to_le_bytes())?;
                }
            }
            transfer::STATUS => self.transfer.status(data)?,
            REPLY if self.resize_sent && u32_at(data, 0)? == MONITORS => {
                // vdagentd can acknowledge reception before the display changes.
                self.resize_reply = Some(u32_at(data, 4)? == 1);
                self.resize_sent = false;
            }
            GRAB | REQUEST | RELEASE | CLIPBOARD if self.status().clipboard => {
                self.clipboard(kind, data)?
            }
            _ => (),
        }
        Ok(())
    }

    pub(super) fn upload(
        &mut self,
        cmd: transfer::Command,
        reply: tokio::sync::oneshot::Sender<Result<bool>>,
    ) {
        if self.status().upload {
            self.transfer.apply(cmd, reply);
        } else {
            let _ = reply.send(Err(Error::Input));
        }
    }

    pub(super) async fn upload_timeout(&mut self) {
        self.transfer.timeout().await;
    }

    pub(super) fn expire_upload(&mut self) {
        self.transfer.abort(Error::Timeout);
    }

    pub(super) fn cancel_resize(&mut self) {
        self.outgoing.retain(|p| p.kind != MONITORS);
        self.resize_sent = false;
        self.resize_reply = None;
    }

    pub(super) fn resize(&mut self, width: u16, height: u16) -> Result<()> {
        if !self.status().resize
            || width == 0
            || height == 0
            || usize::from(width) * usize::from(height) > 16_777_216
        {
            return Err(Error::Input);
        }
        self.outgoing.retain(|p| p.kind != MONITORS);
        let mut data = Vec::with_capacity(28);
        // One display, no optional flags, height before width, depth, x and y.
        for value in [1, 0, u32::from(height), u32::from(width), 32, 0, 0] {
            data.extend(value.to_le_bytes());
        }
        self.resize_reply = None;
        self.queue(MONITORS, &data)
    }

    pub(super) fn take_resize_reply(&mut self) -> Option<bool> {
        self.resize_reply.take()
    }

    pub(super) fn take_clipboard(&mut self) -> Option<String> {
        self.received.take()
    }

    fn forget_clipboard(&mut self) {
        self.local = None;
        self.remote_offer = false;
        self.requested = false;
        self.received = None;
        self.last_received = None;
        // Never truncate an already started vdagent message mid-stream.
        self.outgoing
            .retain(|p| p.offset != 0 || !matches!(p.kind, GRAB | REQUEST | RELEASE | CLIPBOARD));
    }

    pub(super) fn set_sharing(&mut self, enabled: bool) -> Result<()> {
        if self.sharing == enabled {
            return Ok(());
        }
        self.sharing = enabled;
        if enabled {
            self.request_clipboard()?;
        } else {
            let local = self.local.is_some();
            let remote = self.remote_offer;
            self.forget_clipboard();
            self.remote_offer = remote;
            if local {
                self.send_clip(RELEASE, &[])?;
            }
        }
        Ok(())
    }

    fn send_clip(&mut self, kind: u32, data: &[u8]) -> Result<()> {
        let mut body = Vec::new();
        if self.caps & CAP_SELECTION != 0 {
            body.extend([0; 4]); // CLIPBOARD, never primary or secondary
        }
        if kind == GRAB && self.caps & CAP_GRAB_SERIAL != 0 {
            body.extend(self.serial.to_le_bytes());
        }
        body.extend(data);
        self.queue(kind, &body)
    }

    pub(super) fn send_clipboard(&mut self, text: &str, automatic: bool) -> Result<()> {
        if automatic && !self.sharing {
            return Ok(());
        }
        if !self.status().clipboard || text.len() > MAX_TEXT || text.contains('\0') {
            return Err(Error::Input);
        }
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        if automatic
            && (self.last_received.as_ref() == Some(&text) || self.local.as_ref() == Some(&text))
        {
            return Ok(());
        }
        if self.caps & CAP_CRLF != 0 && text.len() + text.matches('\n').count() > MAX_TEXT {
            return Err(Error::Input);
        }
        self.forget_clipboard();
        if text.is_empty() {
            return self.send_clip(RELEASE, &[]);
        }
        self.send_clip(GRAB, &UTF8.to_le_bytes())?;
        self.local = Some(text);
        Ok(())
    }

    pub(super) fn request_clipboard(&mut self) -> Result<bool> {
        if !self.remote_offer {
            return Ok(false);
        }
        if !self.requested && !self.outgoing.iter().any(|p| p.kind == REQUEST) {
            self.send_clip(REQUEST, &UTF8.to_le_bytes())?;
        }
        Ok(true)
    }

    fn clipboard(&mut self, kind: u32, mut data: &[u8]) -> Result<()> {
        if self.caps & CAP_SELECTION != 0 {
            let (selection, payload) = data.split_first_chunk::<4>().ok_or(Error::Protocol)?;
            if selection[0] != 0 {
                return Ok(());
            }
            data = payload;
        }
        match kind {
            GRAB => {
                if self.caps & CAP_GRAB_SERIAL != 0 {
                    if u32_at(data, 0)? != self.serial {
                        return Ok(());
                    }
                    self.serial = self.serial.wrapping_add(1);
                    data = &data[4..];
                }
                if !data.len().is_multiple_of(4) {
                    return Err(Error::Protocol);
                }
                // A peer grab implicitly revokes our claim. Do not send RELEASE.
                self.forget_clipboard();
                self.remote_offer = data
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|t| u32::from_le_bytes(*t) == UTF8);
                if self.sharing {
                    self.request_clipboard()?;
                }
            }
            RELEASE => {
                self.remote_offer = false;
                self.requested = false;
                self.outgoing.retain(|p| p.kind != REQUEST);
            }
            REQUEST => {
                let mut reply = Vec::new();
                if u32_at(data, 0)? == UTF8
                    && let Some(text) = &self.local
                {
                    reply.extend(UTF8.to_le_bytes());
                    if self.caps & CAP_CRLF != 0 {
                        reply.extend(text.replace('\n', "\r\n").as_bytes());
                    } else {
                        reply.extend(text.as_bytes());
                    }
                } else {
                    reply.extend(0u32.to_le_bytes()); // VD_AGENT_CLIPBOARD_NONE
                }
                self.send_clip(CLIPBOARD, &reply)?;
            }
            CLIPBOARD if std::mem::take(&mut self.requested) => {
                if u32_at(data, 0)? != UTF8 {
                    return Ok(());
                }
                let text = data[4..].strip_suffix(&[0]).unwrap_or(&data[4..]);
                // Linux vdagentd answers with an empty body when rejecting an
                // over-limit clipboard. Do not treat that as a request to clear ours.
                if text.is_empty() || text.len() > MAX_TEXT || text.contains(&0) {
                    return Ok(());
                }
                if let Ok(text) = std::str::from_utf8(text) {
                    let text = text.replace("\r\n", "\n").replace('\r', "\n");
                    self.last_received = Some(text.clone());
                    self.received = Some(text);
                }
            }
            _ => (),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    fn message(kind: u32, body: &[u8]) -> Vec<u8> {
        let mut bytes = words(&[1, kind, 0, 0, body.len() as u32]);
        bytes.extend(body);
        bytes
    }

    fn data(agent: &mut Agent) -> Vec<u8> {
        let (kind, b) = agent.next_packet().unwrap();
        assert_eq!(kind, 107);
        assert!(b.len() <= CHUNK);
        b
    }

    fn connected(caps: u32, tokens: u32) -> Agent {
        let mut agent = Agent::default();
        agent.handle(115, &(tokens + 1).to_le_bytes()).unwrap();
        assert_eq!(agent.next_packet().unwrap(), (106, vec![255; 4]));
        assert_eq!(data(&mut agent), message(CAPS, &words(&[1, OUR_CAPS])));
        agent
            .handle(109, &message(CAPS, &words(&[0, caps])))
            .unwrap();
        agent
    }

    #[test]
    fn start_waits_for_credit_and_caps_survive_arbitrary_fragmentation() {
        let mut a = Agent::default();
        let mut init = [0u8; 32];
        init[16] = 1;
        a.handle(103, &init).unwrap();
        assert_eq!(a.next_packet().unwrap().0, 106);
        assert!(a.next_packet().is_none());
        a.handle(110, &words(&[3])).unwrap();
        let ours = data(&mut a);
        assert_eq!(u32_at(&ours, 24).unwrap() & 1, 1);
        let mut stream = message(
            CAPS,
            &words(&[1, CAP_DEMAND | CAP_MONITORS | CAP_MAX_CLIPBOARD, 0]),
        );
        stream.extend(message(GRAB, &words(&[UTF8])));
        for chunk in stream.chunks(3) {
            a.handle(109, chunk).unwrap();
        }
        assert_eq!(
            a.status(),
            Status {
                connected: true,
                clipboard: true,
                resize: true,
                upload: true,
            }
        );
        assert_eq!(data(&mut a), message(CAPS, &words(&[0, OUR_CAPS])));
        assert_eq!(
            data(&mut a),
            message(MAX_CLIPBOARD, &words(&[MAX_TEXT as u32]))
        );
        assert!(a.request_clipboard().unwrap());
        assert!(a.next_packet().is_none());
        a.handle(107, &[]).unwrap();
        a.handle(110, &words(&[1])).unwrap();
        assert_eq!(data(&mut a), message(REQUEST, &words(&[UTF8])));
    }

    #[test]
    fn default_is_manual_and_automatic_sync_suppresses_echo() {
        let mut a = connected(CAP_DEMAND, 12);
        a.send_clipboard("private", true).unwrap();
        let mut content = words(&[UTF8]);
        content.extend("中文\r\n🙂".as_bytes());
        a.handle(109, &message(CLIPBOARD, &content)).unwrap();
        assert!(a.take_clipboard().is_none());
        a.handle(109, &message(GRAB, &words(&[UTF8]))).unwrap();
        assert!(a.next_packet().is_none());
        assert!(a.request_clipboard().unwrap());
        assert_eq!(data(&mut a), message(REQUEST, &words(&[UTF8])));
        for piece in message(CLIPBOARD, &content).chunks(1) {
            a.handle(109, piece).unwrap();
        }
        assert_eq!(a.take_clipboard().as_deref(), Some("中文\n🙂"));
        a.send_clipboard("manual", false).unwrap();
        assert_eq!(data(&mut a), message(GRAB, &words(&[UTF8])));
        assert!(a.next_packet().is_none());
        a.handle(109, &message(REQUEST, &words(&[UTF8]))).unwrap();
        assert_eq!(&data(&mut a)[HEADER + 4..], b"manual");
        a.set_sharing(true).unwrap();
        a.handle(109, &message(GRAB, &words(&[UTF8]))).unwrap();
        assert_eq!(data(&mut a), message(REQUEST, &words(&[UTF8])));
        a.handle(109, &message(CLIPBOARD, &content)).unwrap();
        a.send_clipboard("中文\r\n🙂", true).unwrap();
        assert!(a.next_packet().is_none());
        a.send_clipboard("next", true).unwrap();
        assert_eq!(data(&mut a), message(GRAB, &words(&[UTF8])));
        a.handle(109, &message(REQUEST, &words(&[UTF8]))).unwrap();
        a.set_sharing(false).unwrap();
        assert_eq!(data(&mut a), message(RELEASE, &[]));
        a.handle(109, &message(REQUEST, &words(&[UTF8]))).unwrap();
        assert_eq!(data(&mut a), message(CLIPBOARD, &words(&[0])));
    }

    #[test]
    fn selection_serial_and_crlf_use_peer_capabilities() {
        let mut a = connected(CAP_DEMAND | CAP_SELECTION | CAP_GRAB_SERIAL | CAP_CRLF, 10);
        a.set_sharing(true).unwrap();
        a.handle(109, &message(GRAB, &words(&[1, 0, UTF8])))
            .unwrap();
        a.handle(109, &message(GRAB, &words(&[0, 5, UTF8])))
            .unwrap();
        assert!(a.next_packet().is_none());
        a.handle(109, &message(GRAB, &words(&[0, 0, UTF8])))
            .unwrap();
        assert_eq!(data(&mut a), message(REQUEST, &words(&[0, UTF8])));
        a.handle(109, &message(RELEASE, &words(&[0]))).unwrap();
        assert!(!a.request_clipboard().unwrap());
        a.send_clipboard("a\nb", false).unwrap();
        assert_eq!(data(&mut a), message(GRAB, &words(&[0, 1, UTF8])));
        a.handle(109, &message(REQUEST, &words(&[0, UTF8])))
            .unwrap();
        let mut body = words(&[0, UTF8]);
        body.extend(b"a\r\nb");
        assert_eq!(data(&mut a), message(CLIPBOARD, &body));
    }

    #[test]
    fn one_token_per_chunk_and_no_replay_after_agent_reconnects() {
        let mut a = connected(CAP_DEMAND, 2);
        let text = "汉".repeat(1500);
        a.send_clipboard(&text, false).unwrap();
        data(&mut a);
        a.handle(109, &message(REQUEST, &words(&[UTF8]))).unwrap();
        let mut bytes = data(&mut a);
        assert_eq!(bytes.len(), CHUNK);
        assert!(a.next_packet().is_none());
        a.handle(110, &words(&[3])).unwrap();
        bytes.extend(data(&mut a));
        bytes.extend(data(&mut a));
        let mut expected = words(&[UTF8]);
        expected.extend(text.as_bytes());
        assert_eq!(bytes, message(CLIPBOARD, &expected));
        a.handle(109, &message(REQUEST, &words(&[UTF8]))).unwrap();
        data(&mut a);
        a.handle(109, &message(GRAB, &words(&[UTF8]))[..12])
            .unwrap();
        a.handle(108, &[]).unwrap();
        assert_eq!(a.status(), Status::default());
        a.handle(115, &words(&[5])).unwrap();
        assert_eq!(a.next_packet().unwrap().0, 106);
        data(&mut a);
        a.handle(109, &message(CAPS, &words(&[0, CAP_DEMAND])))
            .unwrap();
        a.handle(109, &message(REQUEST, &words(&[UTF8]))).unwrap();
        assert_eq!(data(&mut a), message(CLIPBOARD, &words(&[0])));
        assert!(a.next_packet().is_none());
    }

    #[test]
    fn cancelled_request_is_not_sent_when_credit_returns() {
        let mut a = connected(CAP_MONITORS, 1);
        a.tokens = 0;
        a.resize(800, 600).unwrap();
        a.cancel_resize();
        a.tokens = 1;
        assert!(a.next_packet().is_none());
    }
    #[test]
    fn resize_requires_support_and_only_a_monitor_reply_acknowledges_it() {
        assert!(connected(0, 1).resize(800, 600).is_err());
        let mut a = connected(CAP_MONITORS | CAP_REPLY, 3);
        assert!(a.resize(0, 600).is_err());
        assert!(a.resize(8192, 8192).is_err());
        a.resize(800, 600).unwrap();
        a.resize(1920, 1080).unwrap();
        assert_eq!(
            data(&mut a),
            message(MONITORS, &words(&[1, 0, 1080, 1920, 32, 0, 0]))
        );
        a.handle(109, &message(REPLY, &words(&[5, 1]))).unwrap();
        assert_eq!(a.take_resize_reply(), None);
        a.handle(109, &message(REPLY, &words(&[MONITORS, 1])))
            .unwrap();
        assert_eq!(a.take_resize_reply(), Some(true));
        assert_eq!(a.take_resize_reply(), None);
        a.resize(800, 600).unwrap();
        data(&mut a);
        a.handle(109, &message(REPLY, &words(&[MONITORS, 2])))
            .unwrap();
        assert_eq!(a.take_resize_reply(), Some(false));
    }

    #[test]
    fn large_remote_text_is_delivered_once_and_empty_rejection_is_ignored() {
        let mut a = connected(CAP_DEMAND, 2);
        a.set_sharing(true).unwrap();
        a.handle(109, &message(GRAB, &words(&[UTF8]))).unwrap();
        data(&mut a);
        let text = "字".repeat(2048);
        let mut body = words(&[UTF8]);
        body.extend(text.as_bytes());
        for chunk in message(CLIPBOARD, &body).chunks(CHUNK) {
            a.handle(109, chunk).unwrap();
        }
        assert_eq!(a.take_clipboard(), Some(text));
        assert!(a.take_clipboard().is_none());
        assert!(a.request_clipboard().unwrap());
        data(&mut a);
        a.handle(109, &message(CLIPBOARD, &words(&[UTF8]))).unwrap();
        assert!(a.take_clipboard().is_none());
    }

    #[test]
    fn bounded_messages_and_invalid_text() {
        let mut a = connected(CAP_DEMAND, 2);
        assert!(a.send_clipboard(&"a".repeat(MAX_TEXT + 1), false).is_err());
        assert!(a.send_clipboard("a\0b", false).is_err());
        a.handle(109, &message(GRAB, &words(&[UTF8]))).unwrap();
        a.request_clipboard().unwrap();
        data(&mut a);
        a.handle(109, &message(CLIPBOARD, &[1, 0, 0, 0, 255]))
            .unwrap();
        assert!(a.take_clipboard().is_none());
        assert!(a.handle(109, &vec![0; CHUNK + 1]).is_err());
        assert!(
            a.handle(109, &words(&[1, CLIPBOARD, 0, 0, u32::MAX]))
                .is_err()
        );
        assert!(
            connected(0, 0)
                .handle(109, &words(&[2, CAPS, 0, 0, 0]))
                .is_err()
        );
    }
}
