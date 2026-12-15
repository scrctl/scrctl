//! Isolated guest offering a synthetic text selection and accepting a monitor
//! command without changing its display. No host clipboard is accessed.
use spice_engine::{Event, Session};
use std::{env, fs, path::PathBuf, time::Duration};
#[tokio::test]
#[ignore = "requires the isolated SPICE agent fixture described in SPICE.md"]
async fn agent_bridge() {
    let dir = PathBuf::from(env::var_os("SCRCTL_SPICE_FIXTURE").unwrap());
    let port = env::var("SCRCTL_SPICE_PORT").unwrap().parse().unwrap();
    let ticket = fs::read_to_string(dir.join("ticket")).unwrap();
    let ca = fs::read_to_string(dir.join("tls/ca-cert.pem")).unwrap();
    let s = Session::connect("localhost".into(), port, ticket, Some(&ca), false)
        .await
        .unwrap();
    s.set_clipboard_sharing(false).await.unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        let mut ready = false;
        let mut sent = false;
        loop {
            tokio::select! {
                event=s.next_event()=>match event.expect("connection ended") {
                    Event::Agent {clipboard:true,resize:true,..} => ready=true,
                    Event::Clipboard(text) => {
                        assert!(sent);
                        assert_eq!(text,"guest-fixture-剪贴板");
                        break;
                    }
                    Event::Disconnected(e) => panic!("{e}"),
                    _=>()
                },
                ()=tokio::time::sleep(Duration::from_millis(80)),if ready && !sent => {
                    sent=s.request_clipboard().await.unwrap();
                }
            }
        }
    })
    .await
    .expect("clipboard handshake");
    assert!(s.supports_desktop_resize());
    s.send_clipboard("A".repeat(6000) + "中文", false)
        .await
        .unwrap();
    let before = s.size().unwrap();
    assert_ne!(before, (800, 600));
    assert!(!s.set_desktop_size(800, 600).await.unwrap());
    assert_eq!(s.size(), Some(before));
    s.disconnect();
}
