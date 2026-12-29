use gamestream_audio::{AudioEncryption, AudioPacket, AudioReceiver};
use std::time::{Duration, Instant};

// A 20 ms local test signal with a 600 Hz sine on the left and a 1200 Hz
// sine on the right, amplitudes 15000 and 5000. Encoded with libopus 1.6.1
// (48 kHz, one coupled stream, application audio, 96 kbps CBR). The second
// fixture was generated independently with OpenSSL AES-128-CBC and nanors
// using the GameStream audio matrix. No native tools are required to test.
const PLAIN: [&str; 4] = [
    "ec7c74ba25708ca3908c562b656f89c4a797c253134125f3fc26fb8e68eb0ffe5ad8a775b31e4c89bcb381580aa1efd415fcedc5839211365730f938",
    "ecb537c2c890d1b958ce88ddddb8703890188a10a6d4372d98203f59d05ef72e3d33651733a046c39af85c0215f423bc3169959c3bec723dc1a41710",
    "ecb2eb9aff9db5a1c8cc8f9d2099461e7fd568c119d73d5ec1b0954115cb3b91207b007ade1a0ff88ce71040c40cf94957ad71c9604370f3cc9f8191",
    "ecacd0b82ceba833d4db7e1c09757647e5a12acf3f5572a5e21cbbd46407fbc5b4afe114f2c3e0aabcbd173b91e2c46a9caac7c2dff376658426f191",
];
const ENCRYPTED: [&str; 6] = [
    "876e53eed65ad8d3f49c14c2ca4a8af1a5f6fea77c5c5949c28199a0e78896e9cf4ac248f79556a36d906c63abfce3fec8bd95e72aedbc951e386677af033eaa",
    "0e8dacbfef4010acbefd1e0377215d9afb1a4d8605ccdde2b37f8f5517b891b7d84f48db8451512cd08ee85310e12acaedb0240d89e9bc2c5c5fed84660dca5f",
    "c04c45fd6b7c276cd4eee99b111843adc78268c52fe253b8aa81093e7a17495ab46ead823acf65eeb2ffb9560d0734c96e8d7b9de0a384a0bffd6892139c1a27",
    "668a3574af990578ad87ed4a1abe3eb8ed6d2d692aa799817c48a5fbd45c1e456433f909f7ec9c7603e4058e93bc6bff8b34f7cf3ef8f84458ebf11be692c064",
    "533e0b2774b18c59e9591f0f67152dcbe910452a7dec9a63c17af3b5edbb4ddc4d402088948aaf421a617abc95de082d5a0341ad07cd0ac2eae9cf2fde9adbd5",
    "2705e88b8fdbc3875ebd213f968d5b7d94d484ad9a18f2442738b5b6a303b506bc6454d2b29be7a6bc27db4d19b7c7817baf394906251651f62d6f7744149a30",
];

const SILENCE: &[u8] = &[0xec, 0xff, 0xfe];

fn from_hex(value: &str) -> Vec<u8> {
    (0..value.len())
        .step_by(2)
        .map(|n| u8::from_str_radix(&value[n..n + 2], 16).unwrap())
        .collect()
}

fn media(seq: u16, time_ms: u32, payload: &[u8]) -> Vec<u8> {
    let mut packet = vec![0x80, 97];
    packet.extend_from_slice(&seq.to_be_bytes());
    packet.extend_from_slice(&time_ms.to_be_bytes());
    packet.extend_from_slice(&[0; 4]);
    packet.extend_from_slice(payload);
    packet
}

fn encrypted(i: usize) -> Vec<u8> {
    let wire = from_hex(ENCRYPTED[i]);
    if i < 4 {
        return media(i as u16, i as u32 * 5, &wire);
    }
    let mut packet = media(i as u16, 0, &[0; 12]);
    packet[1] = 127;
    packet[12] = (i - 4) as u8;
    packet[13] = 97;
    packet.extend_from_slice(&wire);
    packet
}

fn keys() -> AudioEncryption {
    AudioEncryption {
        key: std::array::from_fn(|n| n as u8),
        // The IV prefix wraps between the second and third packets.
        key_id: 0xffff_fffe,
    }
}

fn baseline() -> Vec<AudioPacket> {
    let mut audio = AudioReceiver::new(None).unwrap();
    PLAIN
        .iter()
        .enumerate()
        .flat_map(|(i, hex)| {
            audio.push(
                &media(i as u16, i as u32 * 5, &from_hex(hex)),
                Instant::now(),
            )
        })
        .collect()
}

