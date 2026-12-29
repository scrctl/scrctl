use aes_gcm::{AeadInOut, Aes128Gcm, KeyInit};

use super::*;

const SIZE: usize = 48;
const IDR: &[u8] = &[
    0, 0, 0, 1, 0x67, 0x42, 0, 0, 1, 0x68, 0xf0, 0, 0, 0, 1, 0x65, 0xb8,
];
const DELTA: &[u8] = &[0, 0, 1, 0x41, 0xc0];
const KEY: [u8; 16] = [0x96; 16];

fn receiver() -> VideoReceiver {
    VideoReceiver::new(VideoCodec::H264, SIZE + 16, None).unwrap()
}

// Independent synthetic packet writer. Use deliberately opaque parity headers
// and let the same block start/end flags repeat within the larger frame.
fn packetize(
    index: u32,
    timestamp: u32,
    mut seq: u16,
    access_unit: &[u8],
    frame_type: u8,
    block_size: usize,
    percent: usize,
) -> Vec<Vec<u8>> {
    let mut bytes = vec![1, 41, 0, frame_type, 0, 0, 0, 0];
    bytes.extend_from_slice(access_unit);
    let tail = (bytes.len() - 1) % SIZE + 1;
    bytes[4..6].copy_from_slice(&(tail as u16).to_le_bytes());
    let shards = bytes.len().div_ceil(SIZE);
    bytes.resize(shards * SIZE, 0);
    let count = shards.div_ceil(block_size);
    assert!(count <= 4);
    let mut packets = Vec::new();
    for (block, chunk) in bytes.chunks(block_size * SIZE).enumerate() {
        let k = chunk.len() / SIZE;
        let total = k + (k * percent).div_ceil(100);
        let mut storage = chunk.to_vec();
        storage.resize(total * SIZE, 0);
        if total != k {
            assert!(fec::encode(k, &mut storage, total));
        }
        for (shard, data) in storage.as_chunks::<SIZE>().0.iter().enumerate() {
            let mut packet = vec![0; 32];
            packet[0] = 0x90;
            packet[2..4].copy_from_slice(&seq.to_be_bytes());
            packet[4..8].copy_from_slice(&timestamp.to_be_bytes());
            packet[20..24].copy_from_slice(&index.to_le_bytes());
            packet[27] = ((count as u8 - 1) << 6) | ((block as u8) << 4);
            let fec = (k << 22) | (shard << 12) | (percent << 4);
            packet[28..32].copy_from_slice(&(fec as u32).to_le_bytes());
            if shard < k {
                packet[16..20].copy_from_slice(&(u32::from(seq) << 8).to_le_bytes());
                packet[24] = 1;
                if shard == 0 {
                    packet[24] |= 4;
                }
                if shard == k - 1 {
                    packet[24] |= 2;
                }
                packet[26] = 0x10;
            } else {
                packet[16..20].fill(0xee);
                packet[24] = 0xbe;
            }
            packet.extend_from_slice(data);
            packets.push(packet);
            seq = seq.wrapping_add(1);
        }
    }
    packets
}

fn single(index: u32, timestamp: u32, idr: bool) -> Vec<u8> {
    let (au, frame_type) = if idr { (IDR, 2) } else { (DELTA, 1) };
    packetize(index, timestamp, index as u16, au, frame_type, 1, 0).remove(0)
}

fn encrypted(raw: &[u8], counter: u64) -> Vec<u8> {
    let cipher = Aes128Gcm::new((&KEY).into());
    let mut iv = [0; 12];
    iv[..8].copy_from_slice(&counter.to_le_bytes());
    iv[11] = b'V';
    let mut ciphertext = raw.to_vec();
    let tag = cipher
        .encrypt_inout_detached((&iv).into(), &[], ciphertext.as_mut_slice().into())
        .unwrap();
    [&iv[..], &raw[20..24], &tag[..], &ciphertext[..]].concat()
}

