use std::time::Duration;

use rfb_codec::Rect;
use rfb_engine::apple_file_transfer as ft;
use rfb_engine::apple_file_transfer::RemoteFile;
use rfb_engine::session::{AppleFrameUpdateMode, DisplayScreen, Event, Session, SessionConfig};
use rfb_proto::apple_media::{MediaControl, MediaOffer, SingleVideoConfiguration};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};
use tokio::time::timeout;

const WIDTH: u16 = 2;
const HEIGHT: u16 = 2;

fn server_init() -> Vec<u8> {
    let mut message = Vec::new();
    message.extend_from_slice(&WIDTH.to_be_bytes());
    message.extend_from_slice(&HEIGHT.to_be_bytes());
    message.extend_from_slice(&rfb_proto::pixel_format::PixelFormat::bgra8888().encode());
    message.extend_from_slice(&4u32.to_be_bytes());
    message.extend_from_slice(b"Mock");
    message
}

fn apple_server_init(feature_bits: u64) -> Vec<u8> {
    let mut extension = vec![0u8; 22];
    extension[6..14].copy_from_slice(&feature_bits.to_be_bytes());
    let name_len = extension.len() + 4;
    let mut message = Vec::new();
    message.extend_from_slice(&WIDTH.to_be_bytes());
    message.extend_from_slice(&HEIGHT.to_be_bytes());
    message.extend_from_slice(&rfb_proto::pixel_format::PixelFormat::bgra8888().encode());
    message.extend_from_slice(&(name_len as u32).to_be_bytes());
    message.extend_from_slice(&extension);
    message.extend_from_slice(b"Mock");
    message
}

async fn perform_handshake(server: &mut DuplexStream) {
    server.write_all(b"RFB 003.008\n").await.unwrap();
    let mut version = [0u8; 12];
    server.read_exact(&mut version).await.unwrap();
    assert_eq!(&version, b"RFB 003.008\n");

    server.write_all(&[1, 1]).await.unwrap();
    let mut security = [0u8; 1];
    server.read_exact(&mut security).await.unwrap();
    assert_eq!(security[0], 1);

    server.write_all(&0u32.to_be_bytes()).await.unwrap();
    let mut client_init = [0u8; 1];
    server.read_exact(&mut client_init).await.unwrap();
    assert_eq!(client_init[0], 1);

    server.write_all(&server_init()).await.unwrap();
}

async fn read_setup(server: &mut DuplexStream) -> Vec<i32> {
    let mut set_pixel_format = [0u8; 20];
    server.read_exact(&mut set_pixel_format).await.unwrap();
    assert_eq!(set_pixel_format[0], 0);

    let encodings = read_encodings(server).await;

    let mut request = [0u8; 10];
    server.read_exact(&mut request).await.unwrap();
    assert_eq!(request[0], 3);
    assert_eq!(request[1], 0);
    encodings
}

async fn read_encodings(server: &mut DuplexStream) -> Vec<i32> {
    let mut set_encodings = [0u8; 4];
    server.read_exact(&mut set_encodings).await.unwrap();
    assert_eq!(set_encodings[0], 2);
    let count = u16::from_be_bytes([set_encodings[2], set_encodings[3]]);
    let mut raw = vec![0u8; usize::from(count) * 4];
    server.read_exact(&mut raw).await.unwrap();
    raw.as_chunks::<4>()
        .0
        .iter()
        .map(|id| i32::from_be_bytes([id[0], id[1], id[2], id[3]]))
        .collect()
}

fn raw_update() -> Vec<u8> {
    let mut update = Vec::new();
    update.push(0);
    update.push(0);
    update.extend_from_slice(&1u16.to_be_bytes());
    update.extend_from_slice(&0u16.to_be_bytes());
    update.extend_from_slice(&0u16.to_be_bytes());
    update.extend_from_slice(&WIDTH.to_be_bytes());
    update.extend_from_slice(&HEIGHT.to_be_bytes());
    update.extend_from_slice(&0i32.to_be_bytes());
    update.extend_from_slice(&[
        0, 0, 255, 255, // red
        0, 255, 0, 255, // green
        255, 0, 0, 255, // blue
        255, 255, 255, 255, // white
    ]);
    update
}

fn desktop_layout_message(
    declared_screens: u8,
    width: u16,
    height: u16,
    screens: &[(u32, u16, u16, u16, u16, u32)],
) -> Vec<u8> {
    let mut update = Vec::new();
    update.push(0);
    update.push(0);
    update.extend_from_slice(&1u16.to_be_bytes());
    update.extend_from_slice(&[0; 4]); // server initiated, success
    update.extend_from_slice(&width.to_be_bytes());
    update.extend_from_slice(&height.to_be_bytes());
    update.extend_from_slice(&(-308i32).to_be_bytes());
    update.push(declared_screens);
    update.extend_from_slice(&[0, 0, 0]); // padding before the screen records
    for &(id, x, y, w, h, flags) in screens {
        update.extend_from_slice(&id.to_be_bytes());
        update.extend_from_slice(&x.to_be_bytes());
        update.extend_from_slice(&y.to_be_bytes());
        update.extend_from_slice(&w.to_be_bytes());
        update.extend_from_slice(&h.to_be_bytes());
        update.extend_from_slice(&flags.to_be_bytes());
    }
    update
}

fn cursor_update() -> Vec<u8> {
    let mut update = Vec::new();
    update.push(0);
    update.push(0);
    update.extend_from_slice(&2u16.to_be_bytes());

    // Cursor pseudo-rect: 2x2 bitmap with hotspot (1, 1).
    update.extend_from_slice(&1u16.to_be_bytes());
    update.extend_from_slice(&1u16.to_be_bytes());
    update.extend_from_slice(&2u16.to_be_bytes());
    update.extend_from_slice(&2u16.to_be_bytes());
    update.extend_from_slice(&(-239i32).to_be_bytes());
    update.extend_from_slice(&[
        0, 0, 255, 255, // red
        0, 0, 255, 255, // red
        0, 0, 255, 255, // red
        0, 0, 255, 255, // red
    ]);
    update.extend_from_slice(&[0b1100_0000, 0b1100_0000]);

    // PointerPos pseudo-rect at (5, 6).
    update.extend_from_slice(&5u16.to_be_bytes());
    update.extend_from_slice(&6u16.to_be_bytes());
    update.extend_from_slice(&0u16.to_be_bytes());
    update.extend_from_slice(&0u16.to_be_bytes());
    update.extend_from_slice(&(-232i32).to_be_bytes());
    update
}

#[tokio::test]
async fn apple_media_control_does_not_consume_a_frame_request() {
    let (client, mut server) = duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        perform_apple_handshake(&mut server).await;
        let encodings = read_setup(&mut server).await;
        assert!(!encodings.contains(&1010));

        let mut body = [0; 16];
        body[..4].copy_from_slice(&[0, 3, 0, 1]);
        let message = apple_media_update(&body);
        server.write_all(&message[..17]).await.unwrap();
        server.write_all(&message[17..]).await.unwrap();

        let mut request = [0; 10];
        assert!(
            timeout(Duration::from_millis(50), server.read_exact(&mut request))
                .await
                .is_err()
        );
        server.write_all(&raw_update()).await.unwrap();
        server.read_exact(&mut request).await.unwrap();
        assert_eq!(&request[..2], &[3, 1]);
    });

    let mut config = SessionConfig::new("mock", 5900);
    config.apple_session = true;
    let session = Session::connect_stream(client, config).await.unwrap();
    assert!(matches!(
        session.next_event().await,
        Some(Event::Connected { .. })
    ));
    let frame = timeout(Duration::from_secs(2), session.next_event())
        .await
        .unwrap();
    assert!(matches!(frame, Some(Event::Frame { sequence: 1, .. })));
    server_task.await.unwrap();
}

fn apple_media_update(body: &[u8]) -> Vec<u8> {
    let mut update = vec![0, 0, 0, 1];
    update.extend_from_slice(&[0; 8]);
    update.extend_from_slice(&1010_i32.to_be_bytes());
    update.extend_from_slice(&u16::try_from(body.len()).unwrap().to_be_bytes());
    update.extend_from_slice(body);
    update
}

#[tokio::test]
async fn apple_single_video_configuration_uses_the_rfb_control_stream() {
    let (client, mut server) = duplex(64 * 1024);
    let (subscribed, wait_for_subscription) = tokio::sync::oneshot::channel();
    let server_task = tokio::spawn(async move {
        perform_apple_handshake(&mut server).await;
        let encodings = read_setup(&mut server).await;
        assert!(!encodings.contains(&1010));
        wait_for_subscription.await.unwrap();

        let mut notification = [0; 36];
        notification[..4].copy_from_slice(&[0, 1, 0, 1]);
        notification[8..10].copy_from_slice(&5900u16.to_be_bytes());
        notification[14..16].copy_from_slice(&5901u16.to_be_bytes());
        server
            .write_all(&apple_media_update(&notification))
            .await
            .unwrap();

        let mut packet = [0; 225];
        server.read_exact(&mut packet).await.unwrap();
        assert_eq!(
            &packet[..20],
            &[
                0x1c, 0, 0, 221, 0, 3, 0, 0, 0, 4, 0, 2, 0, 3, 0, 0, 0, 0, 0, 0
            ]
        );
        assert_eq!(&packet[20..36], &[0x9a; 16]);
        assert_eq!(&packet[36..82], &[0x11; 46]);
        assert_eq!(&packet[82..128], &[0x22; 46]);
        assert_eq!(&packet[128..130], &[0xa1, 0xa2]);
        assert_eq!(&packet[130..176], &[0x33; 46]);
        assert_eq!(&packet[176..222], &[0x44; 46]);
        assert_eq!(&packet[222..], &[0xb1, 0xb2, 0xb3]);

        let mut reply = vec![0; 18];
        reply[..4].copy_from_slice(&[0, 2, 0, 2]);
        reply[4..8].copy_from_slice(&4u32.to_be_bytes());
        reply[8..10].copy_from_slice(&2u16.to_be_bytes());
        reply[10..12].copy_from_slice(&3u16.to_be_bytes());
        reply.extend_from_slice(&[0xc1, 0xc2, 0xd1, 0xd2, 0xd3]);
        server.write_all(&apple_media_update(&reply)).await.unwrap();
    });

    let mut config = SessionConfig::new("mock", 5900);
    config.apple_session = true;
    let session = Session::connect_stream(client, config).await.unwrap();
    let mut responses = session.subscribe_apple_media();
    subscribed.send(()).unwrap();
    let notification = timeout(Duration::from_secs(2), responses.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        MediaControl::parse(&notification),
        Some(MediaControl::Notification {
            audio_port: 5900,
            video_port: 5901,
        })
    );
    session
        .configure_apple_media(&SingleVideoConfiguration {
            flags: 4,
            session_id: [0x9a; 16],
            audio: MediaOffer {
                key_records: &[[0x11; 46], [0x22; 46]],
                parameters: &[0xa1, 0xa2],
            },
            video: MediaOffer {
                key_records: &[[0x33; 46], [0x44; 46]],
                parameters: &[0xb1, 0xb2, 0xb3],
            },
        })
        .await
        .unwrap();
    let body = timeout(Duration::from_secs(2), responses.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        MediaControl::parse(&body),
        Some(MediaControl::Answer {
            flags: 4,
            audio: &[0xc1, 0xc2],
            video: &[0xd1, 0xd2, 0xd3],
            second_video: &[],
        })
    );
    server_task.await.unwrap();
}

#[tokio::test]
async fn local_cursor_events() {
    let (client, mut server) = duplex(64 * 1024);

    let server_task = tokio::spawn(async move {
        perform_apple_handshake(&mut server).await;
        let encodings = read_setup(&mut server).await;
        assert!(encodings.contains(&(-239)));

        server.write_all(&cursor_update()).await.unwrap();

        let mut request = [0u8; 10];
        server.read_exact(&mut request).await.unwrap();
        assert_eq!(request[0], 3);
        assert_eq!(request[1], 1);
    });

    let mut config = SessionConfig::new("mock", 5900);
    config.apple_session = true;
    config.local_cursor = true;
    let session = Session::connect_stream(client, config).await.unwrap();

    let connected = timeout(Duration::from_secs(2), session.next_event())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(connected, Event::Connected { .. }));

    let cursor = timeout(Duration::from_secs(2), session.next_event())
        .await
        .unwrap()
        .unwrap();
    match cursor {
        Event::Cursor(shape) => {
            assert_eq!((shape.hotspot_x, shape.hotspot_y), (1, 1));
            assert_eq!((shape.width, shape.height), (2, 2));
            assert_eq!(shape.pixels.len(), 2 * 2 * 4);
            assert_eq!(shape.pixels[3], 255);
            assert_eq!(shape.pixels[4 * 2 + 3], 255);
        }
        other => panic!("expected cursor, got {other:?}"),
    }

    let position = timeout(Duration::from_secs(2), session.next_event())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(position, Event::PointerPosition { x: 5, y: 6 });

    let disconnected = timeout(Duration::from_secs(2), session.next_event())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(disconnected, Event::Disconnected { .. }));

    server_task.await.unwrap();
}

#[tokio::test]
async fn extended_desktop_size_resizes_framebuffer() {
    let (client, mut server) = duplex(64 * 1024);

    let server_task = tokio::spawn(async move {
        perform_handshake(&mut server).await;
        let encodings = read_setup(&mut server).await;
        assert!(
            encodings.contains(&(-308)),
            "ExtendedDesktopSize not advertised: {encodings:?}"
        );

        server
            .write_all(&desktop_layout_message(
                2,
                4,
                3,
                &[(7, 0, 0, 3, 3, 0), (9, 3, 0, 1, 3, 1)],
            ))
            .await
            .unwrap();

        // The next incremental request covers the new framebuffer size.
        let mut request = [0u8; 10];
        server.read_exact(&mut request).await.unwrap();
        assert_eq!(request, [3, 1, 0, 0, 0, 0, 0, 4, 0, 3]);
    });

    let session = Session::connect_stream(client, SessionConfig::new("mock", 5900))
        .await
        .unwrap();

    let connected = timeout(Duration::from_secs(2), session.next_event())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(connected, Event::Connected { .. }));

    let layout = timeout(Duration::from_secs(2), session.next_event())
        .await
        .unwrap()
        .unwrap();
    match layout {
        Event::DesktopLayout {
            width,
            height,
            screens,
        } => {
            assert_eq!((width, height), (4, 3));
            assert_eq!(
                screens,
                vec![
                    DisplayScreen {
                        id: 7,
                        x: 0,
                        y: 0,
                        width: 3,
                        height: 3,
                        flags: 0
                    },
                    DisplayScreen {
                        id: 9,
                        x: 3,
                        y: 0,
                        width: 1,
                        height: 3,
                        flags: 1
                    },
                ]
            );
        }
        other => panic!("expected desktop layout, got {other:?}"),
    }

    assert_eq!(session.size(), Some((4, 3)));
    server_task.await.unwrap();
}

