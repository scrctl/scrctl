//! RFB Extended Clipboard (0xc0a1e5ce). Session code owns negotiation,
//! clipboard access and the outer ServerCutText framing.

use std::io::Write;

use flate2::{Compression, Decompress, FlushDecompress, Status, write::ZlibEncoder};

// QEMU limits both ClientCutText payloads and inflated clipboard data to 1 MiB.
// Apply the same bound in both directions, including lengths and terminators.
pub(crate) const MAX_PAYLOAD: usize = 1 << 20;
const TOO_LARGE: &str = "Extended clipboard data exceeds 1 MiB.";
const INVALID: &str = "Malformed extended clipboard message.";
const INVALID_TEXT: &str = "Invalid UTF-8 clipboard text or embedded NUL.";

pub(crate) const TEXT: u32 = 1;
const FORMATS: u32 = 0xffff;
const ACTIONS: u32 = 0xff00_0000;
pub(crate) const CAPS: u32 = 1 << 24;
pub(crate) const REQUEST: u32 = 1 << 25;
pub(crate) const PEEK: u32 = 1 << 26;
pub(crate) const NOTIFY: u32 = 1 << 27;
pub(crate) const PROVIDE: u32 = 1 << 28;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Message {
    Caps { flags: u32, max_text: u32 },
    Notify { text: bool },
    Request { text: bool },
    Peek,
    Provide(Option<String>),
    Unsupported,
}

fn client_cut_text(flags: u32, data: &[u8]) -> Vec<u8> {
    let length = 4 + data.len();
    debug_assert!(length <= MAX_PAYLOAD);
    let mut packet = Vec::with_capacity(8 + length);
    packet.extend_from_slice(&[6, 0, 0, 0]);
    packet.extend_from_slice(&(-(length as i32)).to_be_bytes());
    packet.extend_from_slice(&flags.to_be_bytes());
    packet.extend_from_slice(data);
    packet
}

pub(crate) fn caps() -> Vec<u8> {
    // Require NOTIFY before unsolicited transfers, as recommended by rfbproto.
    client_cut_text(CAPS | REQUEST | PEEK | NOTIFY | PROVIDE | TEXT, &[0; 4])
}

pub(crate) fn notify(text: bool) -> Vec<u8> {
    client_cut_text(NOTIFY | if text { TEXT } else { 0 }, &[])
}

pub(crate) fn request() -> Vec<u8> {
    client_cut_text(REQUEST | TEXT, &[])
}

pub(crate) fn peek() -> Vec<u8> {
    client_cut_text(PEEK, &[])
}

/// UTF-8 byte length after CRLF conversion, including the trailing NUL.
pub(crate) fn text_size(text: &str) -> usize {
    // Each lone CR or LF grows by one byte. CRLF pairs are already complete.
    let line_breaks = text.matches(['\r', '\n']).count();
    text.len() + 1 + line_breaks - 2 * text.matches("\r\n").count()
}

pub(crate) fn provide(text: &str) -> Result<Vec<u8>, &'static str> {
    // Reserve four bytes for the format size and one for the terminating NUL.
    if text.len() > MAX_PAYLOAD - 5 {
        return Err(TOO_LARGE);
    }
    let size = text_size(text);
    if size > MAX_PAYLOAD - 4 {
        return Err(TOO_LARGE);
    }
    let mut bytes = text.bytes().peekable();
    let mut wire = Vec::with_capacity(size);
    while let Some(byte) = bytes.next() {
        match byte {
            0 => return Err(INVALID_TEXT),
            b'\r' | b'\n' => {
                if byte == b'\r' {
                    bytes.next_if_eq(&b'\n');
                }
                wire.extend_from_slice(b"\r\n");
            }
            _ => wire.push(byte),
        }
    }
    wire.push(0);
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    encoder
        .write_all(&(wire.len() as u32).to_be_bytes())
        .and_then(|()| encoder.write_all(&wire))
        .map_err(|_| "Could not compress clipboard data.")?;
    let compressed = encoder
        .finish()
        .map_err(|_| "Could not compress clipboard data.")?;
    if compressed.len() > MAX_PAYLOAD - 4 {
        return Err(TOO_LARGE);
    }
    Ok(client_cut_text(PROVIDE | TEXT, &compressed))
}

