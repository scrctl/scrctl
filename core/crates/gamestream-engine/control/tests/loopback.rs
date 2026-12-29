use std::net::UdpSocket;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use aes_gcm::{AeadInOut, Aes128Gcm, KeyInit};
use gamestream_control::{ControlChannel, ControlError, ControlEvent, GamepadState};
use rusty_enet::{EventNoRef, Host, HostSettings, Packet, PacketKind, PeerID};

const TOKEN: u32 = 0xf012_34ab;
const LIMIT: Duration = Duration::from_secs(3);
const KEY: [u8; 16] = [
    0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff,
];

fn next(host: &mut Host<UdpSocket>) -> EventNoRef {
    let start = Instant::now();
    loop {
        assert!(start.elapsed() < LIMIT, "ENet client stopped responding");
        if let Some(event) = host.service().unwrap() {
            return event.no_ref();
        }
        thread::sleep(Duration::from_millis(1));
    }
}

fn connect(
    channels: usize,
    run: impl FnOnce(&mut Host<UdpSocket>, PeerID) + Send + 'static,
) -> (ControlChannel, thread::JoinHandle<()>) {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let remote = socket.local_addr().unwrap();
    let server = thread::spawn(move || {
        let settings = HostSettings {
            peer_limit: 1,
            channel_limit: channels,
            ..Default::default()
        };
        let mut host = Host::new(socket, settings).unwrap();
        let EventNoRef::Connect { peer, data } = next(&mut host) else {
            panic!("missing ENet CONNECT");
        };
        assert_eq!(data, TOKEN);
        assert_eq!(host.peer(peer).channel_count(), channels);
        run(&mut host, peer);
    });
    (
        ControlChannel::connect(remote, TOKEN, &KEY, LIMIT).unwrap(),
        server,
    )
}

// Decode from a peer's perspective without sharing the client's codec.
fn receive(host: &mut Host<UdpSocket>, seq: u32) -> (u8, String) {
    let EventNoRef::Receive {
        packet, channel_id, ..
    } = next(host)
    else {
        panic!("missing control frame {seq}");
    };
    assert_eq!(packet.kind(), PacketKind::Reliable);
    let bytes = packet.data();
    assert_eq!(&bytes[..2], &[1, 0]);
    assert_eq!(&bytes[2..4], &((bytes.len() - 4) as u16).to_le_bytes());
    assert_eq!(&bytes[4..8], &seq.to_le_bytes());
    let mut iv = [0u8; 12];
    iv[..4].copy_from_slice(&seq.to_le_bytes());
    iv[10..].copy_from_slice(b"CC");
    let mut message = bytes[24..].to_vec();
    Aes128Gcm::new(&KEY.into())
        .decrypt_inout_detached(
            &iv.into(),
            &[],
            message.as_mut_slice().into(),
            bytes[8..24].try_into().unwrap(),
        )
        .unwrap();
    (channel_id, hex::encode(message))
}