#[test]
fn four_blocks_reverse_order_max_erasures_and_sequence_wrap() {
    let now = Instant::now();
    let mut rx = receiver();
    let mut au = IDR.to_vec();
    au.resize(11 * SIZE - 8, 0xa5);
    let packets = packetize(9, 90_000, u16::MAX - 2, &au, 2, 3, 50);
    assert_eq!(packets.len(), 18); // 3*(3+2) + (2+1)
    let mut out = Vec::new();
    for index in [17, 16, 14, 13, 12, 9, 8, 7, 4, 4, 3, 2] {
        out.extend(rx.push(&packets[index], now).frames);
    }
    assert_eq!(
        out,
        [VideoFrame {
            frame_index: 9,
            pts_us: 0,
            keyframe: true,
            data: au
        }]
    );
    assert_eq!(rx.stats().recovered_shards, 7);
    assert_eq!(rx.stats().duplicate_packets, 1);
    assert!(rx.push(&packets[0], now).frames.is_empty());
    assert_eq!(rx.stats().late_packets, 1);
}

#[test]
fn encrypted_fec_checks_tag_and_frame_hint_before_mutating_state() {
    let now = Instant::now();
    let mut rx = VideoReceiver::new(VideoCodec::H264, 1392, Some(KEY)).unwrap();
    let packet = &packetize(123, 0, 0, IDR, 2, 1, 200)[2];
    let valid = encrypted(packet, 100);
    for offset in [0, 12, 16, valid.len() - 1] {
        let mut invalid = valid.clone();
        invalid[offset] ^= 0x80;
        assert!(rx.push(&invalid, now).frames.is_empty());
    }
    assert!(rx.push(packet, now).frames.is_empty());
    assert_eq!(rx.stats().invalid_packets, 1);
    assert_eq!(rx.stats().auth_failures, 4);
    assert!(rx.queue.next.is_none());
    let out = rx.push(&valid, now);
    assert_eq!(out.frames[0].data, IDR);
    assert_eq!(rx.stats().recovered_shards, 1);
    assert!(rx.push(&valid, now).frames.is_empty());
}

#[test]
fn huge_plain_blocks_skip_rs_and_maximum_rs_block_is_recoverable() {
    for (k, percent) in [(1023, 0), (170, 50)] {
        let mut rx = receiver();
        let mut au = IDR.to_vec();
        au.resize(k * SIZE - 19, 0x55);
        let packets = packetize(0, 0, 5, &au, 2, k, percent);
        let now = Instant::now();
        let mut frames = Vec::new();
        for p in packets.iter().rev().take(k) {
            frames.extend(rx.push(p, now).frames);
        }
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, au);
        assert_eq!(rx.stats().recovered_shards as usize, packets.len() - k);
    }
}

#[test]
fn adjacent_frames_and_rtp_timestamp_wrap_are_ordered_before_presentation() {
    let now = Instant::now();
    let mut rx = receiver();
    let first = rx.push(&single(u32::MAX - 1, u32::MAX - 449, true), now);
    assert_eq!(first.frames[0].pts_us, 0);
    assert!(rx.push(&single(0, 1350, false), now).frames.is_empty());
    let out = rx.push(
        &single(u32::MAX, 450, false),
        now + Duration::from_millis(5),
    );
    assert_eq!(out.frames.len(), 2);
    assert_eq!(out.frames[0].frame_index, u32::MAX);
    assert_eq!(out.frames[0].pts_us, 10_000);
    assert_eq!(out.frames[1].frame_index, 0);
    assert_eq!(out.frames[1].pts_us, 20_000);
    assert!(rx.push(&single(u32::MAX, 450, true), now).frames.is_empty());
    let repeat = rx.push(&single(1, 1350, false), now);
    assert!(repeat.frames[0].pts_us > 20_000);
    let backwards = rx.push(&single(2, 1300, false), now);
    assert!(backwards.frames[0].pts_us > repeat.frames[0].pts_us);
    assert!(backwards.frames[0].pts_us < 21_000);
    assert_eq!(rx.stats().dropped_frames, 0);
}