/// Decode the entire payload following the negative ServerCutText length.
pub(crate) fn decode(payload: &[u8]) -> Result<Message, &'static str> {
    if payload.len() > MAX_PAYLOAD {
        return Err(TOO_LARGE);
    }
    let (header, data) = payload.split_first_chunk::<4>().ok_or(INVALID)?;
    let flags = u32::from_be_bytes(*header);
    let formats = flags & FORMATS;
    let text = formats & TEXT != 0;
    if flags & CAPS != 0 {
        // Each set format bit has one size in ascending bit order. Text is bit 0.
        if data.len() != formats.count_ones() as usize * 4 {
            return Err(INVALID);
        }
        let max_text = if text {
            u32::from_be_bytes(*data.first_chunk::<4>().ok_or(INVALID)?)
        } else {
            0
        };
        return Ok(Message::Caps { flags, max_text });
    }
    match flags & ACTIONS {
        PROVIDE => decode_formats(formats, data).map(Message::Provide),
        NOTIFY if data.is_empty() => Ok(Message::Notify { text }),
        REQUEST if data.is_empty() => Ok(Message::Request { text }),
        PEEK if data.is_empty() => Ok(Message::Peek),
        NOTIFY | REQUEST | PEEK => Err(INVALID),
        action if action.count_ones() == 1 => Ok(Message::Unsupported),
        _ => Err(INVALID),
    }
}

fn decode_formats(formats: u32, compressed: &[u8]) -> Result<Option<String>, &'static str> {
    let inflated = inflate(compressed)?;
    let mut remaining = inflated.as_slice();
    let mut text = None;
    for bit in 0..16 {
        if formats & (1 << bit) == 0 {
            continue;
        }
        let (size, data) = remaining.split_first_chunk::<4>().ok_or(INVALID)?;
        let length = u32::from_be_bytes(*size) as usize;
        let (value, rest) = data.split_at_checked(length).ok_or(INVALID)?;
        remaining = rest;
        if bit == 0 {
            // QEMU forwards the exact bytes from its clipboard provider, which
            // may omit the terminator. Accept those but never truncate at NUL.
            let value = value.strip_suffix(&[0]).unwrap_or(value);
            if value.contains(&0) {
                return Err(INVALID_TEXT);
            }
            let utf8 = std::str::from_utf8(value).map_err(|_| INVALID_TEXT)?;
            text = Some(utf8.replace("\r\n", "\n").replace('\r', "\n"));
        }
    }
    if !remaining.is_empty() {
        return Err(INVALID);
    }
    Ok(text)
}