#[tokio::test]
async fn resize_rejection_and_forwarding_do_not_replace_the_framebuffer() {
    let (client, mut server) = duplex(64 * 1024);
    let task = tokio::spawn(async move {
        Session::connect_stream(client, SessionConfig::new("mock", 5900))
            .await
            .unwrap()
    });
    perform_handshake(&mut server).await;
    read_setup(&mut server).await;
    let session = task.await.unwrap();
    assert!(matches!(
        session.next_event().await,
        Some(Event::Connected { .. })
    ));
    assert!(!session.supports_desktop_resize());
    assert!(session.set_desktop_size(800, 600).await.is_err());
    server
        .write_all(&desktop_layout_message(1, 2, 2, &[(7, 0, 0, 2, 2, 9)]))
        .await
        .unwrap();
    assert!(matches!(
        session.next_event().await,
        Some(Event::DesktopLayout { .. })
    ));
    assert!(session.supports_desktop_resize());
    assert!(session.set_desktop_size(8192, 8192).await.is_err());
    let mut update_request = [0; 10];
    server.read_exact(&mut update_request).await.unwrap();
    for status in [3u16, 4, 0] {
        let peer = async {
            let mut bytes = [0; 24];
            server.read_exact(&mut bytes).await.unwrap();
            assert_eq!(
                bytes,
                [
                    251, 0, 3, 32, 2, 88, 1, 0, 0, 0, 0, 7, 0, 0, 0, 0, 3, 32, 2, 88, 0, 0, 0, 9
                ]
            );
            let mut response = desktop_layout_message(1, 800, 600, &[(7, 0, 0, 800, 600, 9)]);
            response[5] = 1;
            response[6..8].copy_from_slice(&status.to_be_bytes());
            server.write_all(&response).await.unwrap();
            server.read_exact(&mut update_request).await.unwrap();
            if status != 0 {
                assert_eq!(session.size(), Some((2, 2)));
                if status == 4 {
                    assert!(!session.set_desktop_size(1024, 768).await.unwrap());
                    response[5] = 0;
                    response[7] = 0;
                    server.write_all(&response).await.unwrap();
                    server.read_exact(&mut update_request).await.unwrap();
                }
            }
        };
        let (accepted, ()) = timeout(Duration::from_secs(2), async {
            tokio::join!(session.set_desktop_size(800, 600), peer)
        })
        .await
        .unwrap();
        assert_eq!(accepted.unwrap(), status != 3);
        if status != 3 {
            assert_eq!(session.size(), Some((800, 600)));
            assert_eq!(update_request, [3, 0, 0, 0, 0, 0, 3, 32, 2, 88]);
            assert!(matches!(
                session.next_event().await,
                Some(Event::DesktopLayout {
                    width: 800,
                    height: 600,
                    ..
                })
            ));
            server
                .write_all(&desktop_layout_message(1, 2, 2, &[(7, 0, 0, 2, 2, 9)]))
                .await
                .unwrap();
            assert!(matches!(
                session.next_event().await,
                Some(Event::DesktopLayout { .. })
            ));
            server.read_exact(&mut update_request).await.unwrap();
        }
    }
    server
        .write_all(&desktop_layout_message(
            2,
            4,
            2,
            &[(7, 0, 0, 2, 2, 9), (8, 2, 0, 2, 2, 0)],
        ))
        .await
        .unwrap();
    assert!(matches!(
        session.next_event().await,
        Some(Event::DesktopLayout { .. })
    ));
    assert!(!session.supports_desktop_resize());
    assert!(session.set_desktop_size(800, 600).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn forwarded_resize_timeout_allows_manual_retry() {
    let (client, mut server) = duplex(64 * 1024);
    let task = tokio::spawn(async move {
        Session::connect_stream(client, SessionConfig::new("mock", 5900))
            .await
            .unwrap()
    });
    perform_handshake(&mut server).await;
    read_setup(&mut server).await;
    let session = task.await.unwrap();
    session.next_event().await.unwrap();
    let mut layout = desktop_layout_message(1, 2, 2, &[(7, 0, 0, 2, 2, 9)]);
    server.write_all(&layout).await.unwrap();
    session.next_event().await.unwrap();
    let mut update = [0; 10];
    server.read_exact(&mut update).await.unwrap();
    let wait = async {
        let mut bytes = [0; 24];
        server.read_exact(&mut bytes).await.unwrap();
        layout[5] = 1;
        layout[7] = 4;
        server.write_all(&layout).await.unwrap();
        server.read_exact(&mut update).await.unwrap();
    };
    let (first, ()) = tokio::join!(session.set_desktop_size(800, 600), wait);
    assert!(!first.unwrap());
    assert_eq!(session.size(), Some((2, 2)));
    let retry = async {
        let mut bytes = [0; 24];
        server.read_exact(&mut bytes).await.unwrap();
        let mut applied = desktop_layout_message(1, 1024, 768, &[(7, 0, 0, 1024, 768, 9)]);
        applied[5] = 1;
        server.write_all(&applied).await.unwrap();
    };
    let (second, ()) = timeout(Duration::from_secs(2), async {
        tokio::join!(session.set_desktop_size(1024, 768), retry)
    })
    .await
    .unwrap();
    assert!(second.unwrap());
    assert_eq!(session.size(), Some((1024, 768)));
}

#[tokio::test]
async fn truncated_desktop_layout_payload_disconnects() {
    let (client, mut server) = duplex(64 * 1024);

    let server_task = tokio::spawn(async move {
        perform_handshake(&mut server).await;
        read_setup(&mut server).await;

        // Declares two screens but only one 16-byte entry follows; closing the
        // server half then truncates the payload mid-message.
        let update = desktop_layout_message(2, 4, 3, &[(7, 0, 0, 3, 3, 0)]);
        server.write_all(&update).await.unwrap();
    });

    let session = Session::connect_stream(client, SessionConfig::new("mock", 5900))
        .await
        .unwrap();

    let connected = timeout(Duration::from_secs(2), session.next_event())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(connected, Event::Connected { .. }));

    let disconnected = timeout(Duration::from_secs(2), session.next_event())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(disconnected, Event::Disconnected { .. }),
        "expected disconnect, got {disconnected:?}"
    );

    // A malformed payload must not resize the framebuffer.
    assert_eq!(session.size(), Some((WIDTH, HEIGHT)));
    server_task.await.unwrap();
}

#[tokio::test]
async fn viewport_limits_update_requests() {
    let (client, mut server) = duplex(64 * 1024);

    let server_task = tokio::spawn(async move {
        perform_handshake(&mut server).await;
        read_setup(&mut server).await;

        // Changing the viewport requests the region immediately.
        let mut first = [0u8; 10];
        server.read_exact(&mut first).await.unwrap();
        assert_eq!(first, [3, 0, 0, 1, 0, 1, 0, 1, 0, 1]);

        server.write_all(&raw_update()).await.unwrap();
        let mut next = [0u8; 10];
        server.read_exact(&mut next).await.unwrap();
        assert_eq!(next, [3, 1, 0, 1, 0, 1, 0, 1, 0, 1]);
    });

    let session = Session::connect_stream(client, SessionConfig::new("mock", 5900))
        .await
        .unwrap();
    session
        .set_viewport(Some(Rect {
            x: 1,
            y: 1,
            width: 1,
            height: 1,
        }))
        .await
        .unwrap();
    server_task.await.unwrap();
    drop(session);
}

#[tokio::test]
async fn advertises_configured_quality() {
    let (client, mut server) = duplex(64 * 1024);

    let server_task = tokio::spawn(async move {
        perform_handshake(&mut server).await;
        read_setup(&mut server).await
    });

    let mut config = SessionConfig::new("mock", 5900);
    config.quality = 4;
    let session = Session::connect_stream(client, config).await.unwrap();
    let encodings = server_task.await.unwrap();

    assert!(encodings.contains(&-28), "got {encodings:?}");
    drop(session);
}

#[tokio::test]
async fn paces_incremental_requests() {
    let (client, mut server) = duplex(64 * 1024);

    let server_task = tokio::spawn(async move {
        perform_handshake(&mut server).await;
        read_setup(&mut server).await;

        server.write_all(&raw_update()).await.unwrap();
        let mut request = [0u8; 10];
        server.read_exact(&mut request).await.unwrap();

        let sent = std::time::Instant::now();
        server.write_all(&raw_update()).await.unwrap();
        server.read_exact(&mut request).await.unwrap();
        sent.elapsed()
    });

    let mut config = SessionConfig::new("mock", 5900);
    config.frame_interval_ms = 100;
    let session = Session::connect_stream(client, config).await.unwrap();

    let gap = server_task.await.unwrap();
    assert!(
        gap >= Duration::from_millis(60),
        "second request came after {gap:?}"
    );
    drop(session);
}

#[tokio::test]
async fn standard_clipboard_latin1_multiline() {
    let (client, mut server) = duplex(64 * 1024);
    let task = tokio::spawn(async move {
        Session::connect_stream(client, SessionConfig::new("mock", 5900))
            .await
            .unwrap()
    });
    perform_handshake(&mut server).await;
    read_setup(&mut server).await;
    let session = task.await.unwrap();
    let _ = session.next_event().await;
    session.set_clipboard_sharing(true).await.unwrap();
    session.send_clipboard("Café\r\n£\rÿ", false).await.unwrap();
    let mut message = [0; 16];
    server.read_exact(&mut message).await.unwrap();
    assert_eq!(&message, b"\x06\0\0\0\0\0\0\x08Caf\xe9\n\xa3\n\xff");

    message[0] = 3;
    server.write_all(&message).await.unwrap();
    assert_eq!(
        session.next_event().await.unwrap(),
        Event::Clipboard {
            text: "Café\n£\nÿ".into()
        }
    );
    session.send_clipboard("Café\r\n£\rÿ", true).await.unwrap();
    assert!(session.send_clipboard("中文🙂", false).await.is_err());
    // Neither a reflected clipboard nor an unrepresentable one reached the wire.
    session.send_clipboard("ok", false).await.unwrap();
    let mut next = [0; 10];
    server.read_exact(&mut next).await.unwrap();
    assert_eq!(&next, b"\x06\0\0\0\0\0\0\x02ok");
}

#[tokio::test]
async fn session_round_trip() {
    let (client, mut server) = duplex(64 * 1024);

    let server_task = tokio::spawn(async move {
        perform_handshake(&mut server).await;
        let encodings = read_setup(&mut server).await;
        assert!(!encodings.is_empty());

        let mut pointer = [0u8; 6];
        server.read_exact(&mut pointer).await.unwrap();
        assert_eq!(pointer, [5, 1, 0, 10, 0, 20]);

        let mut key = [0u8; 8];
        server.read_exact(&mut key).await.unwrap();
        assert_eq!(key, [4, 1, 0, 0, 0, 0, 0, 0x61]);

        let mut cut = [0u8; 8];
        server.read_exact(&mut cut).await.unwrap();
        assert_eq!(cut[0], 6);
        let cut_len = u32::from_be_bytes([cut[4], cut[5], cut[6], cut[7]]);
        let mut text = vec![0u8; cut_len as usize];
        server.read_exact(&mut text).await.unwrap();
        assert_eq!(text, b"hey");

        server.write_all(&raw_update()).await.unwrap();

        let mut request = [0u8; 10];
        server.read_exact(&mut request).await.unwrap();
        assert_eq!(request[0], 3);
        assert_eq!(request[1], 1);

        server
            .write_all(&[3, 0, 0, 0, 0, 0, 0, 2, b'h', b'i'])
            .await
            .unwrap();
        server.write_all(&[2]).await.unwrap();
    });

    let session = Session::connect_stream(client, SessionConfig::new("mock", 5900))
        .await
        .unwrap();
    assert!(!session.request_clipboard().await.unwrap());
    session.send_pointer(1, 10, 20).await.unwrap();
    session.send_key(true, 0x61).await.unwrap();
    session.send_clipboard("hey", false).await.unwrap();

    let mut events = Vec::new();
    for _ in 0..5 {
        let event = timeout(Duration::from_secs(2), session.next_event())
            .await
            .unwrap()
            .unwrap();
        events.push(event);
    }

    assert!(matches!(
        events[0],
        Event::Connected {
            width: 2,
            height: 2,
            ..
        }
    ));
    match &events[1] {
        Event::Frame { rects, .. } => {
            assert_eq!(
                rects,
                &[Rect {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 2
                }]
            );
        }
        other => panic!("expected frame, got {other:?}"),
    }
    assert_eq!(
        events[2],
        Event::Clipboard {
            text: "hi".to_owned()
        }
    );
    assert_eq!(events[3], Event::Bell);
    assert!(matches!(events[4], Event::Disconnected { .. }));

    let pixels = session
        .copy_region(Rect {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
        })
        .unwrap();
    assert_eq!(
        pixels,
        vec![
            0, 0, 255, 255, 0, 255, 0, 255, 255, 0, 0, 255, 255, 255, 255, 255
        ]
    );

    server_task.await.unwrap();
}

#[tokio::test]
async fn apple_file_transfer_events() {
    let (client, mut server) = duplex(64 * 1024);
    let task = tokio::spawn(async move {
        Session::connect_stream(client, SessionConfig::new("mock", 5900))
            .await
            .unwrap()
    });
    perform_handshake(&mut server).await;
    let _ = read_setup(&mut server).await;
    let session = task.await.unwrap();
    let connected = timeout(Duration::from_secs(1), session.next_event())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(connected, Event::Connected { .. }));

    let path = "/Users/example/Desktop";
    let mut request = vec![0x1e, 0, 0, 0];
    request.extend_from_slice(&0x1242_fe7eu32.to_be_bytes());
    request.extend_from_slice(&(path.len() as u32).to_be_bytes());
    request.extend_from_slice(path.as_bytes());
    server.write_all(&request).await.unwrap();

    // A drag whose metadata cannot be decoded still resolves the drag,
    // and subsequent file-transfer and session events are delivered.
    let mut incomplete_drag = ft::drag_in_message(7, &[]);
    incomplete_drag[8..12].copy_from_slice(&0u32.to_be_bytes());
    server.write_all(&incomplete_drag).await.unwrap();

    let urls = ["file:///Users/example/Desktop/a.txt"];
    server
        .write_all(&ft::drag_in_message(0x1242_fe7e, &urls))
        .await
        .unwrap();

    let mut payload = Vec::new();
    payload.extend_from_slice(&5u32.to_be_bytes());
    payload.extend_from_slice(b"a.txt");
    let container = ft::Container {
        subtype: ft::SUBTYPE_PROGRESS,
        handle: 3,
        payload: payload.clone(),
    };
    server.write_all(&container.encode()).await.unwrap();

    let event = timeout(Duration::from_secs(1), session.next_event())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        event,
        Event::UploadRequest {
            handle: 0x1242_fe7e,
            path: path.to_string()
        }
    );
    let event = timeout(Duration::from_secs(1), session.next_event())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        event,
        Event::DragOutInfo {
            handle: 7,
            files: Vec::new(),
        }
    );
    let event = timeout(Duration::from_secs(1), session.next_event())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        event,
        Event::DragOutInfo {
            handle: 0x1242_fe7e,
            files: vec![RemoteFile {
                url: "file:///Users/example/Desktop/a.txt".to_string(),
                path: "/Users/example/Desktop/a.txt".to_string(),
                name: "a.txt".to_string(),
            }],
        }
    );
    let event = timeout(Duration::from_secs(1), session.next_event())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        event,
        Event::FileTransfer {
            subtype: ft::SUBTYPE_PROGRESS,
            handle: 3,
            payload
        }
    );
}

