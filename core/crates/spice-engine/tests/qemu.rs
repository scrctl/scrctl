//! Only run against the disposable VGA colour fixture described in SPICE.md.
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
