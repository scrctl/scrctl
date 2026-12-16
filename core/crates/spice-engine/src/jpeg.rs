use super::{Error, Result};
use std::io::Cursor;
use zune_jpeg::{
    JpegDecoder,
    zune_core::{colorspace::ColorSpace, options::DecoderOptions},
};

pub(super) fn decode(data: &[u8], width: usize, height: usize) -> Result<Vec<u8>> {
    // Do not allocate a full JPEG image before validating its dimensions
    // against the bounded SPICE descriptor.
    let options = DecoderOptions::default()
        .set_max_width(width)
        .set_max_height(height)
        .set_strict_mode(true)
        .jpeg_set_out_colorspace(ColorSpace::BGRA);
    let mut decoder = JpegDecoder::new_with_options(Cursor::new(data), options);
    decoder.decode_headers().map_err(|_| Error::Protocol)?;
    let info = decoder.info().ok_or(Error::Protocol)?;
    if usize::from(info.width) != width || usize::from(info.height) != height {
        return Err(Error::Protocol);
    }
    let pixels = decoder.decode().map_err(|_| Error::Protocol)?;
    if pixels.len() == width * height {
        return Ok(pixels.into_iter().flat_map(|v| [v, v, v, 255]).collect());
    }
    if pixels.len() != width * height * 4 {
        return Err(Error::Protocol);
    }
    Ok(pixels)
}

// SPICE's MJPEG encoder forces a full table set only in its first frame.
// Keep four quantization tables and four Huffman tables per class per stream.
// A table slot is at most 277 bytes including its marker and length.
#[derive(Default)]
pub(super) struct Tables {
    slots: [Vec<u8>; 12],
}

impl Tables {
    pub(super) fn frame<'a>(&mut self, data: &'a [u8]) -> Result<std::borrow::Cow<'a, [u8]>> {
        use std::borrow::Cow;
        let mut input = data.strip_prefix(&[0xff, 0xd8]).ok_or(Error::Protocol)?;
        let mut present = [false; 12];
        loop {
            if input.first() != Some(&0xff) {
                return Err(Error::Protocol);
            }
            while input.first() == Some(&0xff) {
                input = &input[1..];
            }
            let &[marker, hi, lo] = input.first_chunk::<3>().ok_or(Error::Protocol)?;
            let len = usize::from(u16::from_be_bytes([hi, lo]));
            let (segment, rest) = input[1..].split_at_checked(len).ok_or(Error::Protocol)?;
            let mut body = segment.get(2..).ok_or(Error::Protocol)?;
            input = rest;
            match marker {
                0xda => break, // Start of scan. Do not parse entropy-coded data.
                0xc4 | 0xdb if !body.is_empty() => (),
                0xc4 | 0xdb | 0xd8 | 0xd9 | 0 => return Err(Error::Protocol),
                _ => continue,
            }
            while !body.is_empty() {
                let id = usize::from(body[0] & 15);
                let kind = usize::from(body[0] >> 4);
                if id > 3 || kind > 1 {
                    return Err(Error::Protocol);
                }
                let (slot, size) = if marker == 0xdb {
                    (id, 1 + 64 * (kind + 1))
                } else {
                    let lengths = body.get(1..17).ok_or(Error::Protocol)?;
                    let count: usize = lengths.iter().map(|&v| usize::from(v)).sum();
                    if count > 256 {
                        return Err(Error::Protocol);
                    }
                    (4 + 4 * kind + id, 17 + count)
                };
                let (table, rest) = body.split_at_checked(size).ok_or(Error::Protocol)?;
                let buf = &mut self.slots[slot];
                buf.clear();
                buf.extend([0xff, marker]);
                buf.extend(((size + 2) as u16).to_be_bytes());
                buf.extend(table);
                present[slot] = true;
                body = rest;
            }
        }
        let missing = self
            .slots
            .iter()
            .zip(present)
            .filter_map(|(buf, sent)| (!sent && !buf.is_empty()).then_some(buf));
        let n: usize = missing.clone().map(Vec::len).sum();
        if n == 0 {
            return Ok(Cow::Borrowed(data));
        }
        let mut frame = Vec::with_capacity(data.len() + n);
        frame.extend(&data[..2]);
        for table in missing {
            frame.extend_from_slice(table);
        }
        frame.extend(&data[2..]);
        Ok(Cow::Owned(frame))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn jpeg_channels_and_descriptor() {
        let image = include_bytes!("../../rfb-codec/src/testdata/tiny.jpg");
        let expected = JpegDecoder::new(Cursor::new(&image[..])).decode().unwrap();
        let actual = decode(image, 8, 8).unwrap();
        assert_eq!(actual.len(), 256);
        for (px, rgb) in actual
            .as_chunks::<4>()
            .0
            .iter()
            .zip(expected.as_chunks::<3>().0.iter())
        {
            assert_eq!(*px, [rgb[2], rgb[1], rgb[0], 255]);
        }
        assert!(decode(image, 9, 8).is_err());
        assert!(decode(image, 7, 8).is_err());
        assert!(decode(&image[..10], 8, 8).is_err());
    }
}