#[tokio::test]
async fn client_sends_file_transfer_messages() {
    let (client, mut server) = duplex(64 * 1024);
    let task = tokio::spawn(async move {
        Session::connect_stream(client, SessionConfig::new("mock", 5900))
            .await
            .unwrap()
    });
    perform_handshake(&mut server).await;
    let _ = read_setup(&mut server).await;
    let session = task.await.unwrap();

    assert_eq!(session.next_transfer_handle(), 1);
    assert_eq!(session.next_transfer_handle(), 2);

    let url = "file:///tmp/a.txt";
    session
        .announce_upload(1, &[url.to_string()])
        .await
        .unwrap();
    session
        .upload_destination(1, "/Users/example/Desktop")
        .await
        .unwrap();
    session.upload_summary(1, 1600, 1, 0).await.unwrap();
    let entry = ft::Entry {
        kind: ft::EntryKind::File,
        name: "a.txt",
        data_size: 1600,
        resource_size: 0,
        mode: 0o100_644,
        nesting: 0,
        created: ft::timestamp_1904(1_782_000_000),
        accessed: ft::timestamp_1904(1_782_000_000),
        changed: ft::timestamp_1904(1_782_000_000),
        modified: ft::timestamp_1904(1_782_000_000),
        finder_info: [0; 32],
        link_target: None,
    };
    session.upload_entry(1, &entry).await.unwrap();
    session.upload_data(1, &[7u8; 1000]).await.unwrap();
    session.upload_complete(1).await.unwrap();
    session.cancel_transfer(2).await.unwrap();
    session.start_drag_out(3).await.unwrap();
    session.request_download(4, "/tmp/b.txt").await.unwrap();

    let expected = [
        ft::drag_in_message(1, &[url]),
        ft::upload_destination(1, "/Users/example/Desktop").encode(),
        ft::upload_summary(1, 1600, 1, 0).encode(),
        ft::upload_entry(1, &entry).unwrap().encode(),
        ft::upload_data(1, &[7u8; 1000]).unwrap().encode(),
        ft::upload_complete(1).encode(),
        ft::transfer_cancel(2).encode(),
        ft::drag_out_start(3),
        ft::download_request(4, "/tmp/b.txt").encode(),
    ];
    for message in expected {
        let mut actual = vec![0u8; message.len()];
        server.read_exact(&mut actual).await.unwrap();
        assert_eq!(actual, message);
    }
}

#[tokio::test]
async fn apple_keepalive_and_pasteboard_are_consumed() {
    let (client, mut server) = duplex(64 * 1024);
    let task = tokio::spawn(async move {
        Session::connect_stream(client, SessionConfig::new("mock", 5900))
            .await
            .unwrap()
    });
    perform_handshake(&mut server).await;
    let _ = read_setup(&mut server).await;
    let session = task.await.unwrap();
    let connected = timeout(Duration::from_secs(1), session.next_event())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(connected, Event::Connected { .. }));

    // Apple keepalive (id 20): fixed eight bytes.
    server
        .write_all(&[0x14, 0x00, 0x04, 0x00, 0x04, 0x00, 0x01, 0x02])
        .await
        .unwrap();
    // Apple pasteboard (id 31): 16-byte header, compressed length at [12..16].
    let mut pasteboard = vec![0x1f, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 2];
    pasteboard.extend_from_slice(&[0x78, 0xda]);
    server.write_all(&pasteboard).await.unwrap();
    server.write_all(&raw_update()).await.unwrap();

    let event = timeout(Duration::from_secs(1), session.next_event())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event, Event::ClipboardRequest);
    let event = timeout(Duration::from_secs(1), session.next_event())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(event, Event::Frame { .. }));
}

async fn read_pasteboard_message(server: &mut DuplexStream) -> Vec<u8> {
    let mut header = [0u8; 16];
    server.read_exact(&mut header).await.unwrap();
    assert_eq!(header[0], 0x1f);
    let compressed = u32::from_be_bytes(header[12..16].try_into().unwrap()) as usize;
    let mut message = header.to_vec();
    message.resize(16 + compressed, 0);
    server.read_exact(&mut message[16..]).await.unwrap();
    message
}

#[tokio::test]
async fn apple_clipboard_request_upload_and_replay() {
    let (client, mut server) = duplex(64 * 1024);
    let task = tokio::spawn(async move {
        let mut config = SessionConfig::new("mock", 5900);
        config.apple_session = true;
        Session::connect_stream(client, config).await.unwrap()
    });
    server.write_all(b"RFB 003.889\n").await.unwrap();
    let mut version = [0u8; 12];
    server.read_exact(&mut version).await.unwrap();
    assert_eq!(&version, b"RFB 003.889\n");
    server.write_all(&[1, 1]).await.unwrap();
    let mut security = [0u8; 1];
    server.read_exact(&mut security).await.unwrap();
    assert_eq!(security[0], 1);
    server.write_all(&0u32.to_be_bytes()).await.unwrap();
    let mut client_init = [0u8; 1];
    server.read_exact(&mut client_init).await.unwrap();
    assert_eq!(client_init[0], 0xc1);
    server
        .write_all(&apple_server_init((1 << 32) | (1 << 41)))
        .await
        .unwrap();
    let mut apple = [0u8; 66];
    server.read_exact(&mut apple).await.unwrap();
    let _ = read_setup(&mut server).await;
    let session = task.await.unwrap();

    let connected = timeout(Duration::from_secs(1), session.next_event())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(connected, Event::Connected { .. }));

    // macOS misc status uses a 16-bit length, family and command.
    // A changed clipboard is not an instruction to send local data.
    let changed = [0x14, 0, 0, 4, 0, 1, 0, 2];
    server.write_all(&changed).await.unwrap();
    server.write_all(&[2]).await.unwrap();
    assert_eq!(session.next_event().await.unwrap(), Event::Bell);
    let mut byte = [0; 1];
    assert!(
        timeout(Duration::from_millis(100), server.read_exact(&mut byte))
            .await
            .is_err()
    );

    assert!(session.request_clipboard().await.unwrap());
    let mut request = [0; 8];
    server.read_exact(&mut request).await.unwrap();
    assert_eq!(&request[..4], &[0x0b, 0, 0, 0]);
    let timestamp = u32::from_le_bytes(request[4..].try_into().unwrap());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        - 978_307_200;
    assert!(now.abs_diff(u64::from(timestamp)) < 5);
    let reply = rfb_engine::apple_input::client_pasteboard_message("fresh text");
    server.write_all(&reply).await.unwrap();
    assert_eq!(
        session.next_event().await.unwrap(),
        Event::Clipboard {
            text: "fresh text".into()
        }
    );

    // Apple event subtype 2: server asks for the client clipboard.
    server
        .write_all(&[0x14, 0x00, 0x04, 0x00, 0x04, 0x00, 0x01, 0x02])
        .await
        .unwrap();
    let event = timeout(Duration::from_secs(1), session.next_event())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event, Event::ClipboardRequest);

    let text = "Hello, 世界\nZażółć 🙂 e\u{301}";
    session.set_clipboard_sharing(true).await.unwrap();
    server.read_exact(&mut request).await.unwrap();
    assert_eq!(request, [0x15, 0, 0, 1, 0, 0, 0, 0]);
    // Ignore other commands/families, including a high command byte.
    for status in [
        [0x14, 0, 0, 4, 0, 1, 0, 4],
        [0x14, 0, 0, 4, 0, 2, 0, 2],
        [0x14, 0, 0, 4, 0, 1, 1, 2],
    ] {
        server.write_all(&status).await.unwrap();
    }
    server.write_all(&changed[..3]).await.unwrap();
    server.write_all(&changed[3..]).await.unwrap();
    timeout(Duration::from_secs(1), server.read_exact(&mut request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&request[..4], &[0x0b, 0, 0, 0]);
    let remote = "远端 🍏";
    server
        .write_all(&rfb_engine::apple_input::client_pasteboard_message(remote))
        .await
        .unwrap();
    assert_eq!(
        session.next_event().await.unwrap(),
        Event::Clipboard {
            text: remote.into()
        }
    );
    session.send_clipboard(remote, true).await.unwrap();
    assert!(
        timeout(Duration::from_millis(100), server.read_exact(&mut byte))
            .await
            .is_err()
    );

    session.send_clipboard(text, false).await.unwrap();
    let message = read_pasteboard_message(&mut server).await;
    let pasteboard = rfb_engine::apple_input::parse_server_pasteboard(&message).unwrap();
    assert_eq!(pasteboard.text.as_deref(), Some(text));

    // The same clipboard is not sent twice (echo-loop guard).
    session.send_clipboard(text, true).await.unwrap();
    assert!(
        timeout(Duration::from_millis(200), server.read_exact(&mut byte))
            .await
            .is_err()
    );

    // Subtype 3 asks the client to replay its last pasteboard.
    server
        .write_all(&[0x14, 0x00, 0x04, 0x00, 0x04, 0x00, 0x01, 0x03])
        .await
        .unwrap();
    let replay = read_pasteboard_message(&mut server).await;
    assert_eq!(replay, message);

    // The host replaced its clipboard. Suppress its echo but permit the user
    // to copy a previously sent value again.
    server.write_all(&reply).await.unwrap();
    assert!(matches!(
        session.next_event().await.unwrap(),
        Event::Clipboard { .. }
    ));
    session.send_clipboard("fresh text", true).await.unwrap();
    session.send_clipboard(text, true).await.unwrap();
    assert_eq!(read_pasteboard_message(&mut server).await, message);

    session.set_clipboard_sharing(false).await.unwrap();
    server.read_exact(&mut request).await.unwrap();
    assert_eq!(request, [0x15, 0, 0, 2, 0, 0, 0, 0]);
    session.send_clipboard(text, false).await.unwrap();
    assert_eq!(read_pasteboard_message(&mut server).await, message);
    session.send_clipboard("private", true).await.unwrap();
    server.write_all(&changed).await.unwrap();
    server
        .write_all(&[0x14, 0, 4, 0, 4, 0, 1, 3])
        .await
        .unwrap();
    assert!(
        timeout(Duration::from_millis(100), server.read_exact(&mut byte))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn apple_client_version_message_is_sent_verbatim() {
    let (client, mut server) = duplex(64 * 1024);
    let task = tokio::spawn(async move {
        Session::connect_stream(client, SessionConfig::new("mock", 5900))
            .await
            .unwrap()
    });
    perform_handshake(&mut server).await;
    let _ = read_setup(&mut server).await;
    let session = task.await.unwrap();
    session.send_apple_client_version().await.unwrap();

    let mut message = [0u8; 66];
    server.read_exact(&mut message).await.unwrap();
    assert_eq!(message[0], 0x21);
    assert_eq!(&message[1..6], &[0x00, 0x00, 0x3e, 0x00, 0x01]);
    assert_eq!(&message[34..39], &[0xb0, 0x00, 0x08, 0x03, 0xa0]);
}

#[tokio::test]
async fn download_receives_file() {
    let (client, mut server) = duplex(64 * 1024);
    let task = tokio::spawn(async move {
        Session::connect_stream(client, SessionConfig::new("mock", 5900))
            .await
            .unwrap()
    });
    perform_handshake(&mut server).await;
    let _ = read_setup(&mut server).await;
    let session = task.await.unwrap();
    let connected = timeout(Duration::from_secs(1), session.next_event())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(connected, Event::Connected { .. }));

    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("openscreens-download-{unique}"));
    std::fs::create_dir_all(&root).unwrap();

    session
        .start_download(7, "/remote/hello.txt", root.clone())
        .await
        .unwrap();

    // The client sends a 0x22/0x0001 download request.
    let mut header = [0u8; 14];
    server.read_exact(&mut header).await.unwrap();
    assert_eq!(header[0], 0x22);
    let length = u32::from_be_bytes(header[2..6].try_into().unwrap()) as usize;
    assert_eq!(
        u16::from_be_bytes(header[8..10].try_into().unwrap()),
        ft::SUBTYPE_DOWNLOAD_REQUEST
    );
    assert_eq!(u32::from_be_bytes(header[10..14].try_into().unwrap()), 7);
    let mut payload = vec![0u8; length - 8];
    server.read_exact(&mut payload).await.unwrap();

    let entry = ft::Entry {
        kind: ft::EntryKind::File,
        name: "hello.txt",
        data_size: 5,
        resource_size: 0,
        mode: 0o100_644,
        nesting: 0,
        created: 0,
        accessed: 0,
        changed: 0,
        modified: 0,
        finder_info: [0; 32],
        link_target: None,
    };
    let messages = [
        ft::upload_summary(7, 5, 1, 0).encode(),
        ft::upload_entry(7, &entry).unwrap().encode(),
        ft::upload_data(7, b"hello").unwrap().encode(),
        ft::upload_complete(7).encode(),
    ];
    for message in messages {
        server.write_all(&message).await.unwrap();
    }

    let mut complete = None;
    for _ in 0..8 {
        let event = timeout(Duration::from_secs(1), session.next_event())
            .await
            .unwrap()
            .unwrap();
        if let Event::DownloadComplete {
            handle,
            files,
            bytes,
            error,
            ..
        } = event
        {
            assert_eq!(handle, 7);
            assert_eq!(files, 1);
            assert_eq!(bytes, 5);
            assert!(error.is_none());
            complete = Some(());
            break;
        }
    }
    assert!(complete.is_some());
    assert_eq!(std::fs::read(root.join("hello.txt")).unwrap(), b"hello");
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn apple_desktop_info_populates_displays() {
    let (client, mut server) = duplex(64 * 1024);
    let task = tokio::spawn(async move {
        Session::connect_stream(client, SessionConfig::new("mock", 5900))
            .await
            .unwrap()
    });
    perform_handshake(&mut server).await;
    let _ = read_setup(&mut server).await;
    let session = task.await.unwrap();
    let connected = timeout(Duration::from_secs(1), session.next_event())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(connected, Event::Connected { .. }));

    let mut payload = Vec::new();
    payload.extend_from_slice(&3840u16.to_be_bytes());
    payload.extend_from_slice(&2160u16.to_be_bytes());
    payload.extend_from_slice(&0u32.to_be_bytes());
    payload.extend_from_slice(&1u16.to_be_bytes());
    payload.extend_from_slice(&7u32.to_be_bytes());
    payload.extend_from_slice(&1920u16.to_be_bytes());
    payload.extend_from_slice(&1080u16.to_be_bytes());
    payload.extend_from_slice(&0u32.to_be_bytes());
    payload.extend_from_slice(&[32, 24, 0, 1]);
    payload.extend_from_slice(&255u16.to_be_bytes());
    payload.extend_from_slice(&255u16.to_be_bytes());
    payload.extend_from_slice(&255u16.to_be_bytes());
    payload.extend_from_slice(&[16, 8, 0, 0, 0, 0]);

    let mut update = vec![0, 0];
    update.extend_from_slice(&1u16.to_be_bytes());
    update.extend_from_slice(&0u16.to_be_bytes());
    update.extend_from_slice(&0u16.to_be_bytes());
    update.extend_from_slice(&0u16.to_be_bytes());
    update.extend_from_slice(&0u16.to_be_bytes());
    update.extend_from_slice(&1101i32.to_be_bytes());
    update.extend_from_slice(&payload);
    server.write_all(&update).await.unwrap();

    let event = timeout(Duration::from_secs(1), session.next_event())
        .await
        .unwrap()
        .unwrap();
    let Event::DesktopLayout {
        width,
        height,
        screens,
    } = event
    else {
        panic!("unexpected event: {event:?}");
    };
    assert_eq!((width, height), (3840, 2160));
    assert_eq!(screens.len(), 1);
    assert_eq!(screens[0].id, 7);
    assert_eq!((screens[0].width, screens[0].height), (1920, 1080));
}

async fn perform_apple_handshake(server: &mut DuplexStream) {
    apple_handshake_with_init(server, server_init()).await;
}

