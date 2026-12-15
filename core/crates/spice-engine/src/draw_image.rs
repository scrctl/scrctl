use super::{Error, Result, bounds, jpeg, lz, quic, small, u16_at, u32_at};
use std::{borrow::Cow, collections::HashMap};

const BITMAP: u8 = 0;
const QUIC: u8 = 1;
const LZ_PLT: u8 = 100;
const LZ_RGB: u8 = 101;
const GLZ_RGB: u8 = 102;
const JPEG: u8 = 105;
const ZLIB_GLZ_RGB: u8 = 107;
const JPEG_ALPHA: u8 = 108;
const LZ4: u8 = 109;

#[derive(Default)]
pub(super) struct Images {
    lz: lz::Decoder,
    palettes: HashMap<u64, Vec<u32>>,
}

pub(super) struct Image<'a> {
    pub width: u16,
    pub height: u16,
    pub bytes: usize,
    pub stride: usize,
    pub flip: bool,
    pub alpha: bool,
    pub data: Cow<'a, [u8]>,
}

fn id(b: &[u8], at: usize) -> Result<u64> {
    let bytes = b.get(at..at + 8).ok_or(Error::Protocol)?;
    Ok(u64::from_le_bytes(
        bytes.try_into().map_err(|_| Error::Protocol)?,
    ))
}

fn payload(input: &[u8], length_at: usize) -> Result<&[u8]> {
    let n = u32_at(input, length_at)? as usize;
    input[length_at + 4..].get(..n).ok_or(Error::Protocol)
}

/// SPICE uses a chain of raw LZ4 blocks, each containing whole scanlines.
/// The block length is big endian even though the image descriptor is LE.
fn lz4_image(data: &[u8], width: u16, height: u16) -> Result<Image<'static>> {
    let [top @ 0..=1, format @ 6..=9, blocks @ ..] = data else {
        return Err(Error::Protocol);
    };
    let mut input = blocks;
    let bytes = usize::from((*format - 4).min(4));
    let stride = usize::from(width) * bytes;
    let mut raw = vec![0; stride * usize::from(height)];
    let mut written = 0;
    while !input.is_empty() {
        let (len, rest) = input.split_first_chunk::<4>().ok_or(Error::Protocol)?;
        let (block, tail) = rest
            .split_at_checked(u32::from_be_bytes(*len) as usize)
            .ok_or(Error::Protocol)?;
        if block.is_empty() || written == raw.len() {
            return Err(Error::Protocol);
        }
        let (head, out) = raw.split_at_mut(written);
        let dict = &head[written.saturating_sub(65536)..];
        let decoded = lz4_flex::block::decompress_into_with_dict(block, out, dict)
            .map_err(|_| Error::Protocol)?;
        if decoded == 0 || !decoded.is_multiple_of(stride) {
            return Err(Error::Protocol);
        }
        written += decoded;
        input = tail;
    }
    if written != raw.len() {
        return Err(Error::Protocol);
    }
    if bytes == 2 {
        raw = raw
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|v| xrgb1555(u16::from_le_bytes(*v)))
            .collect();
    }
    let bytes = if bytes == 2 { 4 } else { bytes };
    Ok(Image {
        width,
        height,
        bytes,
        stride: usize::from(width) * bytes,
        flip: *top == 0,
        alpha: *format == 9,
        data: Cow::Owned(raw),
    })
}

fn xrgb1555(v: u16) -> [u8; 4] {
    let expand = |v: u16| {
        let c = (v & 31) as u8;
        (c << 3) | (c >> 2)
    };
    [expand(v), expand(v >> 5), expand(v >> 10), 255]
}

impl Images {
    pub(super) fn invalidate(&mut self, msg: u16, b: &[u8]) -> Result<()> {
        match msg {
            103 | 108 => self.palettes.clear(),
            107 => {
                self.palettes.remove(&id(b, 0)?);
            }
            _ => (),
        }
        Ok(())
    }

