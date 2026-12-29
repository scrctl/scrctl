use aes_gcm::{AeadInOut, Aes128Gcm, KeyInit};
use gamestream_rtsp::{Codec, Config, Error, Session, negotiate};
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    thread,
    time::{Duration, Instant},
};

const TEST_KEY: &[u8; 16] = b"rtsp-test-key-01";

fn config(peer: SocketAddr, codec: Codec) -> Config<'static> {
    Config {
        peer,
        encrypted: true,
        key: TEST_KEY,
        width: 1600,
        height: 900,
        fps: 60,
        bitrate_kbps: 12000,
        codec,
        timeout: Duration::from_secs(5),
    }
}

fn read_request(socket: &mut TcpStream, seq: u8) -> String {
    let mut header = [0; 24];
    socket.read_exact(&mut header).unwrap();
    assert_eq!(&header[..2], &[0x80, 0]);
    assert_eq!(&header[4..8], &[0, 0, 0, seq]);
    let size = u16::from_be_bytes([header[2], header[3]]) as usize;
    assert!(size + header.len() < 2048);
    let mut body = vec![0; size];
    socket.read_exact(&mut body).unwrap();
    let tag: [u8; 16] = header[8..].try_into().unwrap();
    let iv = [seq, 0, 0, 0, 0, 0, 0, 0, 0, 0, b'C', b'R'];
    Aes128Gcm::new(TEST_KEY.into())
        .decrypt_inout_detached(&iv.into(), &[], body.as_mut_slice().into(), &tag.into())
        .unwrap();
    String::from_utf8(body).unwrap()
}

fn seal(seq: u8, response: String) -> Vec<u8> {
    let iv = [seq, 0, 0, 0, 0, 0, 0, 0, 0, 0, b'H', b'R'];
    let mut data = response.into_bytes();
    let tag = Aes128Gcm::new(TEST_KEY.into())
        .encrypt_inout_detached(&iv.into(), &[], data.as_mut_slice().into())
        .unwrap();
    let mut frame = vec![0x80, 0];
    frame.extend_from_slice(&(data.len() as u16).to_be_bytes());
    frame.extend_from_slice(&[0, 0, 0, seq]);
    frame.extend_from_slice(&tag);
    frame.extend_from_slice(&data);
    frame
}

fn simulate(
    codec: Codec,
    steps: u8,
    answer: impl Fn(u8, &str, SocketAddr) -> Vec<u8> + Send,
) -> Result<Session, Error> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let peer = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    thread::scope(|scope| {
        scope.spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            for seq in 1..=steps {
                let mut socket = loop {
                    match listener.accept() {
                        Ok((socket, _)) => break socket,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "missing exchange {seq}");
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(e) => panic!("accept failed: {e}"),
                    }
                };
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let text = read_request(&mut socket, seq);
                let bytes = answer(seq, &text, peer);
                for chunk in bytes.chunks(7) {
                    socket.write_all(chunk).unwrap();
                }
            }
        });
        negotiate(&config(peer, codec))
    })
}