async fn apple_handshake_with_init(server: &mut DuplexStream, init: Vec<u8>) {
    server.write_all(b"RFB 003.889\n").await.unwrap();
    let mut version = [0u8; 12];
    server.read_exact(&mut version).await.unwrap();
    assert_eq!(&version, b"RFB 003.889\n");

    server.write_all(&[1, 1]).await.unwrap();
    let mut security = [0u8; 1];
    server.read_exact(&mut security).await.unwrap();
    assert_eq!(security[0], 1);

    server.write_all(&0u32.to_be_bytes()).await.unwrap();
    let mut client_init = [0u8; 1];
    server.read_exact(&mut client_init).await.unwrap();
    assert_eq!(client_init[0], 0xc1);

    server.write_all(&init).await.unwrap();
    let mut apple = [0u8; 66];
    server.read_exact(&mut apple).await.unwrap();
    assert_eq!(apple[0], 0x21);
}

#[tokio::test]
async fn quality_changes_refresh_the_viewport_without_reconnecting() {
    timeout(Duration::from_secs(3), async {
        for (apple, adaptive_dct, quality) in [
            (false, true, 9),
            (true, false, 9),
            (true, true, 9),
            (true, true, 6),
            (true, true, 3),
        ] {
            let (client, mut server) = duplex(4096);
            let mut config = SessionConfig::new("mock", 5900);
            config.quality = quality;
            config.apple_session = apple;
            config.adaptive_dct = adaptive_dct;
            let task = tokio::spawn(Session::connect_stream(client, config));
            if apple {
                let mut init = server_init();
                init[..4].copy_from_slice(&[0, 8, 0, 8]);
                apple_handshake_with_init(&mut server, init).await;
            } else {
                perform_handshake(&mut server).await;
            }
            let dct = rfb_proto::encoding::Encoding::AppleAdaptiveDct.to_id();
            let dct_available = apple && adaptive_dct;
            let initial = read_setup(&mut server).await;
            assert_eq!(initial.contains(&dct), dct_available && quality == 9);
            let session = task.await.unwrap().unwrap();
            assert_eq!(session.is_apple_remote(), apple);
            assert!(!session.supports_file_upload());
            assert!(!session.supports_file_download());
            assert!(session.set_quality(10).await.is_err());

            let mut request = [0; 10];
            let viewport = Rect {
                x: 1,
                y: 1,
                width: 1,
                height: 1,
            };
            session.set_viewport(Some(viewport)).await.unwrap();
            server.read_exact(&mut request).await.unwrap();
            let refresh = [3, 0, 0, 1, 0, 1, 0, 1, 0, 1];
            assert_eq!(request, refresh);

            for level in [3, 6, 9] {
                session.set_quality(level).await.unwrap();
                let encodings = read_encodings(&mut server).await;
                assert!(encodings.contains(&(i32::from(level) - 32)));
                let offers_dct = level == 9 && dct_available;
                assert_eq!(encodings.contains(&dct), offers_dct);
                let preferred = if offers_dct {
                    dct
                } else {
                    rfb_proto::encoding::Encoding::Tight.to_id()
                };
                assert_eq!(encodings[0], preferred);
                if level == quality {
                    assert_eq!(initial, encodings);
                }
                assert!(encodings.contains(&rfb_proto::encoding::Encoding::Zrle.to_id()));
                server.read_exact(&mut request).await.unwrap();
                assert_eq!(request, refresh);
            }
            let update = if dct_available {
                adaptive_dct_update(&[0, 15, 25, 0, 0, 7, 0x50, 0, 0x10, 0, 0])
            } else {
                raw_update()
            };
            server.write_all(&update).await.unwrap();
            while !matches!(session.next_event().await.unwrap(), Event::Frame { .. }) {}
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request, [3, 1, 0, 1, 0, 1, 0, 1, 0, 1]);
        }
    })
    .await
    .expect("quality change and subsequent frame");
}

#[tokio::test]
async fn apple_file_transfer_capabilities_are_directional() {
    timeout(Duration::from_secs(3), async {
        let common = (1 << 29) | (1 << 31);
        let upload = 1 << 33;
        let download = 1 << 49;
        for (bits, can_upload, can_download) in [
            (0, false, false),
            (common, false, false),
            (upload | download, false, false),
            (common | upload, true, false),
            (common | download, false, true),
            (common | upload | download, true, true),
        ] {
            let (client, mut server) = duplex(4096);
            let mut config = SessionConfig::new("mock", 5900);
            config.apple_session = true;
            let task = tokio::spawn(Session::connect_stream(client, config));
            apple_handshake_with_init(&mut server, apple_server_init(bits)).await;
            read_setup(&mut server).await;
            let session = task.await.unwrap().unwrap();
            assert!(session.is_apple_remote());
            assert_eq!(session.supports_file_upload(), can_upload);
            assert_eq!(session.supports_file_download(), can_download);
        }
    })
    .await
    .expect("Apple ServerInit capability handshake");
}

#[tokio::test]
async fn curtain_requests_require_the_advertised_capability() {
    for bits in [1 << 50, 1 << 51] {
        let (client, mut server) = duplex(4096);
        let mut config = SessionConfig::new("mock", 5900);
        config.apple_session = true;
        let task = tokio::spawn(Session::connect_stream(client, config));
        apple_handshake_with_init(&mut server, apple_server_init(bits)).await;
        read_setup(&mut server).await;
        let session = task.await.unwrap().unwrap();
        let supported = bits == 1 << 51;
        assert_eq!(session.supports_curtain_mode(), supported);
        assert_eq!(session.request_curtain_mode(true).await.is_ok(), supported);
        assert_eq!(session.request_curtain_mode(false).await.is_ok(), supported);
        if supported {
            let mut bytes = [0; 23];
            server.read_exact(&mut bytes).await.unwrap();
            assert_eq!(&bytes, b"\x0c\0\0\0\0\x0bOpenScreens\x0c\0\0\x01\0\0");
        }
        session.request_refresh().await.unwrap();
        let mut refresh = [0; 10];
        server.read_exact(&mut refresh).await.unwrap();
        assert_eq!(refresh[0], 3);
    }
}

fn dct_table_rectangle() -> Vec<u8> {
    let mut rect = vec![0, 0, 0, 0, 0, 2, 0, 2];
    rect.extend_from_slice(&1011i32.to_be_bytes());
    rect.extend_from_slice(&129u32.to_be_bytes());
    rect.push(2);
    rect.extend_from_slice(&[1; 128]);
    rect
}

#[tokio::test]
async fn standalone_dct_tables_request_first_pixels_only_once() {
    let (client, mut server) = duplex(256);
    let peer = tokio::spawn(async move {
        perform_apple_handshake(&mut server).await;
        read_setup(&mut server).await;
        let mut tables = vec![0, 0, 0, 1];
        tables.extend(dct_table_rectangle());
        let mut request = [0; 10];
        for incremental in [0, 1] {
            server.write_all(&tables).await.unwrap();
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request, [3, incremental, 0, 0, 0, 0, 0, 2, 0, 2]);
        }
    });
    let mut config = SessionConfig::new("mock", 5900);
    config.apple_session = true;
    config.adaptive_dct = true;
    let _session = Session::connect_stream(client, config).await.unwrap();
    timeout(Duration::from_secs(2), peer)
        .await
        .unwrap()
        .unwrap();
}

fn apple_layout_update() -> Vec<u8> {
    let mut update = vec![0, 0, 0, 1];
    update.extend_from_slice(&[0; 8]);
    update.extend_from_slice(&1105i32.to_be_bytes());
    update.extend_from_slice(&76u16.to_be_bytes());
    update.extend_from_slice(&[0, 0, 0, 2, 0, 2, 0, 2, 0, 2]);
    update.extend_from_slice(&[0; 8]);
    update.extend_from_slice(&1u16.to_be_bytes());
    update.extend_from_slice(&1f64.to_be_bytes());
    update.extend_from_slice(&1f64.to_be_bytes());
    update.extend_from_slice(&1u32.to_be_bytes());
    for _ in 0..2 {
        update.extend_from_slice(&[0, 0, 0, 0, 0, 2, 0, 2]);
    }
    update.extend_from_slice(&[0; 4]);
    update.extend_from_slice(&rfb_proto::pixel_format::PixelFormat::bgra8888().encode());
    update
}

fn apple_cursor_update(id: u32, hotspot_x: u16, pixels: &[u8]) -> Vec<u8> {
    use std::io::Write;

    let mut update = vec![0, 0, 0, 1];
    update.extend(hotspot_x.to_be_bytes());
    update.extend_from_slice(&[0, 0]);
    let side: u16 = if pixels.is_empty() { 0 } else { 2 };
    update.extend(side.to_be_bytes());
    update.extend(side.to_be_bytes());
    update.extend(1104i32.to_be_bytes());
    update.extend(id.to_be_bytes());
    let compressed = if pixels.is_empty() {
        Vec::new()
    } else {
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(pixels).unwrap();
        encoder.finish().unwrap()
    };
    update.extend((compressed.len() as u32).to_be_bytes());
    update.extend(compressed);
    update
}

#[tokio::test]
async fn apple_cursor_updates_continue_after_unchanged_layout() {
    timeout(Duration::from_secs(3), async {
        let (client, mut server) = duplex(4096);
        let peer = tokio::spawn(async move {
            perform_apple_handshake(&mut server).await;
            assert!(read_setup(&mut server).await.contains(&1104));

            // First full image completes the polled bootstrap.
            server.write_all(&raw_update()).await.unwrap();
            let mut request = [0; 10];
            let full = [3, 0, 0, 0, 0, 0, 0, 2, 0, 2];
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request, full);
            let mut auto = [0; 16];
            let expected = [9, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 2];
            server.read_exact(&mut auto).await.unwrap();
            assert_eq!(auto, expected);

            server
                .write_all(&apple_cursor_update(1, 0, &[255; 20]))
                .await
                .unwrap();
            server
                .write_all(&apple_cursor_update(2, 1, &[127; 20]))
                .await
                .unwrap();
            // A session transition may report the very same geometry.
            server.write_all(&apple_layout_update()).await.unwrap();
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request, full);
            server.read_exact(&mut auto).await.unwrap();
            assert_eq!(auto, expected);
            server
                .write_all(&apple_cursor_update(1, 0, &[]))
                .await
                .unwrap();
        });

        let mut config = SessionConfig::new("mock", 5900);
        config.apple_session = true;
        config.local_cursor = true;
        let session = Session::connect_stream(client, config).await.unwrap();
        let mut hotspots = Vec::new();
        while hotspots.len() < 3 {
            match session.next_event().await.unwrap() {
                Event::Cursor(cursor) => hotspots.push(cursor.hotspot_x),
                Event::Disconnected { reason, .. } => panic!("{reason}"),
                _ => {}
            }
        }
        assert_eq!(hotspots, [0, 1, 0]);
        peer.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn apple_on_demand_requests_follow_complete_updates_and_keep_cursor_shapes() {
    timeout(Duration::from_secs(3), async {
        let (client, mut server) = duplex(4096);
        let (change_viewport, viewport_ready) = tokio::sync::oneshot::channel();
        let peer = tokio::spawn(async move {
            perform_apple_handshake(&mut server).await;
            assert!(read_setup(&mut server).await.contains(&1104));

            let pixels = raw_update();
            server.write_all(&pixels).await.unwrap();
            let mut request = [0; 10];
            let full = [3, 0, 0, 0, 0, 0, 0, 2, 0, 2];
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request, full);
            let mut auto = [0; 16];
            let cursor_subscription = [9, 0, 0, 1, 0, 0x98, 0x96, 0x80, 0, 0, 0, 0, 0, 0, 0, 0];
            server.read_exact(&mut auto).await.unwrap();
            assert_eq!(auto, cursor_subscription);

            // Neither cursor shape consumes the full request in flight.
            server
                .write_all(&apple_cursor_update(1, 0, &[255; 20]))
                .await
                .unwrap();
            server
                .write_all(&apple_cursor_update(2, 1, &[127; 20]))
                .await
                .unwrap();
            let mut byte = [0];
            assert!(
                timeout(Duration::from_millis(25), server.read_exact(&mut byte))
                    .await
                    .is_err()
            );

            // Even the idle retry must wait while a pixel update is incomplete.
            let last_byte = pixels.len() - 1;
            server.write_all(&pixels[..last_byte]).await.unwrap();
            assert!(
                timeout(Duration::from_millis(300), server.read_exact(&mut byte))
                    .await
                    .is_err()
            );
            server.write_all(&pixels[last_byte..]).await.unwrap();
            let incremental = [3, 1, 0, 0, 0, 0, 0, 2, 0, 2];
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request, incremental);

            // Once idle, a new incremental request can recover a pull the server dropped.
            assert!(
                timeout(Duration::from_millis(100), server.read_exact(&mut byte))
                    .await
                    .is_err()
            );
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request, incremental);

            // A session transition can clear the subscription without changing the size.
            server.write_all(&apple_layout_update()).await.unwrap();
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request, full);
            server.read_exact(&mut auto).await.unwrap();
            assert_eq!(auto, cursor_subscription);
            server
                .write_all(&apple_cursor_update(1, 0, &[]))
                .await
                .unwrap();
            assert!(
                timeout(Duration::from_millis(25), server.read_exact(&mut byte))
                    .await
                    .is_err()
            );

            let mut resize = vec![0, 0, 0, 1, 0, 0, 0, 0, 0, 3, 0, 2];
            resize.extend_from_slice(&(-223i32).to_be_bytes());
            server.write_all(&resize).await.unwrap();
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request, [3, 0, 0, 0, 0, 0, 0, 3, 0, 2]);

            change_viewport.send(()).unwrap();
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request, [3, 0, 0, 1, 0, 0, 0, 1, 0, 2]);
            server.read_exact(&mut auto).await.unwrap();
            assert_eq!(auto, cursor_subscription);
        });
        let mut config = SessionConfig::new("mock", 5900);
        config.apple_session = true;
        config.apple_frame_updates = AppleFrameUpdateMode::OnDemand;
        config.local_cursor = true;
        let session = Session::connect_stream(client, config).await.unwrap();
        let mut hotspots = Vec::new();
        while hotspots.len() < 3 {
            match session.next_event().await.unwrap() {
                Event::Cursor(cursor) => hotspots.push(cursor.hotspot_x),
                Event::Disconnected { reason, .. } => panic!("{reason}"),
                _ => {}
            }
        }
        assert_eq!(hotspots, [0, 1, 0]);
        viewport_ready.await.unwrap();
        session
            .set_viewport(Some(Rect {
                x: 1,
                y: 0,
                width: 1,
                height: 2,
            }))
            .await
            .unwrap();
        peer.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn apple_layout_before_pixels_requests_one_full_refresh() {
    // Force the combined rectangle payload to span multiple reads.
    let (client, mut server) = duplex(32);
    let peer = tokio::spawn(async move {
        perform_apple_handshake(&mut server).await;
        read_setup(&mut server).await;

        // DisplayInfo2 and a DCT quantisation table in one update.
        let mut update = apple_layout_update();
        update[3] = 2;
        update.extend(dct_table_rectangle());
        let mut request = [0; 10];
        for incremental in [0, 1] {
            server.write_all(&update).await.unwrap();
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request, [3, incremental, 0, 0, 0, 0, 0, 2, 0, 2]);
        }
        server.write_all(&raw_update()).await.unwrap();
        server.read_exact(&mut request).await.unwrap();
        assert_eq!(request[1], 1);
    });

    let mut config = SessionConfig::new("mock", 5900);
    config.apple_session = true;
    config.adaptive_dct = true;
    let session = Session::connect_stream(client, config).await.unwrap();
    timeout(Duration::from_secs(2), peer)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        session.next_event().await,
        Some(Event::Connected { .. })
    ));
    for _ in 0..2 {
        assert!(matches!(
            session.next_event().await,
            Some(Event::DesktopLayout { .. })
        ));
    }
    assert!(matches!(
        session.next_event().await,
        Some(Event::Frame { sequence: 1, .. })
    ));
    let rect = Rect {
        x: 0,
        y: 0,
        width: WIDTH,
        height: HEIGHT,
    };
    assert_eq!(session.copy_region(rect).unwrap(), raw_update()[16..]);
}

