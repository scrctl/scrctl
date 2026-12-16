use rfb_ffi::{ConnectionAttempt, Rect, SessionEvent, SessionFailure, SessionFailureKind};
use std::time::Duration;
#[tokio::test]
async fn cancelled_before_tls() {
    let attempt = ConnectionAttempt::new();
    attempt.cancel();
    assert!(matches!(
        attempt
            .connect_spice("invalid".into(), 0, String::new(), None, true)
            .await,
        Err(SessionFailure::Session {
            kind: SessionFailureKind::Closed,
            ..
        })
    ));
}
#[tokio::test]
#[ignore = "requires an isolated QXL guest with two displays and animated root"]
async fn qxl() {
    let dir = std::path::PathBuf::from(std::env::var_os("SCRCTL_SPICE_FIXTURE").unwrap());
    let ticket = std::fs::read_to_string(dir.join("ticket")).unwrap();
    let ca = std::fs::read_to_string(dir.join("tls/ca-cert.pem")).unwrap();
    let s = ConnectionAttempt::new()
        .connect_spice("localhost".into(), 26091, ticket, Some(ca), false)
        .await
        .unwrap();
    assert!(!s.supports_desktop_resize() && !s.supports_file_download());
    let mut heads = 0;
    let mut cursors = Vec::new();
    let mut colors = 0usize;
    let _ = tokio::time::timeout(Duration::from_secs(9), async {
        while let Some(e) = s.next_event().await {
            match e {
                SessionEvent::Connected { width, height, .. } => eprintln!("size {width}x{height}"),
                SessionEvent::DesktopLayout { screens, .. } => {
                    eprintln!("layout {screens:?}");
                    heads = screens.len();
                    assert_eq!(heads, 2);
                    assert_eq!(screens[1].x, 1024);
                    assert_eq!(screens[0].width, 1024);
                }
                SessionEvent::Cursor {
                    width,
                    height,
                    pixels,
                    ..
                } if width > 0 => {
                    if !cursors.contains(&pixels) {
                        eprintln!("cursor {width}x{height}");
                        cursors.push(pixels);
                    }
                }
                SessionEvent::Frame { .. } => {
                    let size = s.size().unwrap();
                    let f = s
                        .copy_region_scaled(
                            Rect {
                                x: 0,
                                y: 0,
                                width: size.width,
                                height: size.height,
                            },
                            4,
                        )
                        .unwrap();
                    assert_eq!((size.width, size.height), (2048, 768));
                    let expected = [[0, 0, 255, 255], [0, 255, 0, 255], [255, 0, 0, 255]];
                    if colors < 3
                        && f.as_chunks::<2048>().0.iter().all(|row| {
                            row.as_chunks::<4>()
                                .0
                                .iter()
                                .enumerate()
                                .all(|(x, p)| *p == expected[(colors + x / 256) % 3])
                        })
                    {
                        eprintln!("both heads matched stage {colors}");
                        colors += 1;
                    }
                }
                SessionEvent::Disconnected { reason, .. } => panic!("{reason}"),
                _ => (),
            }
            if heads == 2 && cursors.len() >= 2 && colors >= 3 {
                break;
            }
        }
    })
    .await;
    s.disconnect().await;
    assert_eq!(heads, 2);
    assert!(colors >= 3);
    assert!(cursors.len() >= 2);
}