    pub(super) fn decode<'a>(&mut self, b: &'a [u8], ptr: usize) -> Result<Image<'a>> {
        let image = b.get(ptr..).ok_or(Error::Protocol)?;
        let kind = *image.get(8).ok_or(Error::Protocol)?;
        let iw = small(image, 10)?;
        let ih = small(image, 14)?;
        bounds(iw, ih)?;
        let width = usize::from(iw);
        let height = usize::from(ih);
        let body = &image[18..];
        let mut alpha = false;
        let pixels = match kind {
            BITMAP => return self.bitmap(b, body, iw, ih),
            LZ4 => return lz4_image(payload(body, 0)?, iw, ih),
            QUIC => {
                let data = payload(body, 0)?;
                alpha = u32_at(data, 8)? == 5;
                quic::decode(data, width, height)?
            }
            LZ_PLT => {
                let n = u32_at(body, 1)? as usize;
                let flags = body[0];
                if flags & !7 != 0 || flags & 3 == 3 {
                    return Err(Error::Protocol);
                }
                let offset = if flags & 2 != 0 { 13 } else { 9 };
                let data = body
                    .get(offset..)
                    .and_then(|v| v.get(..n))
                    .ok_or(Error::Protocol)?;
                let palette = self.palette(b, flags, &body[5..])?;
                self.lz.decode_palette(data, width, height, &palette)?
            }
            LZ_RGB | GLZ_RGB => {
                // The LZ decoder normalizes XRGB alpha to 255 in both formats.
                alpha = true;
                self.lz.decode(kind, payload(body, 0)?, width, height)?
            }
            ZLIB_GLZ_RGB => {
                let compressed = payload(body, 4)?;
                let mut stream = Vec::with_capacity(4 + compressed.len());
                stream.extend_from_slice(&body[..4]);
                stream.extend_from_slice(compressed);
                alpha = true;
                self.lz.decode(kind, &stream, width, height)?
            }
            JPEG => jpeg::decode(payload(body, 0)?, width, height)?,
            JPEG_ALPHA => {
                let jpeg_size = u32_at(body, 1)? as usize;
                let data = payload(body, 5)?;
                let (color, mask) = data.split_at_checked(jpeg_size).ok_or(Error::Protocol)?;
                // The outer flag describes the LZ plane. The JPEG is always
                // decoded top down, independently of the mask's encoded order.
                if body[0] > 1 || mask.get(24..28) != Some(&[0, 0, 0, body[0]][..]) {
                    return Err(Error::Protocol);
                }
                let mut pixels = jpeg::decode(color, width, height)?;
                let opacity = self.lz.decode_alpha(mask, width, height)?;
                if opacity.len() != pixels.len() {
                    return Err(Error::Protocol);
                }
                for (px, a) in pixels
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(opacity.as_chunks::<4>().0.iter())
                {
                    px[3] = a[3];
                }
                alpha = true;
                pixels
            }
            _ => return Err(Error::Encoding(kind)),
        };
        if pixels.len() != width * height * 4 {
            return Err(Error::Protocol);
        }
        Ok(Image {
            width: iw,
            height: ih,
            bytes: 4,
            stride: width * 4,
            flip: false,
            alpha,
            data: Cow::Owned(pixels),
        })
    }

    fn palette(&mut self, b: &[u8], flags: u8, field: &[u8]) -> Result<Vec<u32>> {
        if flags & 2 != 0 {
            return self
                .palettes
                .get(&id(field, 0)?)
                .cloned()
                .ok_or(Error::Protocol);
        }
        let ptr = u32_at(field, 0)? as usize;
        if ptr == 0 {
            return Err(Error::Protocol);
        }
        let p = b.get(ptr..).ok_or(Error::Protocol)?;
        let key = id(p, 0)?;
        let count = usize::from(u16_at(p, 8)?);
        if !(1..=256).contains(&count) {
            return Err(Error::Protocol);
        }
        let entries = (0..count)
            .map(|n| u32_at(p, 10 + 4 * n))
            .collect::<Result<Vec<_>>>()?;
        if flags & 1 != 0 {
            if self.palettes.len() >= 256 && !self.palettes.contains_key(&key) {
                return Err(Error::Protocol);
            }
            self.palettes.insert(key, entries.clone());
        }
        Ok(entries)
    }

    fn bitmap<'a>(&mut self, b: &[u8], body: &'a [u8], iw: u16, ih: u16) -> Result<Image<'a>> {
        if small(body, 2)? != iw || small(body, 6)? != ih {
            return Err(Error::Protocol);
        }
        let (width, height) = (usize::from(iw), usize::from(ih));
        let (format, flags) = (body[0], body[1]);
        if flags & !7 != 0 || flags & 3 == 3 {
            return Err(Error::Protocol);
        }
        let bits = match format {
            1 | 2 => 1,
            3 | 4 => 4,
            5 => 8,
            6 => 16,
            7 => 24,
            8 | 9 => 32,
            _ => return Err(Error::Encoding(BITMAP)),
        };
        let stride = u32_at(body, 10)? as usize;
        let start = if flags & 2 != 0 { 22 } else { 18 };
        let raw = body.get(start..).ok_or(Error::Protocol)?;
        if stride < (width * bits).div_ceil(8) || stride > raw.len() / height {
            return Err(Error::Protocol);
        }
        let flip = flags & 4 == 0;
        if format >= 7 {
            return Ok(Image {
                width: iw,
                height: ih,
                bytes: bits / 8,
                stride,
                flip,
                alpha: format == 9,
                data: Cow::Borrowed(&raw[..stride * height]),
            });
        }
        let palette = if format == 6 {
            Vec::new()
        } else {
            self.palette(b, flags, &body[14..])?
        };
        let mut data = Vec::with_capacity(width * height * 4);
        for row in raw.chunks_exact(stride).take(height) {
            for x in 0..width {
                let mut color = if format == 6 {
                    // SPICE_BITMAP_FMT_16BIT is xRGB1555.
                    xrgb1555(u16_at(row, x * 2)?)
                } else {
                    let offset = x * bits;
                    let shift = if matches!(format, 2 | 4) {
                        8 - bits - offset % 8
                    } else {
                        offset % 8
                    };
                    let index = (usize::from(row[offset / 8]) >> shift) & ((1 << bits) - 1);
                    palette.get(index).ok_or(Error::Protocol)?.to_le_bytes()
                };
                color[3] = 255;
                data.extend_from_slice(&color);
            }
        }
        Ok(Image {
            width: iw,
            height: ih,
            bytes: 4,
            stride: width * 4,
            flip,
            alpha: false,
            data: Cow::Owned(data),
        })
    }
}