#[tokio::test]
async fn missing_adaptive_dct_cache_entry_falls_back_to_standard_encodings() {
    let (client, mut server) = duplex(64 * 1024);

    let task = tokio::spawn(async move {
        perform_apple_handshake(&mut server).await;
        let encodings = read_setup(&mut server).await;
        assert!(encodings.contains(&1011));

        let mut update = vec![0, 0];
        update.extend_from_slice(&1u16.to_be_bytes());
        update.extend_from_slice(&0u16.to_be_bytes());
        update.extend_from_slice(&0u16.to_be_bytes());
        update.extend_from_slice(&WIDTH.to_be_bytes());
        update.extend_from_slice(&HEIGHT.to_be_bytes());
        update.extend_from_slice(&1011i32.to_be_bytes());
        update.extend_from_slice(&6u32.to_be_bytes());
        // Type 1 asks for coefficient cache slot 1 before it has been filled.
        update.extend_from_slice(&[1, 0, 0, 0xc0, 0, 0x20]);
        server.write_all(&update).await.unwrap();

        let mut header = [0u8; 4];
        server.read_exact(&mut header).await.unwrap();
        assert_eq!(header[0], 2);
        let count = usize::from(u16::from_be_bytes([header[2], header[3]]));
        let mut raw = vec![0u8; count * 4];
        server.read_exact(&mut raw).await.unwrap();
        let ids: Vec<i32> = raw
            .as_chunks::<4>()
            .0
            .iter()
            .map(|id| i32::from_be_bytes([id[0], id[1], id[2], id[3]]))
            .collect();
        assert!(!ids.contains(&1011));

        let mut request = [0u8; 10];
        server.read_exact(&mut request).await.unwrap();
        assert_eq!(request[0], 3);
        assert_eq!(request[1], 0);

        server.write_all(&raw_update()).await.unwrap();
    });

    let mut config = SessionConfig::new("mock", 5900);
    config.apple_session = true;
    config.adaptive_dct = true;
    let session = Session::connect_stream(client, config).await.unwrap();
    let connected = timeout(Duration::from_secs(2), session.next_event())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(connected, Event::Connected { .. }));

    let frame = timeout(Duration::from_secs(2), session.next_event())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(frame, Event::Frame { .. }), "got {frame:?}");
    task.await.unwrap();
}

#[tokio::test]
async fn missing_first_adaptive_dct_frame_retries_after_standard_frame() {
    timeout(Duration::from_secs(8), async {
        let (client, mut server) = duplex(4096);
        let (fallback_sent, fallback_ready) = tokio::sync::oneshot::channel();
        let peer = tokio::spawn(async move {
            perform_apple_handshake(&mut server).await;
            assert!(read_setup(&mut server).await.contains(&1011));

            let frame = raw_update();
            // A partial header alone must not defer fallback.
            server.write_all(&frame[..2]).await.unwrap();
            let fallback = read_encodings(&mut server).await;
            assert!(!fallback.contains(&1011));
            let mut request = [0; 10];
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request, [3, 0, 0, 0, 0, 0, 0, 2, 0, 2]);

            fallback_sent.send(()).unwrap();
            // A manual High selection does not withdraw the fallback before it
            // has produced pixels.
            assert!(!read_encodings(&mut server).await.contains(&1011));
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request[0..2], [3, 0]);
            server.write_all(&frame[2..]).await.unwrap();
            let retry = read_encodings(&mut server).await;
            assert_eq!(retry.first(), Some(&1011));
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request, [3, 0, 0, 0, 0, 0, 0, 2, 0, 2]);

            let mut subscription = [0; 16];
            server.read_exact(&mut subscription).await.unwrap();
            assert_eq!(
                subscription,
                [9, 0, 0, 1, 0, 0x98, 0x96, 0x80, 0, 0, 0, 0, 0, 0, 0, 0]
            );

            server.write_all(&small_adaptive_dct_base()).await.unwrap();
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request[0..2], [3, 1]);
        });
        let mut config = SessionConfig::new("mock", 5900);
        config.apple_session = true;
        config.adaptive_dct = true;
        config.apple_frame_updates = AppleFrameUpdateMode::OnDemand;
        config.local_cursor = true;
        let session = Session::connect_stream(client, config).await.unwrap();
        assert!(matches!(
            session.next_event().await,
            Some(Event::Connected { .. })
        ));
        fallback_ready.await.unwrap();
        session.set_quality(9).await.unwrap();
        assert!(matches!(
            session.next_event().await,
            Some(Event::Frame { sequence: 1, .. })
        ));
        assert!(matches!(
            session.next_event().await,
            Some(Event::Frame { sequence: 2, .. })
        ));
        peer.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn slow_adaptive_dct_base_payload_keeps_its_encoding() {
    timeout(Duration::from_secs(8), async {
        let (client, mut server) = duplex(4096);
        let peer = tokio::spawn(async move {
            perform_apple_handshake(&mut server).await;
            assert!(read_setup(&mut server).await.contains(&1011));

            let frame = small_adaptive_dct_base();
            // The first payload byte identifies a base rectangle, but the
            // remaining bytes are still in transit at the startup deadline.
            server.write_all(&frame[..22]).await.unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
            server.write_all(&frame[22..25]).await.unwrap();
            assert!(
                timeout(Duration::from_millis(1500), server.read_u8())
                    .await
                    .is_err()
            );
            server.write_all(&frame[25..]).await.unwrap();
            let mut request = [0; 10];
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request[0..2], [3, 1]);
        });
        let session = connect_adaptive_dct_test(client).await;
        assert!(matches!(
            session.next_event().await,
            Some(Event::Frame { sequence: 1, .. })
        ));
        peer.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn ignored_adaptive_dct_retry_returns_to_standard_encodings_once() {
    timeout(Duration::from_secs(10), async {
        let (client, mut server) = duplex(4096);
        let peer = tokio::spawn(async move {
            perform_apple_handshake(&mut server).await;
            read_setup(&mut server).await;

            let mut request = [0; 10];
            assert!(!read_encodings(&mut server).await.contains(&1011));
            server.read_exact(&mut request).await.unwrap();
            server.write_all(&raw_update()).await.unwrap();
            assert_eq!(read_encodings(&mut server).await.first(), Some(&1011));
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request[0..2], [3, 0]);

            // Standard pixels may already be in flight and don't prove DCT works.
            server.write_all(&raw_update()).await.unwrap();
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request[0..2], [3, 1]);
            assert!(!read_encodings(&mut server).await.contains(&1011));
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request[0..2], [3, 0]);

            server.write_all(&raw_update()).await.unwrap();
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request[0..2], [3, 1]);
        });
        let session = connect_adaptive_dct_test(client).await;
        for expected in 1..=3 {
            assert!(matches!(session.next_event().await, Some(Event::Frame { sequence, .. }) if sequence == expected));
        }
        peer.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn lower_quality_during_adaptive_dct_fallback_stays_selected() {
    timeout(Duration::from_secs(8), async {
        let (client, mut server) = duplex(4096);
        let (fallback_sent, fallback_ready) = tokio::sync::oneshot::channel();
        let peer = tokio::spawn(async move {
            perform_apple_handshake(&mut server).await;
            read_setup(&mut server).await;

            let mut request = [0; 10];
            assert!(!read_encodings(&mut server).await.contains(&1011));
            server.read_exact(&mut request).await.unwrap();
            fallback_sent.send(()).unwrap();
            let preset = read_encodings(&mut server).await;
            assert!(!preset.contains(&1011));
            assert!(preset.contains(&-28));
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request[0..2], [3, 0]);

            server.write_all(&raw_update()).await.unwrap();
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request[0..2], [3, 1]);
        });
        let session = connect_adaptive_dct_test(client).await;
        fallback_ready.await.unwrap();
        session.set_quality(4).await.unwrap();
        assert!(matches!(
            session.next_event().await,
            Some(Event::Frame { sequence: 1, .. })
        ));
        peer.await.unwrap();
    })
    .await
    .unwrap();
}

async fn connect_adaptive_dct_test(client: DuplexStream) -> Session {
    let mut config = SessionConfig::new("mock", 5900);
    config.apple_session = true;
    config.adaptive_dct = true;
    let session = Session::connect_stream(client, config).await.unwrap();
    assert!(matches!(
        session.next_event().await,
        Some(Event::Connected { .. })
    ));
    session
}

fn small_adaptive_dct_base() -> Vec<u8> {
    let mut base = adaptive_dct_update(&[0, 15, 25, 0, 0, 7, 0x50, 0, 0x10, 0, 0]);
    base[8..12].copy_from_slice(&[0, 2, 0, 2]);
    base
}

#[tokio::test]
async fn libvncserver_extended_desktop_size_uses_screen_bounds() {
    let (client, mut server) = duplex(64 * 1024);

    let task = tokio::spawn(async move {
        Session::connect_stream(client, SessionConfig::new("mock", 5900))
            .await
            .unwrap()
    });
    perform_handshake(&mut server).await;
    let _ = read_setup(&mut server).await;
    let session = task.await.unwrap();
    let connected = timeout(Duration::from_secs(1), session.next_event())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(connected, Event::Connected { .. }));

    // libvncserver (x11vnc/QEMU) leaves x/y zero and carries the size in the
    // rectangle's width/height plus the screen records.
    let mut update = vec![0, 0];
    update.extend_from_slice(&1u16.to_be_bytes());
    update.extend_from_slice(&0u16.to_be_bytes());
    update.extend_from_slice(&0u16.to_be_bytes());
    update.extend_from_slice(&WIDTH.to_be_bytes());
    update.extend_from_slice(&HEIGHT.to_be_bytes());
    update.extend_from_slice(&(-308i32).to_be_bytes());
    update.push(1);
    update.extend_from_slice(&[0, 0, 0]);
    update.extend_from_slice(&7u32.to_be_bytes());
    update.extend_from_slice(&0u16.to_be_bytes());
    update.extend_from_slice(&0u16.to_be_bytes());
    update.extend_from_slice(&WIDTH.to_be_bytes());
    update.extend_from_slice(&HEIGHT.to_be_bytes());
    update.extend_from_slice(&0u32.to_be_bytes());
    server.write_all(&update).await.unwrap();

    let event = timeout(Duration::from_secs(1), session.next_event())
        .await
        .unwrap()
        .unwrap();
    let Event::DesktopLayout {
        width,
        height,
        screens,
    } = event
    else {
        panic!("unexpected event: {event:?}");
    };
    assert_eq!((width, height), (WIDTH, HEIGHT));
    assert_eq!(screens.len(), 1);
    assert_eq!(screens[0].id, 7);
    assert_eq!((screens[0].width, screens[0].height), (WIDTH, HEIGHT));

    server.write_all(&raw_update()).await.unwrap();
    let frame = timeout(Duration::from_secs(1), session.next_event())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(frame, Event::Frame { .. }), "got {frame:?}");
}

fn adaptive_dct_update(payload: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0, 0, 0, 1, 0, 0, 0, 0, 0, 8, 0, 8];
    bytes.extend_from_slice(&1011i32.to_be_bytes());
    bytes.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