fn end(channel: &mut ControlChannel) -> ControlEvent {
    let start = Instant::now();
    loop {
        assert!(start.elapsed() < LIMIT, "no control termination");
        if let Some(event) = channel.poll().unwrap() {
            return event;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn encrypted_session_transports_ordered_inputs_pings_and_host_termination() {
    let (mut channel, server) = connect(48, |host, peer| {
        let frames = [
            (0, "020302000000"),
            (0, "0703010000"),
            (0, "000208000400000000000000"),
            (1, "020302000000"),
            (3, "060212000000000e05000000077f01f40000077f0437"),
            (3, "06020c000000000807000000ff8501ec"),
            (3, "06020900000000050800000003"),
            (3, "06020900000000050900000003"),
            (3, "06020e000000000a0a000000ff88ff880000"),
            (3, "06020a000000000601000055003c"),
            (2, "06020e000000000a0300000000a200120000"),
            (2, "06020e000000000a0400000000a200100000"),
            (
                2,
                "06022700000000231700000031323334353637383930313233343536373839303132333435363738393031",
            ),
            (2, "060211000000000d17000000e4b8adf09f9982090a"),
            (0, "000208000400000000000000"),
            (0, "000208000400000000000000"),
        ];
        for (seq, (channel, expected)) in frames.into_iter().enumerate() {
            let (actual, cleartext) = receive(host, seq as u32);
            assert_eq!(
                (actual, cleartext.as_str()),
                (channel, expected),
                "frame {seq}"
            );
        }
        // Authenticated HDR notification followed by a termination, both
        // generated independently with Node crypto and the test RI key.
        for encoded in [
            "0100190002000000705e7823e82ab08b9092839fd6c374b3703eed2ec7",
            "01001c00efcdab89c6f27546374ef64541e8061ba137784afe3bc3e7835aaba0",
        ] {
            let packet = Packet::reliable(hex::decode(encoded).unwrap());
            host.peer_mut(peer).send(0, &packet).unwrap();
        }
        assert!(matches!(next(host), EventNoRef::Disconnect { .. }));
    });
    channel.request_idr().unwrap();
    assert!(channel.mouse_absolute(0, 1, 0, 1).is_err());
    assert!(channel.mouse_button(6, true).is_err());
    assert!(channel.key(256, true, 0).is_err());
    assert!(channel.text("hello\0world").is_err());
    channel.mouse_absolute(1920, 500, 1920, 1080).unwrap();
    channel.mouse_relative(-123, 492).unwrap();
    channel.mouse_button(3, true).unwrap();
    channel.mouse_button(3, false).unwrap();
    channel.scroll(-120, 60).unwrap();
    channel.key(0xa2, true, 0x12).unwrap();
    channel.key(0xa2, false, 0x10).unwrap();
    channel
        .text("1234567890123456789012345678901中🙂\t\n")
        .unwrap();
    assert_eq!(
        end(&mut channel),
        ControlEvent::Terminated {
            reason: 0x1234_5678
        }
    );
    assert!(matches!(channel.request_idr(), Err(ControlError::Closed)));
    server.join().unwrap();
}

#[test]
fn gamepads_announce_independently_and_disconnect_with_neutral_reports() {
    let (mut channel, server) = connect(48, |host, _| {
        for seq in 0..3 {
            receive(host, seq);
        }
        // Compare the entire decrypted control + input record including the
        // two length fields, which use opposite byte orders.
        let frames = [
            (16, "060210000000000c0400005500010100fff70000"),
            (
                16,
                "060222000000001e0c0000001a000000090014000000000000000000000000009c0000005500",
            ),
            (19, "060210000000000c0400005503010100fff70000"),
            (
                19,
                "060222000000001e0c0000001a000300090014000000000000000000000000009c0000005500",
            ),
            (
                16,
                "060222000000001e0c0000001a00000009001400018201feffff29090080ff7f9c0000005500",
            ),
            (
                19,
                "060222000000001e0c0000001a000300010014000000000000000000000000009c0000005500",
            ),
            (19, "060210000000000c0400005503010100fff70000"),
            (
                19,
                "060222000000001e0c0000001a000300090014000000000000000000000000009c0000005500",
            ),
            (
                16,
                "060222000000001e0c0000001a000000080014000000000000000000000000009c0000005500",
            ),
            (
                19,
                "060222000000001e0c0000001a000300000014000000000000000000000000009c0000005500",
            ),
        ];
        for (seq, expected) in frames.into_iter().enumerate() {
            let (id, hex) = receive(host, 3 + seq as u32);
            assert_eq!((id, hex.as_str()), expected, "gamepad frame {seq}");
        }
        assert!(matches!(next(host), EventNoRef::Disconnect { .. }));
    });
    let neutral = GamepadState::default();
    let pressed = GamepadState {
        buttons: 0x8201,
        left_trigger: 1,
        right_trigger: 254,
        left_x: -1,
        left_y: 2345,
        right_x: i16::MIN,
        right_y: i16::MAX,
    };
    for (slot, mask) in [(4, 0), (u8::MAX, 1), (0, 0x10), (1, u16::MAX)] {
        assert!(matches!(
            channel.gamepad(slot, mask, neutral),
            Err(ControlError::InvalidInput(_))
        ));
    }
    channel.gamepad(0, 9, neutral).unwrap();
    channel.gamepad(3, 9, neutral).unwrap();
    channel.gamepad(0, 9, pressed).unwrap();
    channel.gamepad(3, 1, pressed).unwrap();
    channel.gamepad(3, 9, neutral).unwrap();
    channel.gamepad(0, 8, neutral).unwrap();
    channel.gamepad(3, 0, neutral).unwrap();
    channel.close();
    assert!(matches!(
        channel.gamepad(1, 2, neutral),
        Err(ControlError::Closed)
    ));
    server.join().unwrap();
}

#[test]
fn lost_key_down_is_retransmitted_before_key_up() {
    let (ready, wait) = mpsc::channel();
    let (mut channel, server) = connect(1, move |host, peer| {
        for seq in 0..3 {
            receive(host, seq);
        }
        host.flush();
        ready.send(()).unwrap();
        // Consume the first key-down datagram before the peer sees it.
        // ENet must recover it before delivering the subsequent key-up.
        let start = Instant::now();
        let mut buffer = [0; rusty_enet::MTU_MAX];
        loop {
            assert!(start.elapsed() < LIMIT);
            match host.socket().recv_from(&mut buffer) {
                Ok((n, _)) => {
                    assert!(
                        buffer[..n]
                            .windows(8)
                            .any(|w| w == [1, 0, 38, 0, 3, 0, 0, 0])
                    );
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::yield_now(),
                Err(e) => panic!("{e}"),
            }
        }
        assert_eq!(receive(host, 3).1, "06020e000000000a03000000004100000000");
        assert_eq!(receive(host, 4).1, "06020e000000000a04000000004100000000");
        host.peer_mut(peer).disconnect_now(7);
    });
    wait.recv_timeout(LIMIT).unwrap();
    channel.key(0x41, true, 0).unwrap();
    channel.key(0x41, false, 0).unwrap();
    assert_eq!(end(&mut channel), ControlEvent::Disconnected { data: 7 });
    server.join().unwrap();
}

#[test]
fn single_channel_peer_receives_pending_input_before_client_closes() {
    let (mut channel, server) = connect(1, |host, _| {
        for seq in 0..3 {
            assert_eq!(receive(host, seq).0, 0);
        }
        let (id, input) = receive(host, 3);
        assert_eq!(id, 0);
        assert_eq!(input, "06020900000000050800000001");
        assert!(matches!(next(host), EventNoRef::Disconnect { .. }));
    });
    channel.mouse_button(1, true).unwrap();
    channel.close();
    channel.close();
    assert!(matches!(channel.poll(), Err(ControlError::Closed)));
    server.join().unwrap();
}

#[test]
fn enet_disconnect_is_distinct_from_authenticated_termination() {
    let (mut channel, server) = connect(48, |host, peer| {
        for seq in 0..3 {
            receive(host, seq);
        }
        host.peer_mut(peer).disconnect_now(42);
    });
    assert_eq!(end(&mut channel), ControlEvent::Disconnected { data: 42 });
    server.join().unwrap();
}

#[test]
fn handshake_has_a_deadline_even_when_udp_is_silent() {
    let sink = UdpSocket::bind("127.0.0.1:0").unwrap();
    let result = ControlChannel::connect(
        sink.local_addr().unwrap(),
        TOKEN,
        &KEY,
        Duration::from_millis(30),
    );
    assert!(matches!(result, Err(ControlError::Timeout)));
}