fn inflate(input: &[u8]) -> Result<Vec<u8>, &'static str> {
    let mut decoder = Decompress::new(true);
    let mut result = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        let start = decoder.total_in() as usize;
        let status = decoder
            .decompress(&input[start..], &mut chunk, FlushDecompress::None)
            .map_err(|_| INVALID)?;
        let produced = decoder.total_out() as usize - result.len();
        if result.len() + produced > MAX_PAYLOAD {
            return Err(TOO_LARGE);
        }
        result.extend_from_slice(&chunk[..produced]);
        let consumed = decoder.total_in() as usize;
        if status == Status::StreamEnd {
            return if consumed == input.len() {
                Ok(result)
            } else {
                Err(INVALID)
            };
        }
        if consumed == start && produced == 0 {
            // TigerVNC uses Z_SYNC_FLUSH instead of Z_FINISH. Only accept
            // that boundary after draining all output and all input.
            if consumed == input.len() && input.ends_with(&[0, 0, 0xff, 0xff]) {
                return Ok(result);
            }
            return Err(INVALID);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(packet: &[u8]) -> &[u8] {
        assert_eq!(&packet[..4], &[6, 0, 0, 0]);
        let length = i32::from_be_bytes(packet[4..8].try_into().unwrap());
        assert_eq!(length, -((packet.len() - 8) as i32));
        &packet[8..]
    }

    fn compressed(data: &[u8]) -> Vec<u8> {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn provided(formats: u32, raw: &[u8]) -> Result<Message, &'static str> {
        let packet = client_cut_text(PROVIDE | formats, &compressed(raw));
        decode(payload(&packet))
    }

    #[test]
    fn capabilities_include_a_size_for_each_format_in_bit_order() {
        assert_eq!(payload(&caps()), &[0x1f, 0, 0, 1, 0, 0, 0, 0]);
        // QEMU advertises text with no unsolicited sends and no peek.
        assert_eq!(
            decode(&[0x1b, 0, 0, 1, 0, 0, 0, 0]),
            Ok(Message::Caps {
                flags: CAPS | REQUEST | NOTIFY | PROVIDE | TEXT,
                max_text: 0
            })
        );
        let flags = CAPS | REQUEST | TEXT | 4 | 0x8000;
        let packet = client_cut_text(flags, &[0, 1, 0, 2, 0, 0, 0, 10, 0, 0, 0, 0]);
        assert_eq!(
            decode(payload(&packet)),
            Ok(Message::Caps {
                flags,
                max_text: 65538
            })
        );
        assert!(decode(&packet[8..packet.len() - 4]).is_err());
        assert!(decode(&[1, 0, 0, 0, 0, 0, 0, 1]).is_err());
    }

    #[test]
    fn control_messages_have_just_one_action_and_no_data() {
        assert_eq!(request(), [6, 0, 0, 0, 255, 255, 255, 252, 2, 0, 0, 1]);
        assert_eq!(
            decode(payload(&request())),
            Ok(Message::Request { text: true })
        );
        assert_eq!(decode(payload(&peek())), Ok(Message::Peek));
        for text in [true, false] {
            assert_eq!(decode(payload(&notify(text))), Ok(Message::Notify { text }));
        }
        assert_eq!(decode(&[2, 0, 0, 4]), Ok(Message::Request { text: false }));
        assert_eq!(decode(&[0x20, 0, 0, 0]), Ok(Message::Unsupported));
        assert!(decode(&[8, 0, 0]).is_err());
        assert!(decode(&[10, 0, 0, 1]).is_err());
        assert!(decode(&[8, 0, 0, 1, 0]).is_err());
    }

    #[test]
    fn sends_utf8_crlf_and_a_counted_terminator() {
        let text = "中文🙂\r\nA\nB\rC";
        let packet = provide(text).unwrap();
        let data = payload(&packet);
        assert_eq!(&data[..4], &[0x10, 0, 0, 1]);
        let raw = inflate(&data[4..]).unwrap();
        let expected = "中文🙂\r\nA\r\nB\r\nC\0".as_bytes();
        assert_eq!(text_size(text), expected.len());
        assert_eq!(&raw[..4], &(expected.len() as u32).to_be_bytes());
        assert_eq!(&raw[4..], expected);
        assert_eq!(
            decode(data),
            Ok(Message::Provide(Some("中文🙂\nA\nB\nC".into())))
        );
        assert_eq!(
            decode(payload(&provide("").unwrap())),
            Ok(Message::Provide(Some(String::new())))
        );
        assert!(provide("a\0b").is_err());
    }

    #[test]
    fn consumes_other_formats_without_interpreting_their_contents_as_text() {
        let mixed = b"\0\0\0\x03ok\0\0\0\0\x02\xff\xfe\0\0\0\0";
        assert_eq!(
            provided(TEXT | 4 | 0x8000, mixed),
            Ok(Message::Provide(Some("ok".into())))
        );
        assert!(provided(TEXT | 4, mixed).is_err());
        assert!(provided(TEXT | 4 | 0x8000, &mixed[..mixed.len() - 1]).is_err());
        assert_eq!(provided(4, b"\0\0\0\x01\xff"), Ok(Message::Provide(None)));
        assert!(provided(TEXT, &[255; 4]).is_err());
        assert!(provided(TEXT, b"\0\0\0\x03a\0b").is_err());
        assert!(provided(TEXT, b"\0\0\0\x02\xff\0").is_err());
        // A QEMU provider may give the exact string without a NUL.
        assert_eq!(
            provided(TEXT, b"\0\0\0\x02ok"),
            Ok(Message::Provide(Some("ok".into())))
        );
    }

    #[test]
    fn handles_tigervnc_sync_flush_but_rejects_incomplete_or_extra_data() {
        let raw = b"\0\0\0\x03ok\0";
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(raw).unwrap();
        encoder.flush().unwrap();
        let sync = encoder.get_ref().as_slice();
        assert!(sync.ends_with(&[0, 0, 255, 255]));
        assert_eq!(inflate(sync).unwrap(), raw);
        assert!(inflate(&sync[..sync.len() - 1]).is_err());
        let mut complete = compressed(raw);
        assert!(inflate(&complete[..complete.len() - 1]).is_err());
        complete.push(0);
        assert!(inflate(&complete).is_err());
        assert!(inflate(&[1, 2, 3, 4]).is_err());
    }

    #[test]
    fn limits_wire_size_and_total_inflated_size_independently() {
        assert_eq!(decode(&vec![0; MAX_PAYLOAD + 1]), Err(TOO_LARGE));
        assert_eq!(provide(&"\n".repeat(MAX_PAYLOAD / 2)), Err(TOO_LARGE));
        let text = "a".repeat(MAX_PAYLOAD - 5);
        let packet = provide(&text).unwrap();
        assert_eq!(decode(payload(&packet)), Ok(Message::Provide(Some(text))));
        assert_eq!(
            inflate(&compressed(&vec![0; MAX_PAYLOAD + 1])),
            Err(TOO_LARGE)
        );
    }
}
