use crate::{Config, Error, Media, channel::Channel};
use std::{collections::BTreeMap, fmt::Write, net::SocketAddr};

pub(crate) struct Client {
    channel: Channel,
    sequence: u32,
    host: String,
    session: Option<String>,
}

impl Client {
    pub fn new(config: &Config<'_>) -> Result<Self, Error> {
        Ok(Self {
            channel: Channel::new(config)?,
            sequence: 0,
            host: match config.peer {
                SocketAddr::V4(addr) => addr.ip().to_string(),
                SocketAddr::V6(addr) => format!("[{}]", addr.ip()),
            },
            session: None,
        })
    }

    pub fn request(
        &mut self,
        method: &'static str,
        target: &str,
        body: &str,
    ) -> Result<Reply, Error> {
        self.sequence += 1;
        let mut text = format!(
            "{method} {target} RTSP/1.0\r\nCSeq: {}\r\nHost: {}\r\nX-GS-ClientVersion: 14\r\n",
            self.sequence, self.host
        );
        if let Some(id) = &self.session {
            write!(text, "Session: {id}\r\n").unwrap();
        }
        match method {
            "DESCRIBE" => text.push_str("Accept: application/sdp\r\n"),
            // This is a GameStream transport marker. Sunshine learns the actual
            // source ports from the UDP pings and ENet connection after PLAY.
            "SETUP" => text.push_str("Transport: unicast;X-GS-ClientPort=50000-50001\r\n"),
            "ANNOUNCE" => write!(
                text,
                "Content-type: application/sdp\r\nContent-length: {}\r\n",
                body.len()
            )
            .unwrap(),
            _ => {}
        }
        text.push_str("\r\n");
        text.push_str(body);
        let response = self.channel.exchange(method, self.sequence, &text)?;
        Reply::parse(&response, method, self.sequence)
    }

    pub fn setup(&mut self, target: &str) -> Result<Reply, Error> {
        let reply = self.request("SETUP", target, "")?;
        let id = reply
            .header("session")?
            .split(';')
            .next()
            .unwrap_or_default()
            .trim();
        if !(1..=128).contains(&id.len())
            || !id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"$-_.+".contains(&c))
        {
            return Err(Error::Protocol("invalid RTSP session identifier"));
        }
        if let Some(previous) = &self.session {
            if previous != id {
                return Err(Error::Protocol("session changed between SETUPs"));
            }
        } else {
            self.session = Some(id.to_owned());
        }
        Ok(reply)
    }
}

pub(crate) struct Reply {
    headers: BTreeMap<String, String>,
    pub body: String,
}

impl Reply {
    fn parse(text: &str, method: &'static str, sequence: u32) -> Result<Self, Error> {
        let (head, body) = text
            .split_once("\r\n\r\n")
            .ok_or(Error::Protocol("missing header terminator"))?;
        let mut lines = head.split("\r\n");
        let mut first = lines.next().unwrap_or_default().split_ascii_whitespace();
        if first.next() != Some("RTSP/1.0") {
            return Err(Error::Protocol("invalid status line"));
        }
        let status = first
            .next()
            .filter(|s| s.len() == 3)
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or(Error::Protocol("invalid status code"))?;
        if status != 200 {
            return Err(Error::Rejected { method, status });
        }

        let mut headers = BTreeMap::new();
        for line in lines {
            let (name, value) = line
                .split_once(':')
                .ok_or(Error::Protocol("invalid header"))?;
            if headers.len() >= 64
                || name.is_empty()
                || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
                || value.bytes().any(|c| c.is_ascii_control() && c != b'\t')
                || headers
                    .insert(name.to_ascii_lowercase(), value.trim().to_owned())
                    .is_some()
            {
                return Err(Error::Protocol("invalid or duplicate header"));
            }
        }
        let reply = Self {
            headers,
            body: body.to_owned(),
        };
        if reply.header("cseq")?.parse::<u32>().ok() != Some(sequence) {
            return Err(Error::Protocol("mismatched CSeq"));
        }
        // Sunshine frames the whole message and omits Content-Length even on
        // DESCRIBE, but an explicit length still has to match exactly.
        if let Some(length) = reply.headers.get("content-length")
            && length.parse::<usize>().ok() != Some(body.len())
        {
            return Err(Error::Protocol("mismatched Content-Length"));
        }
        Ok(reply)
    }

    pub fn header(&self, name: &'static str) -> Result<&str, Error> {
        self.headers
            .get(name)
            .map(String::as_str)
            .ok_or(Error::MissingHeader(name))
    }

