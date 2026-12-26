//! Experimental single-display SDR negotiation. No platform frameworks,
//! screen access, account data, or media keys are involved in this layer.
//! The outer RFB exchange owns transport and authentication.

use std::io::{Cursor, Read, Write};
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use plist::{Dictionary, Value};

const BLOB: &str = "avcMediaStreamNegotiatorMediaBlob";
const MAX_BLOB: u64 = 16384;

pub use super::sdr::{Layout, VideoParameters};

pub struct Negotiation {
    pub audio: Vec<u8>,
    pub video: Vec<u8>,
    local_video: u32,
    layout: Layout,
}

#[derive(Default)]
struct Message(Vec<u8>);
impl Message {
    fn number(&mut self, mut n: u64) {
        while n >= 128 {
            self.0.push(n as u8 | 128);
            n >>= 7;
        }
        self.0.push(n as u8);
    }
    fn int(&mut self, id: u8, n: u64) {
        self.number(u64::from(id) << 3);
        self.number(n);
    }
    fn bytes(&mut self, id: u8, data: &[u8]) {
        self.number(u64::from(id) << 3 | 2);
        self.number(data.len() as u64);
        self.0.extend_from_slice(data);
    }
    fn fields(values: &[(u8, u64)]) -> Self {
        let mut out = Self::default();
        for &(id, n) in values {
            out.int(id, n);
        }
        out
    }
}

// Mode 5 and mode 7 advertise distinct codec parameters. The first
// collection in the answer selects the receive payload (not offer order).
fn video_settings(ssrc: u32, layout: Layout) -> Message {
    let mut v = Message::fields(&[(1, ssrc.into()), (2, 0)]);
    let tiled = layout == Layout::FourStrips;
    let features = if tiled {
        [
            "FLS;MS:-1;LF:-1;LTR;CABAC;POS:0;EOD:1;HTS:2;RR:3;SW:4;AR:16/9,5/8;XR:16/9,5/8;",
            "FLS;LF:-1;POS:5;EOD:1;HTS:2;RR:3;POSE:4;SW:0;AR:16/9,5/8;XR:16/9,5/8;",
        ]
    } else {
        // With VRAE:0, macOS can switch the embedded picture size inside
        // a P-frame chain without new parameter sets. Standard HEVC decoders
        // then show the same corrupted blocks despite continuous RTP and POC.
        ["FLS;SW:1;"; 2]
    };
    for (pt, kind, count, feature) in [(123, 1, 4, features[0]), (100, 14, 2, features[1])] {
        let mut codec = Message::fields(&[(1, pt)]);
        for index in 0..count {
            let rule = Message::fields(&[(1, 1), (2, 1 + index % 2), (3, 50115), (4, 0)]);
            codec.bytes(2, &rule.0);
        }
        codec.bytes(3, feature.as_bytes());
        codec.int(4, kind);
        v.bytes(3, &codec.0);
    }
    if tiled {
        v.int(6, 4);
    }
    // Only tiled HEVC supplies the DONL needed for a decoded LTR receipt.
    // Single-picture streams must not promise acknowledgements we cannot send.
    v.int(7, u64::from(tiled));
    v.int(8, 255);
    if tiled {
        v.int(9, 1);
    }
    v.int(12, 1);
    v
}

// Capability tuples observed with the macOS 27 SDR negotiator. They
// advertise supported operating points, not a requested target bitrate.
const RATES: &[(u64, u64, u64)] = &[
    (4074, 0, 16384),
    (0, 40_000_000, 12288),
    (16, 4100, 0),
    (0, 75_000_000, 524288),
    (0, 20_000_000, 98304),
    (4, 6500, 0),
    (0, 60_000_000, 262144),
    (0, 100_000_000, 1048576),
    (1, 299, 0),
    (0, 6_000_000, 131072),
];

