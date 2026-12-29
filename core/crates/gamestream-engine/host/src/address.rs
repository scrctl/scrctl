use std::fmt::{self, Display, Formatter};
use std::net::{IpAddr, Ipv6Addr};
use std::str::FromStr;

use crate::HostError;

/// Address of the HTTP discovery/pairing service. Never includes a scheme or credentials.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostAddress {
    host: String,
    port: u16,
}

pub const DEFAULT_HTTP_PORT: u16 = 47989;

impl HostAddress {
    /// Parse DNS names, IPv4, bare IPv6, and [IPv6]:port. A port overrides
    /// the HTTP base port only. Sunshine advertises its HTTPS port separately.
    pub fn parse(input: &str) -> Result<Self, HostError> {
        input.parse()
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn http_port(&self) -> u16 {
        self.port
    }

    pub(crate) fn authority(&self, port: u16) -> String {
        if self.host.contains(':') {
            format!("[{}]:{port}", self.host)
        } else {
            format!("{}:{port}", self.host)
        }
    }
}

impl FromStr for HostAddress {
    type Err = HostError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let input = input.trim();
        if input.is_empty() || input.len() > 260 {
            return Err(HostError::InvalidAddress);
        }
        if let Ok(ip) = input.parse::<IpAddr>() {
            return Ok(Self {
                host: ip.to_string(),
                port: DEFAULT_HTTP_PORT,
            });
        }
        let (host, port) = if let Some(bracketed) = input.strip_prefix('[') {
            let (ip, tail) = bracketed.split_once(']').ok_or(HostError::InvalidAddress)?;
            let ip = ip
                .parse::<Ipv6Addr>()
                .map_err(|_| HostError::InvalidAddress)?;
            let port = if tail.is_empty() {
                DEFAULT_HTTP_PORT
            } else {
                parse_port(tail.strip_prefix(':').ok_or(HostError::InvalidAddress)?)?
            };
            (ip.to_string(), port)
        } else {
            let (host, port) = match input.split_once(':') {
                Some((host, port)) => (host, parse_port(port)?),
                None => (input, DEFAULT_HTTP_PORT),
            };
            if host.parse::<IpAddr>().is_err() && !dns_name(host) {
                return Err(HostError::InvalidAddress);
            }
            (host.to_ascii_lowercase(), port)
        };
        Ok(Self { host, port })
    }
}

impl Display for HostAddress {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.authority(self.port))
    }
}

fn dns_name(host: &str) -> bool {
    let name = host.strip_suffix('.').unwrap_or(host);
    name.len() <= 253
        && !name.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        && rustls::pki_types::ServerName::try_from(host).is_ok()
}

fn parse_port(input: &str) -> Result<u16, HostError> {
    if input.len() > 5 || !input.bytes().all(|b| b.is_ascii_digit()) {
        return Err(HostError::InvalidAddress);
    }
    input
        .parse()
        .ok()
        .filter(|port| *port != 0)
        .ok_or(HostError::InvalidAddress)
}

/// Use only the port and encryption mode advertised by the authenticated
/// service. The RTSP socket must go to the authenticated connection's IP.
pub(crate) fn session_port(uri: &str) -> Result<u16, HostError> {
    let authority = uri
        .strip_prefix("rtspenc://")
        .ok_or(HostError::EncryptionRequired)?;
    let authority = authority.strip_suffix('/').unwrap_or(authority);
    let (host, port) = authority
        .rsplit_once(':')
        .ok_or(HostError::InvalidResponse)?;
    if host.trim() != host
        || host.is_empty()
        || (host.contains(':') && !(host.starts_with('[') && host.ends_with(']')))
        || HostAddress::parse(host).is_err()
    {
        return Err(HostError::InvalidResponse);
    }
    parse_port(port).map_err(|_| HostError::InvalidResponse)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_manual_addresses_and_explicit_ports() {
        for (input, host, port) in [
            (" My-Game.local ", "my-game.local", 47989),
            ("My-Game.local.:51234", "my-game.local.", 51234),
            ("host:51234", "host", 51234),
            ("192.0.2.1:81", "192.0.2.1", 81),
            ("[2001:db8::2]:57989", "2001:db8::2", 57989),
            ("::1", "::1", 47989),
            ("[::1]", "::1", 47989),
        ] {
            let addr = HostAddress::parse(input).unwrap();
            assert_eq!(addr.host(), host);
            assert_eq!(addr.http_port(), port);
            assert_eq!(HostAddress::parse(&addr.to_string()).unwrap(), addr);
        }
    }

    #[test]
    fn rejects_ambiguous_and_injectable_input() {
        for input in [
            "",
            " ",
            "host:0",
            "host:65536",
            ":42",
            "host:+2",
            "host:",
            "user@host",
            "host/path",
            "host?key=1",
            "https://host:47984",
            "a..b",
            "host\r\nTest: injected",
            "[example]",
            "[::1]oops",
            "host:2:3",
            "123.456.789.000",
            "127.1",
            "-host.local",
            "host-.local",
        ] {
            assert_eq!(HostAddress::parse(input), Err(HostError::InvalidAddress));
        }
    }

    #[test]
    fn validates_rtsp_scheme_and_port() {
        assert_eq!(session_port("rtspenc://[::1]:60001"), Ok(60001));
        assert_eq!(
            session_port("rtspenc://unreachable.local:48010/"),
            Ok(48010)
        );
        for url in [
            "rtsp://127.0.0.1:48010",
            "rtspenc://user@host:22",
            "rtspenc://host",
            "rtspenc://host:0",
            "rtspenc://host:48010?x",
            "rtspenc://host:65536",
            "rtspenc://host:5:6",
            "rtspenc://[::1]:9:8",
        ] {
            assert!(session_port(url).is_err());
        }
    }
}