#[test]
fn over_budget_loss_expires_and_retries_until_new_idr() {
    let now = Instant::now();
    let mut rx = receiver();
    assert_eq!(rx.push(&single(1, 0, true), now).frames.len(), 1);
    let mut au = DELTA.to_vec();
    au.resize(3 * SIZE - 8, 0xb0);
    let packets = packetize(2, 1000, 10, &au, 1, 3, 20);
    assert!(rx.push(&packets[0], now).frames.is_empty());
    assert!(rx.push(&packets[3], now).frames.is_empty());
    assert!(!rx.push(&single(3, 2000, false), now).request_idr);
    let later = now + REORDER_TIME;
    let loss = rx.tick(later);
    assert!(loss.request_idr);
    assert!(loss.frames.is_empty());
    assert_eq!(rx.stats().dropped_frames, 2);
    assert!(rx.stats().waiting_for_idr);
    assert!(rx.push(&packets[1], later).frames.is_empty());
    assert!(rx.push(&single(4, 3000, false), later).frames.is_empty());
    assert!(!rx.tick(later).request_idr);
    assert!(rx.tick(later + IDR_RETRY).request_idr);
    let out = rx.push(&single(5, 9000, true), later + IDR_RETRY);
    assert_eq!(out.frames[0].pts_us, 100_000);
    assert!(!rx.stats().waiting_for_idr);
    assert!(!rx.tick(later + IDR_RETRY * 3).request_idr);
    assert_eq!(rx.stats().idr_requests, 2);
}

#[test]
fn silent_start_backs_off_until_recovery_and_resets_on_the_next_loss() {
    let now = Instant::now();
    let mut rx = receiver();
    assert!(!rx.tick(now).request_idr);
    assert!(!rx.tick(now + IDR_RETRY).request_idr);
    let now = now + STARTUP_WAIT;
    assert!(rx.tick(now).request_idr);
    assert!(rx.tick(now + IDR_RETRY).request_idr);
    assert!(!rx.tick(now + IDR_RETRY * 2).request_idr);
    assert!(rx.tick(now + IDR_RETRY * 3).request_idr);
    for ms in 751..12_000 {
        rx.tick(now + Duration::from_millis(ms));
    }
    assert!(rx.stats().idr_requests <= 10);
    let now = now + Duration::from_secs(12);
    assert_eq!(rx.push(&single(8, 1234, true), now).frames.len(), 1);
    assert!(rx.request_refresh(now).request_idr);
    assert!(rx.tick(now + IDR_RETRY).request_idr);
}

#[test]
fn decoder_refresh_invalidates_already_queued_keyframe_fragments() {
    let now = Instant::now();
    let mut rx = receiver();
    assert_eq!(rx.push(&single(8, 1234, true), now).frames.len(), 1);
    let mut au = IDR.to_vec();
    au.resize(SIZE * 2 - 8, 0xc3);
    let packets = packetize(9, 1300, 2, &au, 2, 2, 0);
    assert!(rx.push(&packets[0], now).frames.is_empty());
    assert!(rx.request_refresh(now).request_idr);
    assert!(!rx.request_refresh(now).request_idr);
    for packet in packets {
        assert!(rx.push(&packet, now).frames.is_empty());
    }
    assert!(rx.push(&single(10, 1400, false), now).frames.is_empty());
    assert_eq!(rx.push(&single(11, 1500, true), now).frames.len(), 1);
    assert_eq!(rx.stats().dropped_frames, 2);
}

#[test]
fn missing_frame_and_huge_jumps_are_bounded() {
    let now = Instant::now();
    let mut rx = receiver();
    rx.push(&single(1, 1, true), now);
    rx.push(&single(3, 2, false), now);
    let gap = rx.push(&single(1_000_000, 3, false), now);
    assert!(gap.request_idr);
    assert!(gap.frames.is_empty());
    assert_eq!(rx.stats().dropped_frames, 999_999);
    assert!(rx.queue.pending.is_empty());
    let new_idr = rx.push(&single(1_000_003, 4, true), now);
    assert!(!new_idr.request_idr);
    assert_eq!(new_idr.frames.len(), 1);
}

