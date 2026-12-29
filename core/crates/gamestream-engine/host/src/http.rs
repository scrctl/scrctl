//! Direct, single-shot requests. No ambient proxy, cookie jar, retries or
//! redirects. Cancelling the calling future drops the driver and connection.
use std::net::SocketAddr;
use std::time::Duration;

use http_body_util::{BodyExt, Empty};
use hyper::body::{Body, Bytes};
use hyper::client::conn::http1;
use hyper::header::{ACCEPT, CACHE_CONTROL, CONNECTION, CONTENT_ENCODING, HOST};
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::timeout;
use zeroize::Zeroizing;

use crate::{Credentials, HostClient, HostError, tls, xml::Response};

const MAX_BODY: usize = 512 * 1024;
const MAX_HEADERS: usize = 32 * 1024;
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const PIN_TIMEOUT: Duration = Duration::from_secs(120);
pub(crate) const START_TIMEOUT: Duration = Duration::from_secs(30);

impl HostClient {
    pub(crate) async fn fetch(
        &self,
        credentials: Option<&Credentials>,
        fixed_peer: Option<SocketAddr>,
        path: &str,
        limit: Duration,
    ) -> Result<(Response, SocketAddr), HostError> {
        timeout(limit, async {
            let host = self.address.host();
            // A single machine can run multiple hosts on different base
            // ports. Never redirect a new selection to a saved HTTPS port.
            if credentials.is_some_and(|c| c.http_port != self.address.http_port()) {
                return Err(HostError::HostIdentity);
            }
            let port = credentials.map_or(self.address.http_port(), |c| c.https_port);
            let stream = match fixed_peer {
                Some(mut peer) => {
                    peer.set_port(port);
                    TcpStream::connect(peer).await
                }
                None => TcpStream::connect((host, port)).await,
            }
            .map_err(|_| HostError::Connection)?;
            let peer = stream.peer_addr().map_err(|_| HostError::Connection)?;
            let authority = self.address.authority(port);
            let response = match credentials {
                Some(credentials) => {
                    let tls = tls::authenticate(stream, host, credentials).await?;
                    get(tls, &authority, path).await?
                }
                None => get(stream, &authority, path).await?,
            };
            Ok((response, peer))
        })
        .await
        .map_err(|_| HostError::Timeout)?
    }
}

async fn get<T: AsyncRead + AsyncWrite + Unpin>(
    stream: T,
    authority: &str,
    path: &str,
) -> Result<Response, HostError> {
    let request = Request::get(path)
        .header(HOST, authority)
        .header(ACCEPT, "application/xml, text/xml")
        .header(CACHE_CONTROL, "no-store")
        .header(CONNECTION, "close")
        .body(Empty::<Bytes>::new())
        .map_err(|_| HostError::InvalidAddress)?;
    let (mut sender, driver) = http1::Builder::new()
        .max_headers(64)
        .max_buf_size(MAX_HEADERS)
        .handshake(TokioIo::new(stream))
        .await
        .map_err(|_| HostError::Connection)?;
    let exchange = async {
        let res = sender.send_request(request).await.map_err(http_error)?;
        match res.status() {
            StatusCode::OK => {}
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                return Err(HostError::Unauthorized);
            }
            other => return Err(HostError::HttpStatus(other.as_u16())),
        }
        if res
            .headers()
            .get(CONTENT_ENCODING)
            .is_some_and(|v| v != "identity")
        {
            return Err(HostError::InvalidResponse);
        }
        let mut body = res.into_body();
        if body.size_hint().lower() > MAX_BODY as u64 {
            return Err(HostError::TooLarge);
        }
        let mut bytes = Zeroizing::new(Vec::new());
        while let Some(frame) = body.frame().await {
            if let Ok(data) = frame.map_err(http_error)?.into_data() {
                if data.len() > MAX_BODY - bytes.len() {
                    return Err(HostError::TooLarge);
                }
                bytes.extend_from_slice(&data);
            }
        }
        Response::parse(&bytes)
    };
    tokio::pin!(exchange);
    tokio::select! {
        biased;
        response = &mut exchange => response,
        result = driver => {
            result.map_err(http_error)?;
            exchange.await
        }
    }
}

fn http_error(error: hyper::Error) -> HostError {
    if error.is_parse() || error.is_incomplete_message() {
        HostError::InvalidResponse
    } else {
        HostError::Connection
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    async fn exchange(reply: &[u8]) -> Result<Response, HostError> {
        let (client, mut server) = duplex(reply.len() + 1024);
        let send = async {
            let mut request = [0; 256];
            let count = server.read(&mut request).await.unwrap();
            assert!(request[..count].starts_with(b"GET /serverinfo HTTP/1.1\r\n"));
            server.write_all(reply).await.unwrap();
            server.shutdown().await.unwrap();
        };
        let (result, _) = tokio::join!(get(client, "test.invalid:47989", "/serverinfo"), send);
        result
    }

    #[tokio::test]
    async fn accepts_chunked_xml_and_rejects_redirects_and_truncation() {
        let body = r#"<root status_code="200"><paired>1</paired></root>"#;
        let reply = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
            body.len()
        );
        let response = exchange(reply.as_bytes()).await.unwrap();
        assert_eq!(response.root.required("paired").unwrap(), "1");
        let redirect = b"HTTP/1.1 302 Found\r\nLocation: https://example.invalid/\r\nContent-Length: 0\r\n\r\n";
        assert_eq!(
            exchange(redirect).await.err(),
            Some(HostError::HttpStatus(302))
        );
        let partial = format!("HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\n{body}");
        assert!(exchange(partial.as_bytes()).await.is_err());
    }

    #[tokio::test]
    async fn body_limit_applies_to_advertised_and_streamed_sizes() {
        let oversized = MAX_BODY + 1;
        let reply = format!("HTTP/1.1 200 OK\r\nContent-Length: {oversized}\r\n\r\n");
        assert_eq!(
            exchange(reply.as_bytes()).await.err(),
            Some(HostError::TooLarge)
        );
        let reply = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{oversized:x}\r\n{}\r\n0\r\n\r\n",
            "x".repeat(oversized)
        );
        assert_eq!(
            exchange(reply.as_bytes()).await.err(),
            Some(HostError::TooLarge)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn request_deadline_drops_a_stalled_connection() {
        let (client, mut server) = duplex(1024);
        let request = get(client, "test.invalid:47989", "/serverinfo");
        assert!(timeout(REQUEST_TIMEOUT, request).await.is_err());
        let mut received = Vec::new();
        server.read_to_end(&mut received).await.unwrap();
        assert!(received.starts_with(b"GET /serverinfo HTTP/1.1\r\n"));
    }
}
