//! Only run against the disposable VGA colour fixture described in SPICE.md.
#[path = "fixtures/proxmox.rs"]
mod proxmox;
use spice_engine::{Error, Event, Rect, Session};
use std::time::Duration;

async fn color(s: &Session, channel: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match s.next_event().await.expect("event") {
                Event::Frame(seq, _) => {
                    let (width, height) = s.size().unwrap();
                    let f = s
                        .copy_region(
                            Rect {
                                x: 0,
                                y: 0,
                                width,
                                height,
                            },
                            1,
                        )
                        .unwrap();
                    if f.as_chunks::<4>().0.iter().all(|p| {
                        p[channel] > 120
                            && p[(channel + 1) % 3] == 0
                            && p[(channel + 2) % 3] == 0
                            && p[3] == 255
                    }) {
                        eprintln!("frame {seq}: {width}x{height}, component {channel}");
                        return;
                    }
                }
                Event::Disconnected(e) => panic!("{e}"),
                _ => (),
            }
        }
    })
    .await
    .unwrap()
}
#[tokio::test]
#[ignore = "requires a dedicated QEMU SPICE test guest"]
async fn tls_guest() {
    let dir = std::path::PathBuf::from(std::env::var_os("SCRCTL_SPICE_FIXTURE").unwrap());
    let ticket = std::fs::read_to_string(dir.join("ticket")).unwrap();
    let ca = std::fs::read_to_string(dir.join("tls/ca-cert.pem")).unwrap();
    let host = "localhost".to_string();
    let port = 26091;
    assert!(matches!(
        Session::connect(host.clone(), port, ticket.clone(), None, true).await,
        Err(Error::Tls)
    ));
    assert!(matches!(
        Session::connect("127.0.0.1".into(), port, ticket.clone(), Some(&ca), true).await,
        Err(Error::Tls)
    ));
    // Exercise a fresh tunnel for each channel, including a fragmented HTTP reply.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = listener.local_addr().unwrap();
    let vv = |subject: &str| {
        let escaped = ca.replace('\n', "\\n");
        let file = format!(
            "[virt-viewer]\ntype=spice\nhost=pvespiceproxy:test::sample\ntls-port={port}\nproxy=http://{proxy}\nhost-subject={subject}\nca={escaped}\npassword={ticket}\n"
        );
        spice_engine::Viewer::parse(file.into_bytes()).unwrap()
    };
    let tunnels = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = tunnels.clone();
    let service = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        while let Ok((mut client, _)) = listener.accept().await {
            let count = count.clone();
            tokio::spawn(async move {
                let expected=b"CONNECT pvespiceproxy:test::sample:26091 HTTP/1.1\r\nHost: pvespiceproxy:test::sample:26091\r\n\r\n";
                let mut buf = vec![0; expected.len()];
                client.read_exact(&mut buf).await.unwrap();
                let expired = b"CONNECT pvespiceproxy:test::stale1:26091 HTTP/1.1\r\nHost: pvespiceproxy:test::stale1:26091\r\n\r\n";
                assert!(buf == expected || buf == expired);
                let mut guest = tokio::net::TcpStream::connect(("127.0.0.1", port))
                    .await
                    .unwrap();
                count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                client
                    .write_all(b"HTTP/1.1 200 Connection established\r\n")
                    .await
                    .unwrap();
                tokio::task::yield_now().await;
                client.write_all(b"\r\n").await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut client, &mut guest).await;
            });
        }
    });
    let wrong = vv("O=Other,CN=localhost");
    assert!(matches!(wrong.connect(true).await, Err(Error::Tls)));
    let viewer = vv("OU=PVE Cluster Node,O=Proxmox Virtual Environment,CN=localhost");
    assert!(viewer.proxied);
    let proxied = viewer.connect(false).await.unwrap();
    color(&proxied, 0).await;
    assert!(tunnels.load(std::sync::atomic::Ordering::Relaxed) >= 4);
    assert!(matches!(viewer.connect(false).await, Err(Error::Closed)));
    proxied.disconnect();
    drop(proxied);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let direct = proxmox::viewer(&dir, proxy, &ca, &ticket).await;
    let session = direct.connect(true).await.unwrap();
    color(&session, 0).await;
    session.disconnect();
    drop(session);
    service.abort();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let s = Session::connect(host.clone(), port, ticket.clone(), Some(&ca), true)
        .await
        .unwrap();
    color(&s, 0).await;
    assert!(matches!(s.send_key(true, 97).await, Err(Error::Input)));
    s.disconnect();
    drop(s);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let s = Session::connect(host.clone(), port, ticket.clone(), Some(&ca), false)
        .await
        .unwrap();
    color(&s, 0).await;
    for (key, c) in [(97, 2), (98, 1)] {
        s.send_key(true, key).await.unwrap();
        s.send_key(false, key).await.unwrap();
        color(&s, c).await;
    }
    s.send_pointer(0, 50, 50).await.unwrap();
    s.send_pointer(1, 62, 62).await.unwrap();
    s.send_pointer(0, 62, 62).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    s.disconnect();
    drop(s);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let s = Session::connect(host.clone(), port, ticket, Some(&ca), true)
        .await
        .unwrap();
    color(&s, 1).await;
    drop(s);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(matches!(
        Session::connect(host, port, "fixture-invalid".into(), Some(&ca), true).await,
        Err(Error::Authentication)
    ));
}