#[tokio::test]
async fn apple_on_demand_applies_refinements_without_requesting_another_frame() {
    const BASE: &[u8] = &[0, 15, 25, 0, 0, 7, 0x50, 0, 0x10, 0, 0];
    const REFINEMENT: &[u8] = &[1, 1, 1, 0x41, 0x84, 0, 0, 0];
    const SECOND_REFINEMENT: &[u8] = &[1, 2, 2, 0x41, 0xd4, 0xa0, 0, 0];
    const AREA: Rect = Rect {
        x: 0,
        y: 0,
        width: 8,
        height: 8,
    };

    timeout(Duration::from_secs(3), async {
        let (client, mut peer) = duplex(4096);
        let mut config = SessionConfig::new("mock", 5900);
        config.apple_session = true;
        config.local_cursor = true;
        config.adaptive_dct = true;
        config.apple_frame_updates = AppleFrameUpdateMode::OnDemand;
        config.frame_interval_ms = 16;
        let task = tokio::spawn(Session::connect_stream(client, config));
        let mut init = server_init();
        init[..2].copy_from_slice(&AREA.width.to_be_bytes());
        init[2..4].copy_from_slice(&AREA.height.to_be_bytes());
        apple_handshake_with_init(&mut peer, init).await;
        let encodings = read_setup(&mut peer).await;
        assert!(encodings.contains(&1011) && encodings.contains(&1104));
        let session = task.await.unwrap().unwrap();
        assert!(matches!(
            session.next_event().await,
            Some(Event::Connected { .. })
        ));

        peer.write_all(&adaptive_dct_update(BASE)).await.unwrap();
        assert!(matches!(
            session.next_event().await,
            Some(Event::Frame { sequence: 1, .. })
        ));
        let mut request = [0; 10];
        let full = [3, 0, 0, 0, 0, 0, 0, 8, 0, 8];
        peer.read_exact(&mut request).await.unwrap();
        assert_eq!(request, full);
        let mut subscription = [0; 16];
        peer.read_exact(&mut subscription).await.unwrap();
        assert_eq!(
            subscription,
            [9, 0, 0, 1, 0, 0x98, 0x96, 0x80, 0, 0, 0, 0, 0, 0, 0, 0]
        );
        let before = session.copy_region(AREA).unwrap();

        peer.write_all(&adaptive_dct_update(REFINEMENT))
            .await
            .unwrap();
        assert!(matches!(
            session.next_event().await,
            Some(Event::Frame { sequence: 2, .. })
        ));
        let refined = session.copy_region(AREA).unwrap();
        assert_ne!(refined, before);
        assert_eq!(&refined[..4], &[125, 129, 134, 255]);
        let mut unexpected = [0; 1];
        assert!(
            timeout(Duration::from_millis(35), peer.read_exact(&mut unexpected))
                .await
                .is_err()
        );

        // Cursor and refinement rectangles can arrive in the same update.
        let mut mixed = adaptive_dct_update(SECOND_REFINEMENT);
        mixed[3] = 2;
        mixed.extend_from_slice(&apple_cursor_update(1, 1, &[191; 20])[4..]);
        peer.write_all(&mixed).await.unwrap();
        assert!(matches!(session.next_event().await, Some(Event::Cursor(_))));
        assert!(matches!(
            session.next_event().await,
            Some(Event::Frame { sequence: 3, .. })
        ));
        assert_eq!(
            &session.copy_region(AREA).unwrap()[..4],
            &[126, 126, 126, 255]
        );
        assert!(
            timeout(Duration::from_millis(35), peer.read_exact(&mut unexpected))
                .await
                .is_err()
        );

        // Base updates and quantisation tables still advance the request flow.
        let incremental = [3, 1, 0, 0, 0, 0, 0, 8, 0, 8];
        peer.write_all(&adaptive_dct_update(BASE)).await.unwrap();
        assert!(matches!(
            session.next_event().await,
            Some(Event::Frame { sequence: 4, .. })
        ));
        peer.read_exact(&mut request).await.unwrap();
        assert_eq!(request, incremental);
        let mut tables = vec![0, 0, 0, 1];
        tables.extend(dct_table_rectangle());
        peer.write_all(&tables).await.unwrap();
        peer.read_exact(&mut request).await.unwrap();
        assert_eq!(request, incremental);

        // A refinement failure still renegotiates encodings and requests a full frame.
        peer.write_all(&adaptive_dct_update(&[1, 1, 1]))
            .await
            .unwrap();
        assert!(!read_encodings(&mut peer).await.contains(&1011));
        peer.read_exact(&mut request).await.unwrap();
        assert_eq!(request, full);
        peer.read_exact(&mut subscription).await.unwrap();
        assert_eq!(subscription[0], 9);
        session.set_quality(9).await.unwrap();
        assert!(!read_encodings(&mut peer).await.contains(&1011));
        peer.read_exact(&mut request).await.unwrap();
        assert_eq!(request, full);
        session.disconnect().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn apple_sparse_refinement_preserves_interleaved_standard_pixels() {
    timeout(Duration::from_secs(3), async {
        let (client, mut peer) = duplex(4096);
        let mut config = SessionConfig::new("mock", 5900);
        config.apple_session = true;
        config.adaptive_dct = true;
        let task = tokio::spawn(Session::connect_stream(client, config));
        let mut init = server_init();
        init[..2].copy_from_slice(&16u16.to_be_bytes());
        init[2..4].copy_from_slice(&8u16.to_be_bytes());
        apple_handshake_with_init(&mut peer, init).await;
        read_setup(&mut peer).await;
        let session = task.await.unwrap().unwrap();
        session.set_frame_diagnostics_enabled(true);
        assert!(matches!(
            session.next_event().await,
            Some(Event::Connected { .. })
        ));

        let mut raw = vec![0, 0, 0, 1, 0, 8, 0, 0, 0, 8, 0, 8];
        raw.extend_from_slice(&0i32.to_be_bytes());
        for _ in 0..64 {
            raw.extend_from_slice(&[40, 50, 60, 255]);
        }
        let base = adaptive_dct_update(&[0, 15, 25, 0, 0, 7, 0x50, 0, 0x10, 0, 0]);
        peer.write_all(&base).await.unwrap();
        assert!(matches!(
            session.next_event().await,
            Some(Event::Frame { sequence: 1, .. })
        ));

        peer.write_all(&raw).await.unwrap();
        assert!(matches!(
            session.next_event().await,
            Some(Event::Frame { sequence: 2, .. })
        ));

        assert_eq!(
            session.frame_diagnostics().unwrap().recent_pixel_encodings,
            ["Adaptive DCT", "Raw"]
        );

        let mut refinement = adaptive_dct_update(&[1, 1, 1, 0x41, 0x84, 0, 0, 0]);
        refinement[9] = 16;
        for sequence in 3..=4 {
            peer.write_all(&refinement).await.unwrap();
            assert_eq!(
                session.next_event().await,
                Some(Event::Frame {
                    sequence,
                    rects: vec![Rect {
                        x: 0,
                        y: 0,
                        width: 8,
                        height: 8
                    }],
                })
            );
            let all = session
                .copy_region(Rect {
                    x: 0,
                    y: 0,
                    width: 16,
                    height: 8,
                })
                .unwrap();
            assert_eq!(&all[..4], &[125, 129, 134, 255]);
            for row in all.as_chunks::<{ 16 * 4 }>().0 {
                assert!(
                    row[8 * 4..]
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .all(|pixel| *pixel == [40, 50, 60, 255])
                );
            }
        }
    })
    .await
    .unwrap();
}

async fn pause_fixture(config: SessionConfig) -> (Session, DuplexStream) {
    let (client, mut server) = duplex(4096);
    let apple = config.apple_session;
    let task = tokio::spawn(Session::connect_stream(client, config));
    if apple {
        perform_apple_handshake(&mut server).await;
    } else {
        perform_handshake(&mut server).await;
    }
    read_setup(&mut server).await;
    (task.await.unwrap().unwrap(), server)
}

async fn expect_wire(server: &mut DuplexStream, expected: &[u8]) {
    let mut data = vec![0; expected.len()];
    timeout(Duration::from_secs(1), server.read_exact(&mut data))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(data, expected);
}

// Exceed both the Apple pull retry and the ten-second subscription rearm.
async fn expect_no_pixels(session: &Session, server: &mut DuplexStream) {
    let sent = session.traffic().totals().1;
    assert!(
        timeout(Duration::from_secs(12), server.read_u8())
            .await
            .is_err()
    );
    assert_eq!(session.traffic().totals().1, sent);
}

#[tokio::test(start_paused = true)]
async fn paused_pull_drains_partial_replies_and_resumes_latest_viewport_once() {
    let (session, mut server) = pause_fixture(SessionConfig::new("mock", 5900)).await;
    let pixels = raw_update();
    server.write_all(&pixels[..18]).await.unwrap();
    tokio::task::yield_now().await;
    session.set_frame_updates_paused(true).await.unwrap();
    server.write_all(&pixels[18..]).await.unwrap();
    session
        .set_viewport(Some(Rect {
            x: 1,
            y: 0,
            width: 1,
            height: 2,
        }))
        .await
        .unwrap();
    session.request_refresh().await.unwrap();
    session.set_quality(5).await.unwrap();
    read_encodings(&mut server).await;
    expect_no_pixels(&session, &mut server).await;
    let sent = session.traffic().totals().1;
    session.set_frame_updates_paused(false).await.unwrap();
    session.set_frame_updates_paused(false).await.unwrap();
    expect_wire(&mut server, &[3, 0, 0, 1, 0, 0, 0, 1, 0, 2]).await;
    assert_eq!(session.traffic().totals().1 - sent, 10);
    server.write_all(&pixels).await.unwrap();
    expect_wire(&mut server, &[3, 1, 0, 1, 0, 0, 0, 1, 0, 2]).await;
}

#[tokio::test(start_paused = true)]
async fn paused_continuous_stops_push_and_ignores_early_or_late_stop_ack() {
    for early in [true, false] {
        let mut config = SessionConfig::new("mock", 5900);
        config.continuous_updates = true;
        let (session, mut server) = pause_fixture(config).await;
        server.write_all(&[150]).await.unwrap();
        server.write_all(&raw_update()).await.unwrap();
        let live = [150, 1, 0, 0, 0, 0, 0, 2, 0, 2];
        expect_wire(&mut server, &live).await;
        session.set_frame_updates_paused(true).await.unwrap();
        session.set_frame_updates_paused(true).await.unwrap();
        expect_wire(&mut server, &[150, 0, 0, 0, 0, 0, 0, 2, 0, 2]).await;
        assert!(!session.frame_updates_live().await);
        if early {
            server.write_all(&[150]).await.unwrap();
        }
        server.write_all(&raw_update()).await.unwrap();
        expect_no_pixels(&session, &mut server).await;
        session.set_frame_updates_paused(false).await.unwrap();
        expect_wire(&mut server, &[3, 0, 0, 0, 0, 0, 0, 2, 0, 2]).await;
        expect_wire(&mut server, &live).await;
        if !early {
            server.write_all(&[150]).await.unwrap();
        }
        server.write_all(&raw_update()).await.unwrap();
        expect_no_pixels(&session, &mut server).await;
        assert!(session.frame_updates_live().await);
    }
}

#[tokio::test(start_paused = true)]
async fn paused_negotiation_preserves_the_latest_delivery_policy() {
    let mut config = SessionConfig::new("mock", 5900);
    config.continuous_updates = true;
    let (session, mut server) = pause_fixture(config).await;
    session.set_frame_updates_paused(true).await.unwrap();
    server.write_all(&[150]).await.unwrap();
    server.write_all(&raw_update()).await.unwrap();
    expect_no_pixels(&session, &mut server).await;
    session.set_automatic_frame_updates().await.unwrap();
    expect_no_pixels(&session, &mut server).await;
    session.set_frame_updates_paused(false).await.unwrap();
    expect_wire(&mut server, &[3, 0, 0, 0, 0, 0, 0, 2, 0, 2]).await;
    assert!(matches!(
        session.next_event().await,
        Some(Event::Connected { .. })
    ));
    assert!(matches!(
        session.next_event().await,
        Some(Event::Frame { .. })
    ));
    assert_eq!(
        session.next_event().await,
        Some(Event::ContinuousUpdates { live: false })
    );
    server.write_all(&raw_update()).await.unwrap();
    expect_wire(&mut server, &[3, 1, 0, 0, 0, 0, 0, 2, 0, 2]).await;
}

#[tokio::test(start_paused = true)]
async fn paused_apple_suppresses_rearm_and_pull_retries_then_restores_policy() {
    let full = [3, 0, 0, 0, 0, 0, 0, 2, 0, 2];
    let push = [9, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 2];
    let cursor = [9, 0, 0, 1, 0, 0x98, 0x96, 0x80, 0, 0, 0, 0, 0, 0, 0, 0];
    for live in [true, false] {
        let mut config = SessionConfig::new("mock", 5900);
        config.apple_session = true;
        config.local_cursor = true;
        config.automatic_frame_updates = !live;
        let (session, mut server) = pause_fixture(config).await;
        server.write_all(&raw_update()).await.unwrap();
        expect_wire(&mut server, &full).await;
        expect_wire(&mut server, if live { &push } else { &cursor }).await;
        session.set_frame_updates_paused(true).await.unwrap();
        if live {
            expect_wire(&mut server, &cursor).await;
        }
        server.write_all(&raw_update()).await.unwrap();
        expect_no_pixels(&session, &mut server).await;
        session.set_frame_updates_paused(false).await.unwrap();
        expect_wire(&mut server, &full).await;
        expect_wire(&mut server, if live { &push } else { &cursor }).await;
        assert_eq!(session.frame_updates_live().await, live);
        if live {
            // Consume the queued frames so normal backpressure pacing does
            // not change the interval before the ten-second rearm.
            while let Ok(event) = timeout(Duration::from_millis(1), session.next_event()).await {
                assert!(event.is_some());
            }
            let mut rearm = [0; 16];
            timeout(Duration::from_secs(11), server.read_exact(&mut rearm))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(rearm, push);
        } else {
            expect_wire(&mut server, &[3, 1, 0, 0, 0, 0, 0, 2, 0, 2]).await;
        }
    }
}

#[tokio::test]
async fn apple_switches_frame_delivery_on_the_same_stream() {
    timeout(Duration::from_secs(3), async {
        let (client, mut server) = duplex(4096);
        let task = tokio::spawn(async move {
            let mut config = SessionConfig::new("mock", 5900);
            config.apple_session = true;
            config.local_cursor = true;
            config.apple_frame_updates = AppleFrameUpdateMode::OnDemand;
            Session::connect_stream(client, config).await.unwrap()
        });
        perform_apple_handshake(&mut server).await;
        read_setup(&mut server).await;
        let session = task.await.unwrap();
        let pixels = raw_update();
        let full = [3, 0, 0, 0, 0, 0, 0, 2, 0, 2];
        let push = [9, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 2];
        let cursor = [9, 0, 0, 1, 0, 0x98, 0x96, 0x80, 0, 0, 0, 0, 0, 0, 0, 0];
        let mut request = [0; 10];
        let mut auto = [0; 16];

        server.write_all(&pixels).await.unwrap();
        server.read_exact(&mut request).await.unwrap();
        assert_eq!(request, full);
        server.read_exact(&mut auto).await.unwrap();
        assert_eq!(auto, cursor);

        session
            .set_apple_frame_updates(AppleFrameUpdateMode::ServerDriven)
            .await
            .unwrap();
        server.read_exact(&mut auto).await.unwrap();
        assert_eq!(auto, push);
        server.read_exact(&mut request).await.unwrap();
        assert_eq!(request, full);
        server.write_all(&pixels).await.unwrap();
        assert!(
            timeout(Duration::from_millis(30), server.read_exact(&mut request))
                .await
                .is_err()
        );

        session
            .set_apple_frame_updates(AppleFrameUpdateMode::OnDemand)
            .await
            .unwrap();
        server.read_exact(&mut auto).await.unwrap();
        assert_eq!(auto, cursor);
        server.read_exact(&mut request).await.unwrap();
        assert_eq!(request, full);
        server.write_all(&pixels).await.unwrap();
        server.read_exact(&mut request).await.unwrap();
        assert_eq!(request, [3, 1, 0, 0, 0, 0, 0, 2, 0, 2]);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn apple_automatic_leaves_live_while_large_update_is_still_arriving() {
    const WIDTH: u16 = 640;
    const HEIGHT: u16 = 480;
    const CURSOR_ONLY: [u8; 16] = [9, 0, 0, 1, 0, 0x98, 0x96, 0x80, 0, 0, 0, 0, 0, 0, 0, 0];
    const LIVE: [u8; 16] = [9, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 2, 128, 1, 224];
    const FULL: [u8; 10] = [3, 0, 0, 0, 0, 0, 2, 128, 1, 224];

    timeout(Duration::from_secs(10), async {
        let (client, mut server) = duplex(256 * 1024);
        let peer = tokio::spawn(async move {
            let mut init = server_init();
            init[..2].copy_from_slice(&WIDTH.to_be_bytes());
            init[2..4].copy_from_slice(&HEIGHT.to_be_bytes());
            apple_handshake_with_init(&mut server, init).await;
            read_setup(&mut server).await;

            let mut small = raw_update();
            small[8..12].copy_from_slice(&[0, 32, 0, 32]);
            small.resize(16 + 32 * 32 * 4, 0x48);
            server.write_all(&small).await.unwrap();

            let mut request = [0; 10];
            let mut subscription = [0; 16];
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request, FULL);
            server.read_exact(&mut subscription).await.unwrap();
            assert_eq!(subscription, CURSOR_ONLY);

            // Supply enough clean pull updates for Auto to try live.
            loop {
                tokio::time::sleep(Duration::from_millis(80)).await;
                server.write_all(&small).await.unwrap();
                let kind = server.read_u8().await.unwrap();
                if kind == 9 {
                    subscription[0] = kind;
                    server.read_exact(&mut subscription[1..]).await.unwrap();
                    assert_eq!(subscription, LIVE);
                    server.read_exact(&mut request).await.unwrap();
                    assert_eq!(request, FULL);
                    break;
                }
                assert_eq!(kind, 3);
                server.read_exact(&mut request[1..]).await.unwrap();
                assert_eq!(request[1], 1);
            }

            // An idle subscription is not under transfer pressure.
            assert!(
                timeout(Duration::from_millis(1250), server.read_u8())
                    .await
                    .is_err()
            );

            let mut large = raw_update();
            large[8..10].copy_from_slice(&WIDTH.to_be_bytes());
            large[10..12].copy_from_slice(&HEIGHT.to_be_bytes());
            large.resize(16 + usize::from(WIDTH) * usize::from(HEIGHT) * 4, 0x80);

            let mut sent = 0;
            loop {
                let next = sent + 96 * 1024;
                assert!(next < large.len(), "the client waited for the full update");
                server.write_all(&large[sent..next]).await.unwrap();
                sent = next;
                if let Ok(kind) = timeout(Duration::from_millis(180), server.read_u8()).await {
                    assert_eq!(kind.unwrap(), 9);
                    subscription[0] = 9;
                    server.read_exact(&mut subscription[1..]).await.unwrap();
                    assert_eq!(subscription, CURSOR_ONLY);
                    break;
                }
            }
            assert!(
                timeout(Duration::from_millis(60), server.read_u8())
                    .await
                    .is_err()
            );

            // A downgrade keeps reading the in-flight frame in protocol order
            // and does not queue a second full image ahead of it.
            server.write_all(&large[sent..]).await.unwrap();
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request[0..2], [3, 1]);
        });

        let mut config = SessionConfig::new("mock", 5900);
        config.apple_session = true;
        config.local_cursor = true;
        config.automatic_frame_updates = true;
        let session = Session::connect_stream(client, config).await.unwrap();
        while let Some(event) = session.next_event().await {
            if let Event::Disconnected { .. } = event {
                break;
            }
        }
        peer.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn diagnostics_reports_recent_pixel_encodings_without_cursor_or_stale_data() {
    timeout(Duration::from_secs(3), async {
        let (client, mut server) = duplex(1024);
        let task = tokio::spawn(Session::connect_stream(
            client,
            SessionConfig::new("mock", 5900),
        ));
        perform_handshake(&mut server).await;
        read_setup(&mut server).await;
        let session = task.await.unwrap().unwrap();
        session.set_frame_diagnostics_enabled(true);
        assert!(
            session
                .frame_diagnostics()
                .unwrap()
                .recent_pixel_encodings
                .is_empty()
        );

        let mut mixed = raw_update();
        mixed[3] = 2;
        // CopyRect at (1,1), size 1 × 1, from (0,0).
        mixed.extend_from_slice(&[0, 1, 0, 1, 0, 1, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0]);
        server.write_all(&mixed).await.unwrap();
        while !matches!(
            session
                .next_event()
                .await
                .expect("session closed before mixed update"),
            Event::Frame { sequence: 1, .. }
        ) {}
        assert_eq!(
            session.frame_diagnostics().unwrap().recent_pixel_encodings,
            ["Raw", "CopyRect"]
        );

        // Pointer position is a pseudo-encoding and must not replace the pixel encodings.
        server
            .write_all(&[0, 0, 0, 1, 0, 1, 0, 1, 0, 0, 0, 0, 255, 255, 255, 24])
            .await
            .unwrap();
        while session.frame_diagnostics().unwrap().received_updates < 2 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            session.frame_diagnostics().unwrap().recent_pixel_encodings,
            ["Raw", "CopyRect"]
        );
        tokio::time::sleep(Duration::from_millis(1050)).await;
        assert!(
            session
                .frame_diagnostics()
                .unwrap()
                .recent_pixel_encodings
                .is_empty()
        );

        server.write_all(&raw_update()).await.unwrap();
        while !matches!(
            session
                .next_event()
                .await
                .expect("session closed before raw update"),
            Event::Frame { sequence: 2, .. }
        ) {}
        assert_eq!(
            session.frame_diagnostics().unwrap().recent_pixel_encodings,
            ["Raw"]
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn manual_continuous_updates_resume_after_sustained_backpressure() {
    timeout(Duration::from_secs(3), async {
        let (client, mut server) = duplex(64 * 1024);
        let task = tokio::spawn(async move {
            let mut config = SessionConfig::new("mock", 5900);
            config.continuous_updates = true;
            config.apple_frame_updates = AppleFrameUpdateMode::ServerDriven;
            Session::connect_stream(client, config).await.unwrap()
        });
        perform_handshake(&mut server).await;
        read_setup(&mut server).await;
        let session = task.await.unwrap();
        assert!(session.frame_diagnostics().is_none());
        server.write_all(&[150]).await.unwrap();
        server.write_all(&raw_update()).await.unwrap();
        let mut command = [0; 10];
        server.read_exact(&mut command).await.unwrap();
        assert_eq!(&command[..2], &[150, 1]);

        // Let display events pile up in the consumer queue.
        for _ in 0..12 {
            server.write_all(&raw_update()).await.unwrap();
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        server.read_exact(&mut command).await.unwrap();
        assert_eq!(&command[..2], &[150, 0]);

        // Keep consuming bytes in wire order. Re-enabling must follow the
        // acknowledgement so old compressed updates can finish decoding.
        server.write_all(&raw_update()).await.unwrap();
        assert!(
            timeout(Duration::from_millis(35), server.read_u8())
                .await
                .is_err()
        );
        session.set_frame_diagnostics_enabled(true);
        let draining = session.frame_diagnostics().unwrap();
        assert_eq!(draining.live_paused, Some(true));
        assert_eq!(draining.live_pause_count, 1);
        server.write_all(&[150]).await.unwrap();
        server.read_exact(&mut command).await.unwrap();
        assert_eq!(&command[..2], &[150, 1]);

        let mut modes = Vec::new();
        loop {
            match timeout(Duration::from_millis(35), session.next_event()).await {
                Ok(Some(Event::ContinuousUpdates { live })) => modes.push(live),
                Ok(Some(_)) => {}
                _ => break,
            }
        }
        assert_eq!(modes, [false, true]);
        let resumed = session.frame_diagnostics().unwrap();
        assert_eq!(resumed.live_paused, Some(false));
        assert_eq!(resumed.live_pause_count, 1);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn standard_continuous_updates_negotiates_fence_and_waits_for_stop() {
    timeout(Duration::from_secs(4), async {
        let (client, mut server) = duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            perform_handshake(&mut server).await;
            let encodings = read_setup(&mut server).await;
            assert!(encodings.contains(&-312));
            assert!(encodings.contains(&-313));

            let fence = [248, 0, 0, 0, 128, 0, 0, 3, 2, 0x12, 0x34];
            server.write_all(&fence).await.unwrap();
            let mut response = [0; 11];
            server.read_exact(&mut response).await.unwrap();
            assert_eq!(response, [248, 0, 0, 0, 0, 0, 0, 3, 2, 0x12, 0x34]);

            server.write_all(&[150]).await.unwrap();
            server.write_all(&raw_update()).await.unwrap();
            let mut request = [0; 10];
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(&request[..2], &[150, 1]);
            server.write_all(&raw_update()).await.unwrap();
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(&request[..2], &[150, 0]);
            assert!(
                timeout(Duration::from_millis(50), server.read_u8())
                    .await
                    .is_err()
            );
            server.write_all(&[150]).await.unwrap();
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(&request[..2], &[3, 1]);
        });
        let mut config = SessionConfig::new("mock", 5900);
        config.continuous_updates = true;
        let session = Session::connect_stream(client, config).await.unwrap();

        assert!(matches!(
            session.next_event().await,
            Some(Event::Connected { .. })
        ));
        assert_eq!(
            session.next_event().await,
            Some(Event::ContinuousUpdates { live: false })
        );
        assert!(matches!(
            session.next_event().await,
            Some(Event::Frame { sequence: 1, .. })
        ));
        assert_eq!(
            session.next_event().await,
            Some(Event::ContinuousUpdates { live: true })
        );
        assert!(matches!(
            session.next_event().await,
            Some(Event::Frame { sequence: 2, .. })
        ));
        session
            .set_frame_updates(AppleFrameUpdateMode::OnDemand)
            .await
            .unwrap();
        assert_eq!(
            session.next_event().await,
            Some(Event::ContinuousUpdates { live: false })
        );
        server_task.await.unwrap();
    })
    .await
    .unwrap();
}

async fn media_fixture_with_bits(
    bits: u64,
) -> (rfb_engine::apple_media::AppleMediaStartup, DuplexStream) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = SessionConfig::new("127.0.0.1", listener.local_addr().unwrap().port());
    config.apple_session = true;
    let (mut bridge, mut server) = duplex(4096);
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = tokio::io::copy_bidirectional(&mut socket, &mut bridge).await;
    });
    let (startup, ()) = tokio::join!(
        rfb_engine::apple_media::AppleMediaStartup::connect(config),
        async {
            apple_handshake_with_init(&mut server, apple_server_init(bits)).await;
            assert!(!read_setup(&mut server).await.contains(&1010));
        }
    );
    (startup.unwrap(), server)
}

async fn media_fixture() -> (rfb_engine::apple_media::AppleMediaStartup, DuplexStream) {
    media_fixture_with_bits(0x0c << 32).await
}

#[tokio::test]
async fn virtual_display_needs_both_advertised_commands() {
    use rfb_proto::apple_display::{DisplayMode, SingleSdrDisplay};
    let display = SingleSdrDisplay {
        modes: &[DisplayMode {
            width: 1920,
            height: 1080,
            hidpi: false,
        }],
        dynamic_resolution: false,
    };
    for flag in [0_u64, 4, 8] {
        let (startup, mut server) = media_fixture_with_bits(flag << 32).await;
        assert!(!startup.supports_virtual_display_media());
        assert!(startup.request_virtual_display(&display).await.is_err());
        assert!(
            timeout(Duration::from_millis(20), server.read_u8())
                .await
                .is_err()
        );
    }
}

fn video_fixture_offer() -> SingleVideoConfiguration<'static> {
    let offer = || MediaOffer {
        key_records: &[[0; 46]; 2],
        parameters: &[1],
    };
    SingleVideoConfiguration {
        flags: 4,
        session_id: [1; 16],
        audio: offer(),
        video: offer(),
    }
}

#[tokio::test]
async fn apple_startup_keeps_early_notice_and_binds_ports_before_offer() {
    timeout(Duration::from_secs(4), async {
        let (startup, mut server) = media_fixture().await;
        use rfb_proto::apple_display::{DisplayMode, SingleSdrDisplay};
        let display = SingleSdrDisplay {
            modes: &[DisplayMode {
                width: 1920,
                height: 1080,
                hidpi: false,
            }],
            dynamic_resolution: false,
        };
        startup.request_virtual_display(&display).await.unwrap();
        let mut configuration = [0; 196];
        server.read_exact(&mut configuration).await.unwrap();
        assert_eq!(&configuration[..8], &[29, 0, 0, 192, 0, 1, 0, 1]);
        assert_eq!(read_encodings(&mut server).await.first(), Some(&1010));
        assert_eq!(&configuration[168..176], &[0, 0, 7, 128, 0, 0, 4, 56]);
        let ports = [0; 2].map(|_| std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
        let [audio, video] = ports.each_ref().map(|socket| socket.local_addr().unwrap());
        let mut notice = [0; 36];
        notice[..4].copy_from_slice(&[0, 1, 0, 1]);
        notice[8..10].copy_from_slice(&audio.port().to_be_bytes());
        notice[14..16].copy_from_slice(&video.port().to_be_bytes());
        server
            .write_all(&apple_media_update(&notice))
            .await
            .unwrap();
        server.write_all(&raw_update()).await.unwrap();
        // Prove the reader has already processed the notice before starting media.
        assert!(matches!(
            startup.session.next_event().await,
            Some(Event::Connected { .. })
        ));
        assert!(matches!(
            startup.session.next_event().await,
            Some(Event::Frame { .. })
        ));
        let mut request = [0; 10];
        server.read_exact(&mut request).await.unwrap();
        drop(ports);
        let offer = video_fixture_offer();
        let (result, ()) = tokio::join!(startup.start(&offer, Duration::from_secs(2)), async {
            let mut packet = [0; 222];
            server.read_exact(&mut packet).await.unwrap();
            assert_eq!(packet.as_slice(), offer.encode().unwrap());
            for address in [audio, video] {
                assert!(std::net::UdpSocket::bind(address).is_err());
            }
            let mut answer = vec![0; 18];
            answer[..4].copy_from_slice(&[0, 2, 0, 2]);
            answer[11] = 2;
            answer.extend_from_slice(&[42, 43]);
            server
                .write_all(&apple_media_update(&answer))
                .await
                .unwrap();
        });
        let connection = result.unwrap();
        assert_eq!(connection.sockets.audio.local_addr().unwrap(), audio);
        assert_eq!(connection.sockets.video.peer_addr().unwrap(), video);
        assert_eq!(connection.answer.video, [42, 43]);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn apple_startup_drains_busy_rfb_queue_during_both_waits() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let (startup, mut server) = media_fixture().await;
    let bells = Arc::new(AtomicUsize::new(0));
    let seen = bells.clone();
    let startup = startup.with_event_handler(move |event| {
        if matches!(event, Event::Bell) {
            seen.fetch_add(1, Ordering::Relaxed);
        }
    });
    let sockets = [0; 2].map(|_| std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
    let [audio, video] = sockets.each_ref().map(|s| s.local_addr().unwrap().port());
    let mut notice = [0; 36];
    notice[..4].copy_from_slice(&[0, 1, 0, 1]);
    notice[8..10].copy_from_slice(&audio.to_be_bytes());
    notice[14..16].copy_from_slice(&video.to_be_bytes());
    drop(sockets);
    let offer = video_fixture_offer();
    timeout(Duration::from_secs(4), async {
        let (result, ()) = tokio::join!(startup.start(&offer, Duration::from_secs(2)), async {
            server.write_all(&[2; 80]).await.unwrap();
            server
                .write_all(&apple_media_update(&notice))
                .await
                .unwrap();
            let mut request = [0; 222];
            server.read_exact(&mut request).await.unwrap();
            assert!((48..=80).contains(&bells.load(Ordering::Relaxed)));
            server.write_all(&[2; 80]).await.unwrap();
            let mut answer = [0; 19];
            answer[..4].copy_from_slice(&[0, 2, 0, 2]);
            answer[11] = 1;
            server
                .write_all(&apple_media_update(&answer))
                .await
                .unwrap();
        });
        let connection = result.unwrap();
        // The media inbox has priority. The remaining events stay with the session.
        while bells.load(Ordering::Relaxed) < 160 {
            assert!(matches!(
                connection.session.next_event().await,
                Some(Event::Bell)
            ));
            bells.fetch_add(1, Ordering::Relaxed);
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn apple_media_reinitialization_during_negotiation() {
    use rfb_engine::apple_media::StartupError;
    let offer = video_fixture_offer();
    let mut answer = [0; 19];
    answer[..4].copy_from_slice(&[0, 2, 0, 2]);
    answer[11] = 1;
    answer[18] = 99;
    let mut rejection = [0; 16];
    rejection[..4].copy_from_slice(&[0, 3, 0, 1]);
    rejection[11] = 7;

    for (repeat, reply) in [
        (true, &answer[..]),
        (false, &answer[..]),
        (true, &rejection[..]),
        (true, &[][..]),
    ] {
        let (startup, mut server) = media_fixture().await;
        let ports = [0; 2].map(|_| std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
        let [audio, video] = ports.each_ref().map(|s| s.local_addr().unwrap().port());
        let mut notice = [0; 36];
        notice[..4].copy_from_slice(&[0, 1, 0, 1]);
        notice[8..10].copy_from_slice(&audio.to_be_bytes());
        notice[14..16].copy_from_slice(&video.to_be_bytes());
        drop(ports);

        // A second notice can queue while AVConference is creating offers.
        server
            .write_all(&apple_media_update(&notice))
            .await
            .unwrap();
        if !repeat {
            notice[15] ^= 1;
        }
        server
            .write_all(&apple_media_update(&notice))
            .await
            .unwrap();
        let ready = timeout(Duration::from_secs(2), startup.prepare())
            .await
            .unwrap()
            .unwrap();
        if !reply.is_empty() {
            server.write_all(&apple_media_update(reply)).await.unwrap();
        }
        let budget = Duration::from_millis(if reply.is_empty() { 100 } else { 2000 });
        let result = timeout(budget, ready.configure(&offer)).await;
        if !repeat {
            assert!(matches!(result, Ok(Err(StartupError::InvalidControl))));
        } else if reply.is_empty() {
            assert!(result.is_err());
        } else if reply == rejection {
            assert!(matches!(
                result,
                Ok(Err(StartupError::Rejected { error_type: 7, .. }))
            ));
        } else {
            let conn = result.unwrap().unwrap();
            assert_eq!(conn.answer.video, [99]);
            assert_eq!(conn.sockets.video.local_addr().unwrap().port(), video);
            conn.session.disconnect().await;
            let mut requests = Vec::new();
            timeout(Duration::from_secs(2), server.read_to_end(&mut requests))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(requests, offer.encode().unwrap());
        }
    }
}

#[tokio::test]
async fn apple_startup_reports_timeout_rejection_bad_order_and_eof() {
    use rfb_engine::apple_media::StartupError;
    use rfb_engine::session::SessionError;
    timeout(Duration::from_secs(5), async {
        let offer = video_fixture_offer();
        let budget = Duration::from_secs(2);
        let (startup, _idle) = media_fixture().await;
        assert!(matches!(
            startup.start(&offer, Duration::from_millis(15)).await,
            Err(StartupError::Timeout)
        ));
        let (startup, mut server) = media_fixture().await;
        let mut refusal = [0; 16];
        refusal[..4].copy_from_slice(&[0, 3, 0, 1]);
        refusal[11] = 7;
        refusal[12..].copy_from_slice(&(-42_i32).to_be_bytes());
        server
            .write_all(&apple_media_update(&refusal))
            .await
            .unwrap();
        assert!(matches!(
            startup.start(&offer, budget).await,
            Err(StartupError::Rejected {
                error_type: 7,
                subcode: -42,
                ..
            })
        ));
        let (startup, mut server) = media_fixture().await;
        server
            .write_all(&apple_media_update(&[0, 2, 0, 2, 0, 0]))
            .await
            .unwrap();
        assert!(matches!(
            startup.start(&offer, budget).await,
            Err(StartupError::InvalidControl)
        ));
        let (startup, server) = media_fixture().await;
        drop(server);
        assert!(matches!(
            startup.start(&offer, budget).await,
            Err(StartupError::Session(SessionError::Closed))
        ));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn apple_on_demand_drains_a_burst_before_one_more_pull() {
    timeout(Duration::from_secs(3), async {
        let (client, mut peer) = duplex(4096);
        let mut config = SessionConfig::new("mock", 5900);
        config.apple_session = true;
        config.local_cursor = true;
        config.adaptive_dct = true;
        config.apple_frame_updates = AppleFrameUpdateMode::OnDemand;
        config.frame_interval_ms = 16;
        let task = tokio::spawn(Session::connect_stream(client, config));
        let mut init = server_init();
        init[..4].copy_from_slice(&[0,8,0,8]);
        apple_handshake_with_init(&mut peer, init).await;
        read_setup(&mut peer).await;
        let session = task.await.unwrap().unwrap();
        assert!(matches!(session.next_event().await, Some(Event::Connected{..})));
        let pixels = adaptive_dct_update(&[0,15,25,0,0,7,0x50,0,0x10,0,0]);
        peer.write_all(&pixels).await.unwrap();
        peer.read_exact(&mut [0;26]).await.unwrap();
        let mut burst = pixels.repeat(12);
        burst.extend_from_slice(&adaptive_dct_update(&[1,1,1,0x41,0x84,0,0,0]));
        peer.write_all(&burst).await.unwrap();
        for expected in 1..=14 {
            assert!(matches!(session.next_event().await, Some(Event::Frame{sequence,..}) if sequence == expected));
        }
        let mut request = [0;10];
        timeout(Duration::from_millis(100), peer.read_exact(&mut request)).await.unwrap().unwrap();
        assert_eq!(request,[3,1,0,0,0,0,0,8,0,8]);
        assert!(timeout(Duration::from_millis(70), peer.read_u8()).await.is_err());
    }).await.unwrap();
}

#[tokio::test]
async fn apple_live_drains_and_resumes_only_the_latest_viewport() {
    timeout(Duration::from_secs(4), async {
        let (client, mut peer) = duplex(4096);
        let mut config = SessionConfig::new("mock", 5900);
        config.apple_session = true;
        config.local_cursor = true;
        config.adaptive_dct = true;
        config.apple_frame_updates = AppleFrameUpdateMode::ServerDriven;
        let task = tokio::spawn(Session::connect_stream(client, config));
        let mut init = server_init();
        init[..4].copy_from_slice(&[0,16,0,8]);
        apple_handshake_with_init(&mut peer, init).await;
        read_setup(&mut peer).await;
        let session = task.await.unwrap().unwrap();
        assert!(matches!(session.next_event().await,Some(Event::Connected{..})));
        assert!(session.frame_diagnostics().is_none());
        let pixels=adaptive_dct_update(&[0,15,25,0,0,7,0x50,0,0x10,0,0]);
        peer.write_all(&pixels.repeat(7)).await.unwrap();
        let mut auto=[0;16];
        let mut request=[0;10];
        peer.read_exact(&mut request).await.unwrap();
        peer.read_exact(&mut auto).await.unwrap();
        assert_eq!(auto,[9,0,0,1,0,0,0,0,0,0,0,0,0,16,0,8]);
        let cursor=[9,0,0,1,0,0x98,0x96,0x80,0,0,0,0,0,0,0,0];
        // Event pressure first paces the live viewport without a pixel request.
        peer.read_exact(&mut auto).await.unwrap();
        assert_eq!(auto,[9,0,0,1,0,0,0x82,0x35,0,0,0,0,0,16,0,8]);
        peer.read_exact(&mut auto).await.unwrap();
        assert_eq!(auto,cursor);
        session.set_frame_diagnostics_enabled(true);
        assert_eq!(session.frame_diagnostics().unwrap().live_paused,Some(true));
        session.set_viewport(Some(Rect{x:8,y:0,width:8,height:8})).await.unwrap();
        peer.read_exact(&mut request).await.unwrap();
        assert_eq!(request,[3,0,0,8,0,0,0,8,0,8]);
        peer.read_exact(&mut auto).await.unwrap();
        assert_eq!(auto,cursor);
        for expected in 1..=7 {
            assert!(matches!(session.next_event().await, Some(Event::Frame{sequence,..}) if sequence == expected));
        }
        peer.read_exact(&mut auto).await.unwrap();
        assert_eq!(auto,[9,0,0,1,0,0,0xc3,0x50,0,8,0,0,0,8,0,8]);
        peer.read_exact(&mut request).await.unwrap();
        assert_eq!(request,[3,1,0,8,0,0,0,8,0,8]);
        let stats=session.frame_diagnostics().unwrap();
        assert_eq!(stats.live_paused,Some(false));
        assert_eq!(stats.live_pause_count,1);
        session.request_refresh().await.unwrap();
        peer.read_exact(&mut request).await.unwrap();
        assert_eq!(request,[3,0,0,8,0,0,0,8,0,8]);
    }).await.unwrap();
}

async fn write_extended(server: &mut DuplexStream, flags: u32, data: &[u8]) {
    server.write_all(&[3, 0, 0, 0]).await.unwrap();
    server.write_i32(-((4 + data.len()) as i32)).await.unwrap();
    server.write_u32(flags).await.unwrap();
    server.write_all(data).await.unwrap();
}

async fn read_extended(server: &mut DuplexStream, expected_flags: u32) -> Vec<u8> {
    timeout(Duration::from_secs(2), async {
        assert_eq!(server.read_u32().await.unwrap(), 6 << 24);
        let len = server.read_i32().await.unwrap();
        assert!((-1048576..=-4).contains(&len));
        assert_eq!(server.read_u32().await.unwrap(), expected_flags);
        let mut data = vec![0; (-len - 4) as usize];
        server.read_exact(&mut data).await.unwrap();
        data
    })
    .await
    .expect("clipboard response")
}

#[tokio::test]
async fn extended_clipboard_qemu_notify_request_and_privacy() {
    let (client, mut server) = duplex(64 * 1024);
    let task = tokio::spawn(async move {
        Session::connect_stream(client, SessionConfig::new("mock", 5900))
            .await
            .unwrap()
    });
    perform_handshake(&mut server).await;
    assert!(
        read_setup(&mut server)
            .await
            .contains(&(0xc0a1_e5ceu32 as i32))
    );
    let session = task.await.unwrap();
    assert!(matches!(
        session.next_event().await.unwrap(),
        Event::Connected { .. }
    ));
    const CAPS: u32 = 0x1b00_0001; // QEMU: zero unsolicited bytes, no PEEK.
    const REQUEST: u32 = 0x0200_0001;
    const NOTIFY: u32 = 0x0800_0001;
    const PROVIDE: u32 = 0x1000_0001;
    write_extended(&mut server, CAPS, &[0; 4]).await;
    assert_eq!(read_extended(&mut server, 0x1f00_0001).await, [0; 4]);
    assert!(!session.request_clipboard().await.unwrap());
    session.set_clipboard_sharing(true).await.unwrap();
    session
        .send_clipboard("汉字🙂\r\nCafé", true)
        .await
        .unwrap();
    assert!(read_extended(&mut server, NOTIFY).await.is_empty());
    // A repeated capability handshake must not lose an in-flight offer.
    write_extended(&mut server, CAPS, &[0; 4]).await;
    read_extended(&mut server, 0x1f00_0001).await;
    write_extended(&mut server, REQUEST, &[]).await;
    let compressed = read_extended(&mut server, PROVIDE).await;
    write_extended(&mut server, NOTIFY, &[]).await;
    read_extended(&mut server, REQUEST).await;
    write_extended(&mut server, PROVIDE, &compressed).await;
    assert_eq!(
        timeout(Duration::from_secs(2), session.next_event())
            .await
            .unwrap()
            .unwrap(),
        Event::Clipboard {
            text: "汉字🙂\nCafé".into()
        }
    );
    session.send_clipboard("汉字🙂\nCafé", true).await.unwrap();
    // Disable before the peer asks. No reflected update, stale offer or
    // spontaneous OS pasteboard read may be sent in response to REQUEST.
    session.send_clipboard("revoked", true).await.unwrap();
    read_extended(&mut server, NOTIFY).await;
    session.set_clipboard_sharing(false).await.unwrap();
    write_extended(&mut server, REQUEST, &[]).await;
    write_extended(&mut server, NOTIFY, &[]).await;
    write_extended(&mut server, CAPS, &[0; 4]).await;
    read_extended(&mut server, 0x1f00_0001).await;
    assert!(session.request_clipboard().await.unwrap());
    read_extended(&mut server, REQUEST).await;
    session.send_clipboard("manual", false).await.unwrap();
    read_extended(&mut server, NOTIFY).await;
    write_extended(&mut server, REQUEST, &[]).await;
    assert_ne!(read_extended(&mut server, PROVIDE).await, compressed);
}

#[tokio::test]
async fn extended_clipboard_peek_and_direct_provide() {
    let (client, mut server) = duplex(65536);
    let task = tokio::spawn(async move {
        Session::connect_stream(client, SessionConfig::new("mock", 5900))
            .await
            .unwrap()
    });
    perform_handshake(&mut server).await;
    read_setup(&mut server).await;
    let session = task.await.unwrap();
    session.next_event().await.unwrap();
    write_extended(&mut server, 0x1f00_0001, &64u32.to_be_bytes()).await;
    read_extended(&mut server, 0x1f00_0001).await;
    assert!(session.request_clipboard().await.unwrap());
    read_extended(&mut server, 0x0400_0000).await;
    write_extended(&mut server, 0x0800_0001, &[]).await;
    read_extended(&mut server, 0x0200_0001).await;
    session.send_clipboard("直接发送", false).await.unwrap();
    assert!(!read_extended(&mut server, 0x1000_0001).await.is_empty());
    write_extended(&mut server, 0x0400_0000, &[]).await;
    read_extended(&mut server, 0x0800_0001).await;
    // Malformed compressed data cannot poison the next standard message.
    write_extended(&mut server, 0x1000_0001, &[1, 2, 3]).await;
    server.write_all(&[2]).await.unwrap();
    assert_eq!(
        timeout(Duration::from_secs(2), session.next_event())
            .await
            .unwrap()
            .unwrap(),
        Event::Bell
    );
}

#[cfg(feature = "portable-media")]
#[tokio::test]
async fn sdr_session_validates_layout_and_starts_fresh_feedback() {
    use rfb_engine::apple_media::StartupError;
    use rfb_engine::apple_media::sdr::Layout;
    fn description(data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        z.write_all(data).unwrap();
        let mut dict = plist::Dictionary::new();
        dict.insert(
            "avcMediaStreamNegotiatorMediaBlob".into(),
            plist::Value::Data(z.finish().unwrap()),
        );
        let mut out = Vec::new();
        plist::Value::Dictionary(dict)
            .to_writer_binary(&mut out)
            .unwrap();
        out
    }
    let mut last_id = None;
    for (layout, strips, accepted) in [
        (Layout::Single, 1, true),
        (Layout::FourStrips, 4, true),
        (Layout::FourStrips, 1, false),
    ] {
        let (startup, mut server) = media_fixture().await;
        let ports = [0; 2].map(|_| std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
        let [a, v] = ports.each_ref().map(|s| s.local_addr().unwrap().port());
        let mut notice = [0; 36];
        notice[..4].copy_from_slice(&[0, 1, 0, 1]);
        notice[8..10].copy_from_slice(&a.to_be_bytes());
        notice[14..16].copy_from_slice(&v.to_be_bytes());
        drop(ports);
        let (result, id) = timeout(Duration::from_secs(4), async {
            tokio::join!(
                async {
                    let ready = startup.prepare().await.unwrap();
                    ready.negotiate_sdr(layout).await
                },
                async {
                    server
                        .write_all(&apple_media_update(&notice))
                        .await
                        .unwrap();
                    let mut prefix = [0; 4];
                    server.read_exact(&mut prefix).await.unwrap();
                    let size = u16::from_be_bytes([prefix[2], prefix[3]]);
                    let mut offer = vec![0; usize::from(size)];
                    server.read_exact(&mut offer).await.unwrap();
                    assert!(size > 216);
                    let id: [u8; 16] = offer[16..32].try_into().unwrap();
                    assert_eq!(id[6] >> 4, 4);
                    let audio = description(&[26, 2, 8, 99]);
                    let video = description(&[42, 10, 8, 7, 48, strips, 26, 4, 8, 100, 32, 14]);
                    let mut answer = vec![0; 18];
                    answer[..4].copy_from_slice(&[0, 2, 0, 2]);
                    answer[8..10].copy_from_slice(&(audio.len() as u16).to_be_bytes());
                    answer[10..12].copy_from_slice(&(video.len() as u16).to_be_bytes());
                    answer.extend(audio);
                    answer.extend(video);
                    server
                        .write_all(&apple_media_update(&answer))
                        .await
                        .unwrap();
                    id
                }
            )
        })
        .await
        .unwrap();
        assert_ne!(last_id.replace(id), Some(id));
        if accepted {
            let mut sdr = result.unwrap();
            assert_eq!(sdr.video.layout, layout);
            assert_eq!(sdr.video.remote_ssrc, 7);
            let pli = sdr.feedback.picture_loss().unwrap();
            assert_eq!(&pli[..4], &[0x81, 206, 0, 2]);
            assert_eq!(&pli[4..8], &sdr.video.local_ssrc.to_be_bytes());
            assert_ne!(pli, sdr.feedback.picture_loss().unwrap());
        } else {
            assert!(matches!(result, Err(StartupError::InvalidControl)));
        }
    }
}
