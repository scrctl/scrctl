//! Synthetic PVE API over TLS. The viewer it returns connects to the real QEMU fixture.
use serde_json::{Value, json};
use spice_engine::{Error, Viewer, proxmox};
use std::{path::Path, sync::Arc};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

// Only the disposable guest created by tests/spice_tls.sh exposes this socket.
#[cfg(unix)]
async fn configure_ticket(dir: &Path, password: &str, when: &str) {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let socket = tokio::net::UnixStream::connect(dir.join("control.sock"))
        .await
        .unwrap();
    let (rx, mut tx) = socket.into_split();
    let mut lines = BufReader::new(rx).lines();
    let greeting = lines.next_line().await.unwrap().unwrap();
    assert!(serde_json::from_str::<Value>(&greeting).unwrap()["QMP"].is_object());
    for command in [
        json!({"execute":"qmp_capabilities"}),
        json!({"execute":"set_password","arguments":{"protocol":"spice","password":password}}),
        json!({"execute":"expire_password","arguments":{"protocol":"spice","time":when}}),
    ] {
        tx.write_all(format!("{command}\n").as_bytes())
            .await
            .unwrap();
        loop {
            let line = lines.next_line().await.unwrap().unwrap();
            let response: Value = serde_json::from_str(&line).unwrap();
            if response.get("event").is_none() {
                assert!(
                    response.get("return").is_some(),
                    "QMP {} failed: {response}",
                    command["execute"]
                );
                break;
            }
        }
    }
}

pub async fn viewer(dir: &Path, proxy: std::net::SocketAddr, ca: &str, ticket: &str) -> Viewer {
    let cert = std::fs::read(dir.join("tls/server-cert.pem")).unwrap();
    let key = std::fs::read(dir.join("tls/server-key.pem")).unwrap();
    let certs = rustls_pemfile::certs(&mut cert.as_slice())
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let key = rustls_pemfile::private_key(&mut key.as_slice())
        .unwrap()
        .unwrap();
    let server = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .unwrap();
    let accept = tokio_rustls::TlsAcceptor::from(Arc::new(server));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = json!({"type":"spice","host":"pvespiceproxy:test::sample","proxy":format!("http://{proxy}"),
        "tls-port":26091,"ca":ca.replace('\n',"\\n"),"host-subject":"OU=PVE Cluster Node,O=Proxmox Virtual Environment,CN=localhost","password":ticket});
    let check_expiry = cfg!(unix);
    let old_ticket = format!("old-{ticket}");
    let old_password = old_ticket.clone();
    let last_request = if check_expiry { 8 } else { 6 };
    let task = tokio::spawn(async move {
        let mut accepted = 0;
        while accepted <= last_request {
            let (tcp, _) = listener.accept().await.unwrap();
            let Ok(mut tls) = accept.accept(tcp).await else {
                continue;
            };
            let mut header = Vec::new();
            while !header.ends_with(b"\r\n\r\n") && header.len() < 4096 {
                header.push(tls.read_u8().await.unwrap());
            }
            let header = String::from_utf8(header).unwrap().to_lowercase();
            let len = header
                .lines()
                .find_map(|s| s.strip_prefix("content-length: "))
                .unwrap_or("0")
                .parse::<usize>()
                .unwrap();
            let mut body = vec![0; len];
            tls.read_exact(&mut body).await.unwrap();
            if accepted > 0 {
                assert!(header.contains("\r\ncookie: pveauthcookie=pve:fixture\r\n"));
            }
            let mut status = "200 OK";
            let data = match accepted {
                0 => {
                    assert!(header.starts_with("post /api2/json/access/ticket "));
                    assert!(!header.contains("cookie:"));
                    assert_eq!(body, b"username=test%40pve&password=a%2B%26%3D+%25");
                    json!({"ticket":"PVE:fixture","CSRFPreventionToken":"sample"})
                }
                n if n == last_request => {
                    assert!(header.starts_with("get /api2/json/cluster/resources?type=vm "));
                    status = "401 Unauthorized";
                    Value::Null
                }
                1 | 2 | 4 | 6 => {
                    assert!(header.starts_with("get /api2/json/cluster/resources?type=vm "));
                    assert!(!header.contains("csrfpreventiontoken"));
                    let node = if accepted == 1 { "old" } else { "new" };
                    json!([{"type":"qemu","vmid":"110","node":node,"status":"running","name":"Windows"}])
                }
                3 | 5 | 7 => {
                    assert!(header.starts_with("post /api2/json/nodes/new/qemu/110/spiceproxy "));
                    assert!(header.contains("\r\ncsrfpreventiontoken: sample\r\n"));
                    assert_eq!(body, b"proxy=127.0.0.1");
                    if accepted == 3 {
                        status = "403 Forbidden";
                        Value::Null
                    } else {
                        let mut response = config.clone();
                        if accepted == 5 && check_expiry {
                            response["host"] = json!("pvespiceproxy:test::stale1");
                            response["password"] = json!(old_password);
                        }
                        response
                    }
                }
                _ => unreachable!(),
            };
            accepted += 1;
            let json = json!({"data":data}).to_string();
            let response = format!(
                "HTTP/1.1 {status}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{json}\r\n0\r\n\r\n",
                json.len()
            );
            tls.write_all(response.as_bytes()).await.unwrap();
            let _ = tls.shutdown().await;
        }
        assert_eq!(accepted, last_request + 1);
    });
    let host = "127.0.0.1";
    let pin = proxmox::certificate(host, port).await.unwrap();
    assert_eq!(pin.len(), 95);
    let login = |pin| proxmox::Client::login(host, port, "test@pve", "a+&= %".into(), pin);
    assert!(matches!(login(None).await, Err(Error::Tls)));
    assert!(matches!(
        login(Some("00:".repeat(31) + "00")).await,
        Err(Error::Tls)
    ));
    let client = login(Some(pin)).await.unwrap();
    assert_eq!(client.machines().await.unwrap()[0].node, "old");
    assert!(matches!(
        client.open_console(110).await,
        Err(Error::Protocol)
    ));
    #[cfg(unix)]
    if check_expiry {
        let stale = client.open_console(110).await.unwrap();
        configure_ticket(dir, &old_ticket, "now").await;
        let rejected = stale.connect(true).await;
        configure_ticket(dir, ticket, "never").await;
        assert!(matches!(rejected, Err(Error::Authentication)));
        assert!(matches!(stale.connect(true).await, Err(Error::Closed)));
        eprintln!(
            "Expired SPICE ticket rejected, requesting another console with the same API login"
        );
    }
    let viewer = client.open_console(110).await.unwrap();
    assert!(matches!(
        client.machines().await,
        Err(Error::Authentication)
    ));
    task.await.unwrap();
    viewer
}