fn rms(packet: &AudioPacket, channel: usize) -> f64 {
    let sum: f64 = packet
        .pcm
        .as_chunks::<2>()
        .0
        .iter()
        .skip(channel)
        .step_by(2)
        .map(|s| f64::from(i16::from_le_bytes(*s)).powi(2))
        .sum();
    (sum / 240.0).sqrt()
}

#[test]
fn reference_opus_stereo_order_amplitudes_and_timestamps() {
    let packets = baseline();
    assert_eq!(packets.len(), 4);
    // Reference levels from opus_multistream_decode() on the same packets.
    let expected = [
        [31.72, 31.69],
        [8535.15, 2920.76],
        [10500.31, 3569.40],
        [10707.17, 3673.74],
    ];
    for (i, packet) in packets.iter().enumerate() {
        assert_eq!(packet.time_ms, i as u32 * 5);
        assert_eq!((packet.sample_rate, packet.channels), (48000, 2));
        assert_eq!(packet.pcm.len(), 960);
        assert!(!packet.concealed);
        for (ch, level) in expected[i].iter().enumerate() {
            let actual = rms(packet, ch);
            assert!(
                (actual - level).abs() < 5.0,
                "packet {i} channel {ch} RMS {actual}"
            );
        }
    }
}

#[test]
fn encrypted_reordering_and_every_two_erasure_combination_match_reference() {
    let expected = baseline();
    let now = Instant::now();
    for first in 0..6 {
        for second in first + 1..6 {
            for order in [[2, 0, 1, 3, 5, 4], [5, 4, 3, 2, 1, 0]] {
                let mut audio = AudioReceiver::new(Some(keys())).unwrap();
                let mut out = Vec::new();
                for i in order {
                    if i != first && i != second {
                        let packet = encrypted(i);
                        out.extend(audio.push(&packet, now));
                        assert!(audio.push(&packet, now).is_empty());
                    }
                }
                assert_eq!(out.len(), 4, "missing {first} and {second}");
                assert!(out == expected, "missing {first} and {second}");
                assert!(audio.poll(now + Duration::from_secs(1)).is_empty());
            }
        }
    }
}

#[test]
fn invalid_payloads_leave_room_for_media_or_repair() {
    let now = Instant::now();
    let mut plain = AudioReceiver::new(None).unwrap();
    assert_eq!(plain.push(&media(0, 0, SILENCE), now).len(), 1);
    // A 20 ms Opus packet and an invalid code-3 packet.
    for invalid in [&[0xfc, 0xff, 0xfe][..], &[0xef, 0][..]] {
        assert!(plain.push(&media(1, 5, invalid), now).is_empty());
    }
    assert_eq!(plain.push(&media(1, 5, SILENCE), now).len(), 1);

    let mut audio = AudioReceiver::new(Some(keys())).unwrap();
    let mut out = audio.push(&encrypted(0), now);
    assert!(audio.push(&media(1, 5, &[0; 64]), now).is_empty());
    out.extend(audio.push(&encrypted(2), now));
    out.extend(audio.push(&encrypted(3), now));
    out.extend(audio.push(&encrypted(4), now));
    assert!(out == baseline());
}

#[test]
fn unusable_repair_does_not_block_the_other_parity_row() {
    let now = Instant::now();
    let mut audio = AudioReceiver::new(Some(keys())).unwrap();
    let mut out = audio.push(&encrypted(0), now);
    assert!(audio.push(&encrypted(2), now).is_empty());
    assert!(audio.push(&encrypted(3), now).is_empty());
    let mut broken = encrypted(4);
    broken[24..].fill(0);
    assert!(audio.push(&broken, now).is_empty());
    out.extend(audio.push(&encrypted(5), now));
    assert!(out == baseline());
}

#[test]
fn gap_pressure_releases_only_the_known_intervals() {
    let now = Instant::now();
    let mut audio = AudioReceiver::new(None).unwrap();
    assert_eq!(audio.push(&media(0, 0, SILENCE), now).len(), 1);
    let mut out = audio.push(&media(9, 45, SILENCE), now);
    assert_eq!(out.len(), 5);
    out.extend(audio.poll(now + Duration::from_millis(15)));
    assert_eq!(out.len(), 9);
    for (n, frame) in out.iter().enumerate() {
        assert_eq!(frame.time_ms, (n as u32 + 1) * 5);
        assert_eq!(frame.concealed, n < 8);
    }
    assert!(audio.poll(now + Duration::from_secs(60)).is_empty());
}