#[test]
fn hevc_requires_vcl_and_recognizes_irap_after_metadata() {
    let now = Instant::now();
    let mut rx = VideoReceiver::new(VideoCodec::Hevc, 1024, None).unwrap();
    let vps = [0, 0, 0, 1, 0x40, 1, 0x0c];
    let delta = [0, 0, 1, 0x02, 1, 0x40];
    let idr = [0, 0, 1, 0x26, 1, 0x80];
    for (i, au) in [&vps[..], &delta[..], &[0, 0, 1, 0x26, 0, 0x80, 0][..]]
        .iter()
        .enumerate()
    {
        let pkt = packetize(i as u32, 0, 0, au, 2, 1, 0);
        assert!(rx.push(&pkt[0], now).frames.is_empty());
    }
    let au = [&vps[..], &idr[..]].concat();
    let pkt = packetize(3, 0, 0, &au, 2, 1, 0);
    assert_eq!(rx.push(&pkt[0], now).frames[0].data, au);
    for (i, kind) in [1, 4, 5].into_iter().enumerate() {
        let pkt = packetize(4 + i as u32, 20, 0, &delta, kind, 1, 0);
        assert!(!rx.push(&pkt[0], now).frames[0].keyframe);
    }
}

#[test]
fn initial_delta_can_precede_its_idr_only_within_the_reorder_window() {
    let now = Instant::now();
    let mut rx = receiver();
    let first = rx.push(&single(2, 2000, false), now);
    assert!(!first.request_idr);
    assert!(first.frames.is_empty());
    let ready = rx.push(&single(1, 1000, true), now + Duration::from_millis(4));
    assert_eq!(ready.frames.len(), 2);
    assert_eq!(ready.frames[0].frame_index, 1);
    assert_eq!(ready.frames[1].frame_index, 2);
    assert_eq!(rx.stats().dropped_frames, 0);

    let mut rx = receiver();
    rx.push(&single(2, 2000, false), now);
    assert!(rx.tick(now + REORDER_TIME).request_idr);
    assert!(
        rx.push(&single(1, 1000, true), now + REORDER_TIME)
            .frames
            .is_empty()
    );
    assert!(rx.stats().waiting_for_idr);
}

#[test]
fn invalid_wire_sizes_and_fields_are_rejected_before_queue_allocation() {
    let now = Instant::now();
    for size in [0, 31, 9001, usize::MAX] {
        assert!(matches!(
            VideoReceiver::new(VideoCodec::H264, size, None),
            Err(VideoError::InvalidPacketSize)
        ));
    }
    let mut rx = receiver();
    let packet = single(1, 5, true);
    for end in 0..48 {
        assert!(rx.push(&packet[..end], now).frames.is_empty());
    }
    for (offset, byte) in [(0, 0x80), (3, 3), (17, 2), (24, 1), (27, 0x10), (30, 0)] {
        let mut invalid = packet.clone();
        invalid[offset] = byte;
        assert!(rx.push(&invalid, now).frames.is_empty());
    }
    for fec in [(1u32 << 22) | (1 << 12), (250 << 22) | (20 << 4)] {
        let mut invalid = packet.clone();
        invalid[28..32].copy_from_slice(&fec.to_le_bytes());
        rx.push(&invalid, now);
    }
    rx.push(&[0; 81], now);
    assert_eq!(rx.stats().invalid_packets, 57);
    assert!(rx.queue.pending.is_empty());
    assert_eq!(rx.push(&packet, now).frames[0].data, IDR);

    let mut rx = VideoReceiver::new(VideoCodec::H264, 9000, None).unwrap();
    let mut giant = packet;
    giant.resize(9016, 0);
    giant[24] = 5;
    giant[28..32].copy_from_slice(&(1023u32 << 22).to_le_bytes());
    rx.push(&giant, now);
    assert_eq!(rx.stats().invalid_packets, 1);
    assert!(rx.queue.next.is_none());
}

