//! Bounded SPICE LZ/GLZ decoding. Dictionary entries retain encoded row order.
use crate::{Error, Result};
use std::{collections::BTreeMap, io::Read};
const MAX_PIXELS: usize = 16_777_216;
const MAX_WINDOW: usize = 128 * 1024 * 1024;
const MAX_STREAM: usize = 128 * 1024 * 1024;
#[derive(Default)]
pub(super) struct Decoder {
    images: BTreeMap<u64, Vec<u8>>,
    bytes: usize,
}
struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}
impl Reader<'_> {
    fn byte(&mut self) -> Result<u8> {
        let b = *self.data.get(self.pos).ok_or(Error::Protocol)?;
        self.pos += 1;
        Ok(b)
    }
    fn be32(&mut self) -> Result<u32> {
        let mut v = 0;
        for _ in 0..4 {
            v = v << 8 | u32::from(self.byte()?);
        }
        Ok(v)
    }
    fn be64(&mut self) -> Result<u64> {
        Ok(u64::from(self.be32()?) << 32 | u64::from(self.be32()?))
    }
}
impl Decoder {
    pub(super) fn decode(
        &mut self,
        kind: u8,
        data: &[u8],
        width: usize,
        height: usize,
    ) -> Result<Vec<u8>> {
        match kind {
            101 => self.stream(data, width, height, false, false),
            102 => self.stream(data, width, height, true, false),
            107 => {
                let n = u32::from_le_bytes(
                    data.get(..4)
                        .ok_or(Error::Protocol)?
                        .try_into()
                        .map_err(|_| Error::Protocol)?,
                ) as usize;
                if n == 0 || n > MAX_STREAM {
                    return Err(Error::Protocol);
                }
                let src = &data[4..];
                let mut z = flate2::read::ZlibDecoder::new(src);
                let mut raw = Vec::new();
                (&mut z)
                    .take((n + 1) as u64)
                    .read_to_end(&mut raw)
                    .map_err(|_| Error::Protocol)?;
                if raw.len() != n || z.total_in() != src.len() as u64 {
                    return Err(Error::Protocol);
                }
                self.stream(&raw, width, height, true, false)
            }
            _ => Err(Error::Encoding(kind)),
        }
    }
    pub(super) fn decode_alpha(
        &mut self,
        data: &[u8],
        width: usize,
        height: usize,
    ) -> Result<Vec<u8>> {
        self.stream(data, width, height, false, true)
    }
    fn stream(
        &mut self,
        data: &[u8],
        width: usize,
        height: usize,
        global: bool,
        alpha_only: bool,
    ) -> Result<Vec<u8>> {
        let count = width
            .checked_mul(height)
            .filter(|&n| n > 0 && n <= MAX_PIXELS)
            .ok_or(Error::Protocol)?;
        let mut r = Reader { data, pos: 0 };
        if r.be32()? != 0x2020_5a4c || r.be32()? != 0x0001_0001 {
            return Err(Error::Protocol);
        }
        let (ty, top) = if global {
            let f = r.byte()?;
            if f & 0xe0 != 0 {
                return Err(Error::Protocol);
            }
            (u32::from(f & 15), f & 16 != 0)
        } else {
            let t = r.be32()?;
            let w = r.be32()? as usize;
            let h = r.be32()? as usize;
            let stride = r.be32()? as usize;
            let top = r.be32()?;
            if w != width
                || h != height
                || top > 1
                || stride != width.checked_mul(bpp(t)?).ok_or(Error::Protocol)?
            {
                return Err(Error::Protocol);
            }
            (t, top != 0)
        };
        if global {
            let w = r.be32()? as usize;
            let h = r.be32()? as usize;
            let stride = r.be32()? as usize;
            if w != width
                || h != height
                || stride != width.checked_mul(bpp(ty)?).ok_or(Error::Protocol)?
            {
                return Err(Error::Protocol);
            }
        }
        if alpha_only != (ty == 10) || (!alpha_only && !matches!(ty, 6..=9)) {
            return Err(Error::Protocol);
        }
        let (id, head) = if global {
            let id = r.be64()?;
            let head = id
                .checked_sub(u64::from(r.be32()?))
                .ok_or(Error::Protocol)?;
            if self
                .images
                .keys()
                .next_back()
                .is_some_and(|&last| id <= last)
            {
                return Err(Error::Protocol);
            }
            (id, head)
        } else {
            (0, 0)
        };
        let mut pixels = vec![0u8; count * 4];
        if alpha_only {
            self.plane(&mut r, &mut pixels, ty, true, global, id)?;
        } else {
            self.plane(&mut r, &mut pixels, ty, false, global, id)?;
            if ty == 9 {
                self.plane(&mut r, &mut pixels, ty, true, global, id)?;
            } else {
                for p in pixels.as_chunks_mut::<4>().0.iter_mut() {
                    p[3] = 255;
                }
            }
        }
        if r.pos != data.len() {
            return Err(Error::Protocol);
        }
        if global {
            let removed: Vec<_> = self.images.range(..head).map(|(&i, _)| i).collect();
            let retained = self.bytes - removed.iter().map(|i| self.images[i].len()).sum::<usize>();
            if retained
                .checked_add(pixels.len())
                .filter(|&n| n <= MAX_WINDOW)
                .is_none()
            {
                return Err(Error::Protocol);
            }
            for i in removed {
                if let Some(p) = self.images.remove(&i) {
                    self.bytes -= p.len();
                }
            }
            self.bytes += pixels.len();
            self.images.insert(id, pixels.clone());
        }
        if !top {
            let row = width * 4;
            for y in 0..height / 2 {
                let (a, b) = pixels.split_at_mut((height - 1 - y) * row);
                a[y * row..(y + 1) * row].swap_with_slice(&mut b[..row]);
            }
        }
        Ok(pixels)
    }
    /// Decode an LZ_PLT stream with the palette supplied by the display cache.
    pub(super) fn decode_palette(
        &mut self,
        data: &[u8],
        width: usize,
        height: usize,
        palette: &[u32],
    ) -> Result<Vec<u8>> {
        let count = width
            .checked_mul(height)
            .filter(|&n| n > 0 && n <= MAX_PIXELS)
            .ok_or(Error::Protocol)?;
        let mut r = Reader { data, pos: 0 };
        if r.be32()? != 0x2020_5a4c || r.be32()? != 0x0001_0001 {
            return Err(Error::Protocol);
        }
        let ty = r.be32()?;
        let w = r.be32()? as usize;
        let h = r.be32()? as usize;
        let stride = r.be32()? as usize;
        let top = r.be32()?;
        let per = match ty {
            1 | 2 => 8,
            3 | 4 => 2,
            5 => 1,
            _ => return Err(Error::Protocol),
        };
        if w != width
            || h != height
            || top > 1
            || stride != width.div_ceil(per)
            || palette.is_empty()
        {
            return Err(Error::Protocol);
        }
        let packed_len = stride
            .checked_mul(height)
            .filter(|&n| n <= MAX_PIXELS)
            .ok_or(Error::Protocol)?;
        let mut packed = Vec::with_capacity(packed_len);
        while packed.len() < packed_len {
            let c = r.byte()?;
            if c < 32 {
                let n = usize::from(c) + 1;
                if n > packed_len - packed.len() {
                    return Err(Error::Protocol);
                }
                for _ in 0..n {
                    packed.push(r.byte()?);
                }
            } else {
                let mut n = usize::from(c >> 5) - 1;
                if n == 6 {
                    loop {
                        let x = usize::from(r.byte()?);
                        n = n.checked_add(x).ok_or(Error::Protocol)?;
                        if x != 255 {
                            break;
                        }
                    }
                }
                let high = usize::from(c & 31) << 8;
                let low = usize::from(r.byte()?);
                let mut off = high + low;
                if high == 31 << 8 && low == 255 {
                    off = (usize::from(r.byte()?) << 8) + usize::from(r.byte()?) + 8191;
                }
                off += 1;
                n = n.checked_add(3).ok_or(Error::Protocol)?;
                if off > packed.len() || n > packed_len - packed.len() {
                    return Err(Error::Protocol);
                }
                for _ in 0..n {
                    packed.push(packed[packed.len() - off]);
                }
            }
        }
        if r.pos != data.len() {
            return Err(Error::Protocol);
        }
        let mut out = vec![0u8; count * 4];
        for y in 0..height {
            for x in 0..width {
                let b = packed[y * stride + x / per];
                let index = match ty {
                    1 => (b >> (x % 8)) & 1,
                    2 => (b >> (7 - x % 8)) & 1,
                    3 => (b >> ((x % 2) * 4)) & 15,
                    4 => (b >> ((1 - x % 2) * 4)) & 15,
                    5 => b,
                    _ => unreachable!(),
                };
                let color = *palette.get(index as usize).ok_or(Error::Protocol)?;
                let row = if top != 0 { y } else { height - 1 - y };
                let p = &mut out[(row * width + x) * 4..][..4];
                p.copy_from_slice(&[color as u8, (color >> 8) as u8, (color >> 16) as u8, 255]);
            }
        }
        Ok(out)
    }
    fn plane(
        &self,
        r: &mut Reader<'_>,
        dst: &mut [u8],
        ty: u32,
        alpha: bool,
        global: bool,
        image_id: u64,
    ) -> Result<()> {
        let count = dst.len() / 4;
        let mut pos = 0;
        while pos < count {
            let c = r.byte()?;
            if c < 32 {
                let n = usize::from(c) + 1;
                if n > count - pos {
                    return Err(Error::Protocol);
                }
                for i in pos..pos + n {
                    let p = &mut dst[i * 4..i * 4 + 4];
                    if alpha {
                        p[3] = r.byte()?;
                    } else if ty == 6 {
                        let v = u16::from(r.byte()?) << 8 | u16::from(r.byte()?);
                        let (red, green, blue) = ((v >> 10) & 31, (v >> 5) & 31, v & 31);
                        p[0] = ((blue << 3) | (blue >> 2)) as u8;
                        p[1] = ((green << 3) | (green >> 2)) as u8;
                        p[2] = ((red << 3) | (red >> 2)) as u8;
                    } else {
                        p[0] = r.byte()?;
                        p[1] = r.byte()?;
                        p[2] = r.byte()?;
                    }
                }
                pos += n;
                continue;
            }
            let mut len = usize::from(c >> 5);
            let (pixel, distance) = if global {
                if len == 7 {
                    loop {
                        let n = usize::from(r.byte()?);
                        len = len.checked_add(n).ok_or(Error::Protocol)?;
                        if n != 255 {
                            break;
                        }
                    }
                }
                let mut pixel = usize::from(c & 15) | (usize::from(r.byte()?) << 4);
                let info = r.byte()?;
                let n = usize::from(info >> 6);
                let mut dist;
                if c & 16 == 0 {
                    dist = u64::from(info & 63);
                    for i in 0..n {
                        dist |= u64::from(r.byte()?) << (6 + i * 8);
                    }
                } else {
                    pixel |= usize::from(info & 31) << 12;
                    dist = 0;
                    for i in 0..n {
                        dist |= u64::from(r.byte()?) << (i * 8);
                    }
                    if info & 32 != 0 {
                        pixel |= usize::from(r.byte()?) << 17;
                    }
                }
                (pixel, dist)
            } else {
                len -= 1;
                if len == 6 {
                    loop {
                        let n = usize::from(r.byte()?);
                        len = len.checked_add(n).ok_or(Error::Protocol)?;
                        if n != 255 {
                            break;
                        }
                    }
                }
                let high = usize::from(c & 31) << 8;
                let low = usize::from(r.byte()?);
                let mut pixel = high + low;
                if high == 31 << 8 && low == 255 {
                    pixel = (usize::from(r.byte()?) << 8) + usize::from(r.byte()?) + 8191;
                }
                (pixel, 0)
            };
            len = len
                .checked_add(if global {
                    if alpha {
                        2
                    } else if ty == 6 {
                        1
                    } else {
                        0
                    }
                } else if alpha {
                    3
                } else if ty == 6 {
                    2
                } else {
                    1
                })
                .ok_or(Error::Protocol)?;
            if len > count - pos {
                return Err(Error::Protocol);
            }
            if distance == 0 {
                let offset = pixel.checked_add(1).ok_or(Error::Protocol)?;
                if offset > pos {
                    return Err(Error::Protocol);
                }
                for i in 0..len {
                    copy_pixel(dst, pos + i, pos + i - offset, alpha);
                }
            } else {
                let source = self
                    .images
                    .get(&image_id.checked_sub(distance).ok_or(Error::Protocol)?)
                    .ok_or(Error::Protocol)?;
                if pixel
                    .checked_add(len)
                    .and_then(|n| n.checked_mul(4))
                    .filter(|&n| n <= source.len())
                    .is_none()
                {
                    return Err(Error::Protocol);
                }
                for i in 0..len {
                    let a = (pos + i) * 4;
                    let b = (pixel + i) * 4;
                    if alpha {
                        dst[a + 3] = source[b + 3];
                    } else {
                        dst[a..a + 3].copy_from_slice(&source[b..b + 3]);
                    }
                }
            }
            pos += len;
        }
        Ok(())
    }
}
fn bpp(t: u32) -> Result<usize> {
    match t {
        6 => Ok(2),
        7 => Ok(3),
        8..=10 => Ok(4),
        _ => Err(Error::Protocol),
    }
}
fn copy_pixel(dst: &mut [u8], to: usize, from: usize, alpha: bool) {
    if alpha {
        dst[to * 4 + 3] = dst[from * 4 + 3];
    } else {
        for j in 0..3 {
            dst[to * 4 + j] = dst[from * 4 + j];
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn lz(ty: u32, w: u32, h: u32, top: u32, body: &[u8]) -> Vec<u8> {
        let stride = w * bpp(ty).unwrap() as u32;
        let mut v = Vec::new();
        for x in [0x20205a4c, 0x10001, ty, w, h, stride, top] {
            v.extend(x.to_be_bytes());
        }
        v.extend(body);
        v
    }
    fn glz(id: u64, head: u32, body: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend(0x20205a4cu32.to_be_bytes());
        v.extend(0x10001u32.to_be_bytes());
        v.push(0x18);
        for x in [3u32, 1, 12] {
            v.extend(x.to_be_bytes());
        }
        v.extend(id.to_be_bytes());
        v.extend(head.to_be_bytes());
        v.extend(body);
        v
    }
    #[test]
    fn lz_literals_and_overlap() {
        let mut d = Decoder::default();
        let data = lz(8, 4, 1, 1, &[0, 1, 2, 3, 0x60, 0]);
        assert_eq!(
            d.decode(101, &data, 4, 1).unwrap(),
            [1, 2, 3, 255].repeat(4)
        );
    }
    #[test]
    fn orientation_and_rgba() {
        let mut d = Decoder::default();
        let data = lz(9, 1, 2, 0, &[1, 1, 2, 3, 4, 5, 6, 1, 9, 10]);
        assert_eq!(
            d.decode(101, &data, 1, 2).unwrap(),
            [4, 5, 6, 10, 1, 2, 3, 9]
        );
    }
    #[test]
    fn alpha_plane() {
        let mut d = Decoder::default();
        let data = lz(10, 2, 1, 1, &[1, 25, 200]);
        assert_eq!(
            d.decode_alpha(&data, 2, 1).unwrap(),
            [0, 0, 0, 25, 0, 0, 0, 200]
        );
    }
    #[test]
    fn glz_other_image_and_window() {
        let mut d = Decoder::default();
        let first = glz(3, 0, &[2, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
        assert_eq!(
            d.decode(102, &first, 3, 1).unwrap(),
            [1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255]
        );
        let second = glz(4, 1, &[0, 10, 11, 12, 0x41, 0, 1]);
        assert_eq!(
            d.decode(102, &second, 3, 1).unwrap(),
            [10, 11, 12, 255, 4, 5, 6, 255, 7, 8, 9, 255]
        );
    }
    #[test]
    fn reject_bad_input_without_mutating_window() {
        let mut d = Decoder::default();
        for bad in [&[][..], &[0; 28][..]] {
            assert!(d.decode(101, bad, 1, 1).is_err());
        }
        let invalid = lz(8, 2, 1, 1, &[0x20, 0]);
        assert!(d.decode(101, &invalid, 2, 1).is_err());
        assert!(d.images.is_empty());
    }
    #[test]
    fn zlib_glz() {
        use std::io::Write;
        let raw = glz(1, 0, &[2, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        z.write_all(&raw).unwrap();
        let mut data = (raw.len() as u32).to_le_bytes().to_vec();
        data.extend(z.finish().unwrap());
        assert!(Decoder::default().decode(107, &data, 3, 1).is_ok());
        data[0] ^= 1;
        assert!(Decoder::default().decode(107, &data, 3, 1).is_err());
    }
    #[test]
    fn palette_packed_and_bounds() {
        let mut data = Vec::new();
        for v in [0x20205a4cu32, 0x10001, 2, 3, 1, 1, 1] {
            data.extend(v.to_be_bytes());
        }
        data.extend([0, 0b1010_0000]);
        let mut d = Decoder::default();
        assert_eq!(
            d.decode_palette(&data, 3, 1, &[0, 0xff00ff]).unwrap(),
            [255, 0, 255, 255, 0, 0, 0, 255, 255, 0, 255, 255]
        );
        assert!(d.decode_palette(&data, 3, 1, &[0]).is_err());
    }
}