    pub fn endpoint(&self, mut peer: SocketAddr) -> Result<SocketAddr, Error> {
        let transport = self.header("transport")?;
        if transport.contains(',') {
            return Err(Error::Protocol("ambiguous transport"));
        }
        let mut ports = transport
            .split(';')
            .filter_map(|field| field.split_once('='))
            .filter(|(name, _)| name.trim().eq_ignore_ascii_case("server_port"))
            .map(|(_, value)| value.trim());
        let value = ports.next().ok_or(Error::Protocol("missing server_port"))?;
        if ports.next().is_some() {
            return Err(Error::Protocol("duplicate server_port"));
        }
        let parse_port = |text: &str| {
            text.parse::<u16>()
                .ok()
                .filter(|port| *port != 0 && text.bytes().all(|c| c.is_ascii_digit()))
                .ok_or(Error::Protocol("invalid server_port"))
        };
        let port = if let Some((start, end)) = value.split_once('-') {
            let start = parse_port(start)?;
            if parse_port(end)? < start {
                return Err(Error::Protocol("invalid server_port range"));
            }
            start
        } else {
            parse_port(value)?
        };
        // Keep IPv6 scope and the authenticated address, ignoring any source
        // or destination parameter in the host's Transport response.
        peer.set_port(port);
        Ok(peer)
    }

    pub fn media(&self, peer: SocketAddr, encrypted: bool) -> Result<Media, Error> {
        let payload = self.header("x-ss-ping-payload")?.as_bytes();
        if !payload.iter().all(u8::is_ascii_graphic) {
            return Err(Error::Protocol("invalid X-SS-Ping-Payload"));
        }
        Ok(Media {
            peer: self.endpoint(peer)?,
            ping_payload: payload
                .try_into()
                .map_err(|_| Error::Protocol("invalid X-SS-Ping-Payload size"))?,
            encrypted,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(fields: &str) -> Reply {
        let raw = format!("RTSP/1.0 200 OK\r\nCSeq: 3\r\n{fields}\r\n\r\n");
        Reply::parse(&raw, "SETUP", 3).unwrap()
    }

    #[test]
    fn negotiated_port_preserves_scoped_ipv6_peer() {
        let peer: SocketAddr = "[fe80::2%42]:47989".parse().unwrap();
        let response = reply("Transport: RTP/AVP/UDP;source=203.0.113.7;server_port=50400-50401");
        assert_eq!(
            response.endpoint(peer).unwrap(),
            "[fe80::2%42]:50400".parse().unwrap()
        );
    }

    #[test]
    fn invalid_or_ambiguous_setup_fields_have_no_default() {
        let peer = "127.0.0.1:1234".parse().unwrap();
        for value in [
            "unicast",
            "server_port=0",
            "server_port=65536",
            "server_port=udp",
            "server_port=4-3",
            "server_port=3-4-5",
            "server_port=4;SERVER_PORT=5",
            "server_port=4,server_port=5",
        ] {
            let response = reply(&format!("Transport: {value}"));
            assert!(response.endpoint(peer).is_err(), "{value}");
        }
        for id in ["", "short", "0123456789abcdef0", "01234567 9abcdef"] {
            let response = reply(&format!(
                "Transport: server_port=101\r\nX-SS-Ping-Payload: {id}"
            ));
            assert!(response.media(peer, true).is_err());
        }
    }

    #[test]
    fn checks_reply_status_framing_sequence_and_length() {
        for raw in [
            "RTSP/1.0 200 OK\r\nCSeq: 1\r\n",
            "HTTP/1.1 200 OK\r\nCSeq: 1\r\n\r\n",
            "RTSP/1.0 200 OK\r\nCSeq: 2\r\n\r\n",
            "RTSP/1.0 200 OK\r\nCSeq: 1\r\nCseq: 1\r\n\r\n",
            "RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Length: 3\r\n\r\nhi",
            "RTSP/1.0 200 OK\r\nCSeq: 1\r\nSession: X\nForged: Y\r\n\r\n",
        ] {
            assert!(Reply::parse(raw, "OPTIONS", 1).is_err(), "{raw:?}");
        }
        assert!(matches!(
            Reply::parse("RTSP/1.0 403 Forbidden\r\nCSeq: 6\r\n\r\n", "ANNOUNCE", 6),
            Err(Error::Rejected {
                method: "ANNOUNCE",
                status: 403
            })
        ));
    }
}