#[test]
fn invalid_short_headers_and_conflicting_block_metadata_never_escape() {
    let now = Instant::now();
    for (offset, byte) in [
        (32, 2),
        (35, 1),
        (35, 3),
        (36, 0),
        (36, 7),
        (36, 49),
        (40, 0xff),
        (79, 1),
    ] {
        let mut rx = receiver();
        let mut packet = single(0, 0, true);
        packet[offset] = byte;
        let out = rx.push(&packet, now);
        assert!(out.frames.is_empty());
        assert!(out.request_idr || rx.tick(now + REORDER_TIME).request_idr);
        assert_eq!(rx.stats().invalid_packets, 1);
    }

    let mut rx = receiver();
    let mut au = IDR.to_vec();
    au.resize(3 * SIZE, 0x81);
    let packets = packetize(20, 400, 0, &au, 2, 2, 0);
    rx.push(&packets[0], now);
    for offset in [4, 27, 30] {
        let mut invalid = packets[1].clone();
        invalid[offset] ^= 0x40;
        rx.push(&invalid, now);
    }
    rx.push(&packets[1][..79], now);
    assert_eq!(rx.stats().invalid_packets, 4);
    for p in &packets[1..3] {
        assert!(rx.push(p, now).frames.is_empty());
    }
    assert_eq!(rx.push(&packets[3], now).frames[0].data, au);
}

#[test]
fn block_sequence_gap_is_not_treated_as_a_complete_picture() {
    let mut au = IDR.to_vec();
    au.resize(SIZE * 2 - 8, 0x55);
    let mut packets = packetize(1, 0, 2, &au, 2, 1, 0);
    packets[1][3] = 4;
    packets[1][17] = 4;
    let now = Instant::now();
    let mut rx = receiver();
    rx.push(&packets[1], now);
    let broken = rx.push(&packets[0], now);
    assert!(broken.frames.is_empty());
    assert!(broken.request_idr);
}

#[test]
fn ffi_rejects_inconsistent_shapes_or_unrecoverable_erasures() {
    assert!(!fec::recover(0, &mut [0; 10], &mut [1, 0]));
    assert!(!fec::recover(2, &mut [0; 10], &mut [0, 0]));
    assert!(!fec::recover(1, &mut [0; 9], &mut [1, 0]));
    assert!(!fec::recover(1, &mut [], &mut [1, 0]));
    assert!(!fec::recover(2, &mut [0; 12], &mut [1, 1, 0]));
    assert!(!fec::recover(1, &mut [0; 256], &mut [0; 256]));
}

#[test]
fn slow_idr_progress_has_bounded_grace_and_duplicates_do_not_renew_it() {
    let now = Instant::now();
    let mut au = IDR.to_vec();
    au.resize(SIZE * 10 - 8, 0x81);
    let packets = packetize(1, 0, 0, &au, 2, 10, 0);
    let mut rx = receiver();
    for (index, packet) in packets.iter().enumerate() {
        let at = now + Duration::from_millis(20 * index as u64);
        assert!(!rx.tick(at).request_idr);
        let output = rx.push(packet, at);
        assert!(!output.request_idr);
        if index + 1 == packets.len() {
            assert_eq!(output.frames[0].data, au);
        }
    }
    let mut rx = receiver();
    rx.push(&packets[0], now);
    rx.push(&packets[0], now + Duration::from_millis(38));
    assert!(rx.tick(now + REORDER_TIME).request_idr);

    let mut rx = receiver();
    for (index, packet) in packets[..9].iter().enumerate() {
        let at = now + Duration::from_millis(30 * index as u64);
        assert!(!rx.push(packet, at).request_idr);
    }
    assert!(rx.tick(now + MAX_FRAME_WAIT).request_idr);
    assert!(rx.push(&packets[9], now + MAX_FRAME_WAIT).frames.is_empty());
}