#[test]
fn lost_frame_uses_opus_plc_then_resumes_on_the_media_clock() {
    let mut audio = AudioReceiver::new(Some(keys())).unwrap();
    let now = Instant::now();
    assert_eq!(audio.push(&encrypted(0), now).len(), 1);
    assert_eq!(audio.push(&encrypted(1), now).len(), 1);
    assert!(audio.push(&encrypted(3), now).is_empty());
    assert!(audio.poll(now + Duration::from_millis(14)).is_empty());
    let resumed = audio.poll(now + Duration::from_millis(15));
    assert_eq!(resumed.len(), 2);
    assert_eq!((resumed[0].time_ms, resumed[0].concealed), (10, true));
    assert_eq!(resumed[0].pcm.len(), 960);
    assert!(rms(&resumed[0], 0) > 100.0);
    assert_eq!((resumed[1].time_ms, resumed[1].concealed), (15, false));
    assert!(audio.push(&encrypted(2), now).is_empty());
    assert!(audio.push(&encrypted(4), now).is_empty());
    assert!(audio.poll(now + Duration::from_secs(60)).is_empty());
}

#[test]
fn separate_gaps_keep_separate_deadlines() {
    let mut audio = AudioReceiver::new(None).unwrap();
    let now = Instant::now();
    assert_eq!(audio.push(&media(0, 0, SILENCE), now).len(), 1);
    assert!(audio.push(&media(2, 10, SILENCE), now).is_empty());
    assert!(
        audio
            .push(&media(4, 20, SILENCE), now + Duration::from_millis(14))
            .is_empty()
    );
    for (delay, start) in [(15, 5), (29, 15)] {
        let chunk = audio.poll(now + Duration::from_millis(delay));
        assert_eq!(chunk.len(), 2);
        assert_eq!((chunk[0].time_ms, chunk[0].concealed), (start, true));
        assert_eq!((chunk[1].time_ms, chunk[1].concealed), (start + 5, false));
    }
}

#[test]
fn wraps_late_packets_and_large_jumps_are_bounded() {
    let mut audio = AudioReceiver::new(None).unwrap();
    let now = Instant::now();
    let old = media(u16::MAX, u32::MAX - 4, SILENCE);
    assert_eq!(audio.push(&old, now).len(), 1);
    assert_eq!(audio.push(&media(0, 0, SILENCE), now)[0].time_ms, 0);
    assert!(audio.push(&old, now).is_empty());
    assert!(audio.push(&media(2, 10, SILENCE), now).is_empty());
    let jump = media(0, 65536 * 5, SILENCE);
    let restarted = audio.push(&jump, now);
    assert_eq!(restarted.len(), 1);
    assert_eq!(restarted[0].time_ms, 65536 * 5);
    assert!(!restarted[0].concealed);
    assert!(audio.push(&media(1, 5, SILENCE), now).is_empty());
    assert!(audio.poll(now + Duration::from_secs(10)).is_empty());
}

#[test]
fn malformed_packets_cannot_start_or_move_the_clock() {
    let now = Instant::now();
    let mut parity_only = AudioReceiver::new(Some(keys())).unwrap();
    assert!(parity_only.push(&encrypted(4), now).is_empty());
    assert!(parity_only.poll(now + Duration::from_secs(1)).is_empty());
    let mut audio = AudioReceiver::new(Some(keys())).unwrap();
    let zero = encrypted(0);
    for n in 0..zero.len() {
        assert!(audio.push(&zero[..n], now).is_empty());
    }
    assert!(audio.push(&media(0, 0, SILENCE), now).is_empty());
    assert!(audio.push(&media(0, 0, &[0; 1281]), now).is_empty());
    assert_eq!(audio.push(&zero, now).len(), 1);
    for (offset, value) in [(0, 0x81), (0, 0x90), (1, 95), (3, 2), (7, 10), (11, 1)] {
        let mut packet = encrypted(1);
        packet[offset] = value;
        assert!(audio.push(&packet, now).is_empty());
    }
    for (offset, value) in [
        (3, 6),
        (7, 1),
        (12, 3),
        (13, 127),
        (15, 1),
        (19, 1),
        (23, 1),
    ] {
        let mut packet = encrypted(4);
        packet[offset] = value;
        assert!(audio.push(&packet, now).is_empty());
    }
    assert!(audio.poll(now + Duration::from_secs(1)).is_empty());
    assert_eq!(audio.push(&encrypted(1), now).len(), 1);
}