fn offer(ssrc: u32, layout: Option<Layout>) -> Option<Vec<u8>> {
    let mut msg = Message::fields(&[(1, 1), (2, 1)]);
    let mode = match layout {
        None => {
            let audio =
                Message::fields(&[(1, ssrc.into()), (2, 0), (3, 0), (4, 7807), (5, 0), (6, 0)]);
            msg.bytes(3, &audio.0);
            8
        }
        Some(layout) => {
            msg.bytes(5, &video_settings(ssrc, layout).0);
            if layout == Layout::Single { 5 } else { 7 }
        }
    };
    msg.bytes(6, b"Viceroy 1.7.0");
    msg.int(8, 0);
    for &(op, rate, formats) in RATES {
        let mut entry = Message::fields(&[(1, op), (2, rate)]);
        if formats != 0 {
            entry.int(3, formats);
        }
        msg.bytes(9, &entry.0);
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    let ntp = (now.as_secs().wrapping_add(2_208_988_800) << 32)
        | ((u64::from(now.subsec_nanos()) << 32) / 1_000_000_000);
    msg.int(13, ntp);
    msg.int(14, 2);
    msg.int(16, 0);
    msg.int(18, 1);

    let mut compressed = ZlibEncoder::new(Vec::new(), Compression::fast());
    compressed.write_all(&msg.0).ok()?;
    let mut endpoint = Message::fields(&[(1, 0), (2, 1)]);
    endpoint.bytes(3, b"Scrctl");
    endpoint.bytes(4, env!("CARGO_PKG_VERSION").as_bytes());
    endpoint.bytes(5, std::env::consts::OS.as_bytes());
    let mut id = [0; 16];
    getrandom::fill(&mut id).ok()?;
    id[6] = id[6] & 15 | 64;
    id[8] = id[8] & 63 | 128;
    let id = format!("{:032X}", u128::from_be_bytes(id));
    let uuid = format!(
        "{}-{}-{}-{}-{}",
        &id[..8],
        &id[8..12],
        &id[12..16],
        &id[16..20],
        &id[20..]
    );
    let mut d = Dictionary::new();
    d.insert(BLOB.into(), Value::Data(compressed.finish().ok()?));
    d.insert(
        "avcMediaStreamNegotiatorMode".into(),
        Value::Integer(mode.into()),
    );
    d.insert("avcMediaStreamOptionCallID".into(), Value::String(uuid));
    d.insert(
        "avcMediaStreamOptionRemoteEndpointInfo".into(),
        Value::Data(endpoint.0),
    );
    let mut bytes = Vec::new();
    Value::Dictionary(d).to_writer_binary(&mut bytes).ok()?;
    Some(bytes)
}

fn read_num(b: &mut &[u8]) -> Option<u64> {
    let mut n = 0;
    for shift in (0..64).step_by(7) {
        let (v, rest) = b.split_first()?;
        *b = rest;
        if shift == 63 && *v > 1 {
            return None;
        }
        n |= u64::from(*v & 127) << shift;
        if *v < 128 {
            return Some(n);
        }
    }
    None
}

#[derive(Clone, Copy)]
enum Field<'a> {
    Int(u64),
    Bytes(&'a [u8]),
    Fixed,
}
fn fields(mut b: &[u8]) -> Option<Vec<(u64, Field<'_>)>> {
    let mut out = Vec::new();
    while !b.is_empty() {
        let tag = read_num(&mut b)?;
        if !(8..=u32::MAX as u64).contains(&tag) || out.len() >= 256 {
            return None;
        }
        let value = match tag & 7 {
            0 => Field::Int(read_num(&mut b)?),
            2 => {
                let n = usize::try_from(read_num(&mut b)?).ok()?;
                let (value, rest) = b.split_at_checked(n)?;
                b = rest;
                Field::Bytes(value)
            }
            1 | 5 => {
                b = b.get(if tag & 7 == 1 { 8.. } else { 4.. })?;
                Field::Fixed
            }
            _ => return None,
        };
        out.push((tag >> 3, value));
    }
    Some(out)
}

fn number(list: &[(u64, Field<'_>)], key: u64) -> Option<u32> {
    let mut matches = list.iter().filter(|(id, _)| *id == key);
    let Field::Int(n) = matches.next()?.1 else {
        return None;
    };
    if matches.next().is_some() {
        return None;
    }
    u32::try_from(n).ok()
}

fn child<'a>(list: &[(u64, Field<'a>)], key: u64) -> Option<&'a [u8]> {
    let Field::Bytes(data) = list.iter().find(|(id, _)| *id == key)?.1 else {
        return None;
    };
    Some(data)
}

fn unpack(answer: &[u8]) -> Option<Vec<u8>> {
    if answer.len() > 8192 || !answer.starts_with(b"bplist00") {
        return None;
    }
    let d = Value::from_reader(Cursor::new(answer)).ok()?;
    let data = d.as_dictionary()?.get(BLOB)?.as_data()?;
    let mut z = ZlibDecoder::new(data);
    let mut out = Vec::new();
    z.by_ref().take(MAX_BLOB + 1).read_to_end(&mut out).ok()?;
    if out.len() as u64 > MAX_BLOB || z.total_in() != data.len() as u64 {
        return None;
    }
    Some(out)
}

impl Negotiation {
    pub fn new(layout: Layout) -> Option<Self> {
        let a = getrandom::u32().ok()?;
        let v = getrandom::u32().ok()?;
        if a == 0 || v == 0 || a == v {
            return None;
        }
        Some(Self {
            audio: offer(a, None)?,
            video: offer(v, Some(layout))?,
            local_video: v,
            layout,
        })
    }