fn successful_session(codec: Codec, supported: u8, required: u8) {
    let result = simulate(codec, 7, |seq, request, peer| {
        let target = match seq {
            1 => format!("OPTIONS rtspenc://{peer}"),
            2 => format!("DESCRIBE rtspenc://{peer}"),
            3 => "SETUP streamid=audio/0/0".into(),
            4 => "SETUP streamid=video/0/0".into(),
            5 => "SETUP streamid=control/13/0".into(),
            6 => "ANNOUNCE streamid=control/13/0".into(),
            7 => "PLAY /".into(),
            _ => unreachable!(),
        };
        let (head, body) = request.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with(&format!("{target} RTSP/1.0\r\nCSeq: {seq}\r\n")));
        assert!(head.contains("Host: 127.0.0.1"));
        assert_eq!(head.contains("Session: "), seq >= 4);
        if seq >= 4 {
            assert!(head.lines().any(|line| line == "Session: X-17"));
        }
        if seq == 6 {
            let format = u8::from(codec == Codec::Hevc);
            assert!(head.contains(&format!("Content-length: {}", body.len())));
            for field in [
                "a=x-nv-general.useReliableUdp:13",
                "a=x-ml-general.featureFlags:2",
                &format!("a=x-ss-general.encryptionEnabled:{supported}"),
                &format!("a=x-nv-vqos[0].bitStreamFormat:{format}"),
                "a=x-nv-video[0].dynamicRangeMode:0",
                "a=x-nv-video[0].clientViewportWd:1600",
                "a=x-nv-video[0].clientViewportHt:900",
                "a=x-nv-video[0].maxFPS:60",
                "a=x-nv-vqos[0].bw.maximumBitrateKbps:12000",
                "a=x-nv-video[0].packetSize:1024",
                "a=x-nv-audio.surround.numChannels:2",
                "a=x-nv-audio.surround.channelMask:3",
                "a=x-nv-aqos.packetDuration:5",
                "m=audio 51749 RTP/AVP 97",
                "m=video 51703 RTP/AVP 96",
            ] {
                assert!(body.lines().any(|line| line == field), "{field}");
            }
        } else {
            assert!(body.is_empty());
        }

        let mut reply = format!("RTSP/1.0 200 OK\r\nCSeq: {seq}\r\n");
        if (3..=5).contains(&seq) {
            reply.push_str("Session: X-17;timeout = 90\r\n");
            reply.push_str(match seq {
                3 => "Transport: server_port=51749\r\nX-SS-Ping-Payload: 0123456789abcdef\r\n",
                4 => {
                    "transport: unicast;source=203.0.113.7;server_port=51703-51704\r\n\
                      X-SS-Ping-Payload: ABCDEF0123456789\r\n"
                }
                _ => "Transport: server_port=51651\r\nX-SS-Connect-Data: 4294967295\r\n",
            });
        }
        reply.push_str("\r\n");
        if seq == 2 {
            reply.push_str(&format!(
                "a=x-ss-general.featureFlags:3\n\
                 a=x-ss-general.encryptionSupported:{supported}\n\
                 a=x-ss-general.encryptionRequested:{required}\n\
                 sprop-parameter-sets=AAAAAU\r\n\
                 a=fmtp:97 surround-params=21101\n\
                 a=fmtp:97 surround-params=21101\n"
            ));
        }
        seal(seq, reply)
    })
    .unwrap();
    assert_eq!(result.feature_flags, 3);
    assert_eq!(result.packet_size, 1024);
    assert_eq!(result.audio.peer, "127.0.0.1:51749".parse().unwrap());
    assert_eq!(result.video.peer, "127.0.0.1:51703".parse().unwrap());
    assert_eq!(result.control, "127.0.0.1:51651".parse().unwrap());
    assert_eq!(result.connect_data, u32::MAX);
    let diagnostics = format!("{result:?}");
    assert!(!diagnostics.contains("connect_data") && !diagnostics.contains("ping_payload"));
    assert_eq!(result.audio.encrypted, supported & 4 != 0);
    assert_eq!(result.video.encrypted, supported & 2 != 0);
    assert_eq!(&result.audio.ping(1), b"0123456789abcdef\0\0\0\x01");
    assert_eq!(
        &result.video.ping(0x01020304),
        b"ABCDEF0123456789\x01\x02\x03\x04"
    );
}

#[test]
fn h264_sdr_with_mandatory_media_encryption() {
    successful_session(Codec::H264, 7, 7);
}

#[test]
fn hevc_sdr_with_audio_encryption_and_video_encryption_disabled_on_host() {
    successful_session(Codec::Hevc, 5, 1);
}

#[test]
fn refuses_to_combine_setup_responses_for_different_sessions() {
    let result = simulate(Codec::H264, 4, |seq, _, _| {
        let fields = match seq {
            1 => "\r\n",
            2 => {
                "\r\na=x-ss-general.encryptionSupported:7\n\
                  a=x-ss-general.encryptionRequested:1\na=fmtp:97 surround-params=21101\n"
            }
            3 => {
                "Session: first\r\nTransport: server_port=54321\r\n\
                  X-SS-Ping-Payload: 1234567890abcdef\r\n\r\n"
            }
            4 => {
                "Session: other\r\nTransport: server_port=54322\r\n\
                  X-SS-Ping-Payload: 0123456789abcdef\r\n\r\n"
            }
            _ => unreachable!(),
        };
        seal(seq, format!("RTSP/1.0 200 OK\r\nCSeq: {seq}\r\n{fields}"))
    });
    assert!(matches!(
        result,
        Err(Error::Protocol("session changed between SETUPs"))
    ));
}

#[test]
fn refuses_plaintext_wrong_sequence_bad_tag_and_oversize_before_parsing() {
    let mut clear = config("127.0.0.1:7".parse().unwrap(), Codec::H264);
    clear.encrypted = false;
    assert!(matches!(negotiate(&clear), Err(Error::Encryption(_))));
    let error =
        |reply: Vec<u8>| simulate(Codec::H264, 1, move |_, _, _| reply.clone()).unwrap_err();
    assert!(matches!(error(b"RTSP/1.0".to_vec()), Error::Encryption(_)));
    let mut invalid = seal(1, "RTSP/1.0 200 OK\r\nCSeq: 1\r\n\r\n".into());
    invalid[8] ^= 1;
    assert!(matches!(error(invalid), Error::Encryption(_)));
    assert!(matches!(
        error(vec![0x80, 0, 0, 20, 0, 0, 0, 2]),
        Error::Protocol(_)
    ));
    assert!(matches!(
        error(vec![0xff, 0xff, 0xff, 0xff, 0, 0, 0, 1]),
        Error::Protocol(_)
    ));
}

#[test]
fn stalled_peer_cannot_hold_the_handshake_open() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut config = config(listener.local_addr().unwrap(), Codec::H264);
    config.timeout = Duration::from_millis(50);
    assert!(matches!(negotiate(&config), Err(Error::Timeout)));
}