    /// Parse the paired SDR answers. Fail closed on an incompatible codec
    /// or strip layout instead of forwarding unexpected video to HEVC.
    pub fn accept(&self, audio: &[u8], video: &[u8]) -> Option<VideoParameters> {
        let a = unpack(audio)?;
        let v = unpack(video)?;
        let audio = fields(&a)?;
        let video = fields(&v)?;
        if number(&fields(child(&audio, 3)?)?, 1)? == 0 {
            return None;
        }
        let settings = fields(child(&video, 5)?)?;
        let remote_ssrc = number(&settings, 1)?;
        let tiles = if settings.iter().any(|(k, _)| *k == 6) {
            number(&settings, 6)?
        } else {
            1
        };
        if remote_ssrc == 0 || tiles != if self.layout == Layout::Single { 1 } else { 4 } {
            return None;
        }
        let codec = fields(child(&settings, 3)?)?;
        if number(&codec, 1)? != 100 || number(&codec, 4)? != 14 {
            return None;
        }
        Some(VideoParameters {
            local_ssrc: self.local_video,
            remote_ssrc,
            payload_type: 100,
            layout: self.layout,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wrap(data: &[u8]) -> Vec<u8> {
        let mut writer = ZlibEncoder::new(Vec::new(), Compression::fast());
        writer.write_all(data).unwrap();
        let mut dict = Dictionary::new();
        dict.insert(BLOB.into(), Value::Data(writer.finish().unwrap()));
        let mut result = Vec::new();
        Value::Dictionary(dict)
            .to_writer_binary(&mut result)
            .unwrap();
        result
    }
    fn reply(tiles: u64, pt: u64, kind: u64) -> (Vec<u8>, Vec<u8>) {
        let mut audio = Message::default();
        audio.bytes(3, &Message::fields(&[(1, 99)]).0);
        let mut video = Message::default();
        let mut settings = Message::fields(&[(1, 123456)]);
        if tiles != 1 {
            settings.int(6, tiles);
        }
        settings.bytes(3, &Message::fields(&[(1, pt), (4, kind)]).0);
        settings.bytes(3, &Message::fields(&[(1, 123), (4, 1)]).0);
        video.bytes(5, &settings.0);
        (wrap(&audio.0), wrap(&video.0))
    }
    #[test]
    fn offers_and_paired_answers() {
        for (layout, mode, count) in [(Layout::Single, 5, 1), (Layout::FourStrips, 7, 4)] {
            let n = Negotiation::new(layout).unwrap();
            let info = Value::from_reader(Cursor::new(&n.video)).unwrap();
            let mode_value =
                info.as_dictionary().unwrap()["avcMediaStreamNegotiatorMode"].as_unsigned_integer();
            assert_eq!(mode_value, Some(mode));
            let enc = unpack(&n.video).unwrap();
            let v = fields(child(&fields(&enc).unwrap(), 5).unwrap()).unwrap();
            assert_eq!(number(&v, 1), Some(n.local_video));
            let hevc = v
                .iter()
                .find_map(|(id, field)| match (id, field) {
                    (3, Field::Bytes(codec)) => {
                        let codec = fields(codec)?;
                        (number(&codec, 1) == Some(100)).then(|| child(&codec, 3))?
                    }
                    _ => None,
                })
                .unwrap();
            if layout == Layout::Single {
                assert_eq!(hevc, b"FLS;SW:1;");
            } else {
                assert!(hevc.starts_with(b"FLS;LF:-1;POS:5;"));
            }
            assert_eq!(number(&v, 7), Some(if count == 1 { 0 } else { 1 }));
            let (a, b) = reply(count, 100, 14);
            assert_eq!(
                n.accept(&a, &b),
                Some(VideoParameters {
                    remote_ssrc: 123456,
                    local_ssrc: n.local_video,
                    payload_type: 100,
                    layout
                })
            );
            assert!(n.accept(&b, &a).is_none());
            assert!(n.accept(&n.audio, &n.video).is_none());
        }
    }
    #[test]
    fn rejects_unexpected_layout_and_codec() {
        let n = Negotiation::new(Layout::FourStrips).unwrap();
        for (tiles, pt, kind) in [(1, 100, 14), (2, 100, 14), (4, 123, 1), (4, 100, 1)] {
            let (a, v) = reply(tiles, pt, kind);
            assert!(n.accept(&a, &v).is_none());
        }
    }
    #[test]
    fn rejects_partial_and_oversized_descriptions() {
        assert!(fields(&[10, 2, 1]).is_none());
        assert!(fields(&[128; 11]).is_none());
        assert!(fields(&[0, 0]).is_none());
        assert!(unpack(&wrap(&vec![0; MAX_BLOB as usize + 1])).is_none());
        let (a, v) = reply(1, 100, 14);
        let n = Negotiation::new(Layout::Single).unwrap();
        assert!(n.accept(&a, &v[..v.len() / 2]).is_none());
        assert!(n.accept(&a, &wrap(&[42, 0])).is_none());
    }
}
