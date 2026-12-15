//! Rendering for the primary 32-bit surface. Validate the complete command
//! before touching the framebuffer, including clipped or empty draws.
use super::{Error, Framebuffer, Rect, Result, draw_image::Image, rect, small, u16_at, u32_at};

const PUT: u16 = 8;
const BLACK: u16 = 128;
const WHITE: u16 = 256;
const INVERT: u16 = 512;
const OPAQUE: u32 = 0xff00_0000;

#[derive(Clone, Copy)]
struct Rop {
    op: u16,
    inv_a: u32,
    inv_b: u32,
    inv_result: u32,
}

impl Rop {
    // ROPD gives each input an independent inversion bit. FILL reads
    // brush+destination, COPY reads image+destination, OPAQUE reads brush+image.
    fn new(desc: u16, a: u16, b: u16) -> Result<Self> {
        let op = desc & 0x3f8;
        if desc & !0x7ff != 0 || op.count_ones() != 1 {
            return Err(Error::Protocol);
        }
        let invert = |bit| if desc & bit != 0 { u32::MAX } else { 0 };
        Ok(Self {
            op,
            inv_a: invert(a),
            inv_b: invert(b),
            inv_result: invert(1024),
        })
    }
    fn apply(self, a: u32, b: u32) -> u32 {
        let x = a ^ self.inv_a;
        let y = b ^ self.inv_b;
        let result = match self.op {
            PUT => x,
            16 => x | y,
            32 => x & y,
            64 => x ^ y,
            BLACK => return 0,
            WHITE => return u32::MAX,
            INVERT => return !b,
            _ => unreachable!(),
        };
        result ^ self.inv_result
    }
}

enum Op {
    Copy,
    Raster(Rop),
    Opaque(u32, Rop),
    Ternary(u32, u8),
    Key(u32),
    Over(u8),
}

impl Op {
    fn raster(desc: u16, input: u16) -> Result<Self> {
        if desc == PUT {
            Ok(Self::Copy)
        } else {
            Ok(Self::Raster(Rop::new(desc, input, 4)?))
        }
    }
    fn write(&self, dest: &mut [u8; 4], src: u32) {
        let d = u32::from_le_bytes(*dest);
        let out = match *self {
            Self::Copy => src,
            Self::Raster(op) => op.apply(src, d),
            Self::Opaque(brush, op) => op.apply(brush, src),
            Self::Ternary(brush, code) => {
                // ROP3 truth-table index = (pattern << 2) | (source << 1) | destination.
                let mut out = 0;
                for bit in 0..8 {
                    if code & (1 << bit) != 0 {
                        let p = if bit & 4 != 0 { brush } else { !brush };
                        let s = if bit & 2 != 0 { src } else { !src };
                        let t = if bit & 1 != 0 { d } else { !d };
                        out |= p & s & t;
                    }
                }
                out
            }
            Self::Key(key) if (key ^ src) & !OPAQUE == 0 => return,
            Self::Key(_) => src,
            Self::Over(alpha) => {
                // SPICE ARGB channels are premultiplied. Apply the constant
                // opacity to source colors only once.
                let mul = |x: u8, y: u8| ((u32::from(x) * u32::from(y) + 127) / 255) as u8;
                let color = src.to_le_bytes();
                let inverse = 255 - mul(color[3], alpha);
                for i in 0..3 {
                    dest[i] = mul(color[i], alpha).saturating_add(mul(dest[i], inverse));
                }
                dest[3] = 255;
                return;
            }
        };
        *dest = (out | OPAQUE).to_le_bytes();
    }
}

enum Source<'a> {
    Solid(u32),
    Pixels(Image<'a>, Rect, bool),
}

impl Image<'_> {
    fn row(&self, x: u16, y: u16) -> &[u8] {
        let y = if self.flip { self.height - y - 1 } else { y };
        let offset = usize::from(y) * self.stride + usize::from(x) * self.bytes;
        &self.data[offset..]
    }
    fn pixel(&self, x: u16, y: u16) -> u32 {
        let data = self.row(x, y);
        u32::from_le_bytes([
            data[0],
            data[1],
            data[2],
            if self.alpha { data[3] } else { 255 },
        ])
    }

    fn sample(&self, src: Rect, dst: Rect, x: u16, y: u16, linear: bool) -> u32 {
        if src.width == dst.width && src.height == dst.height {
            return self.pixel(src.x + x, src.y + y);
        }
        // Transform pixel centers relative to the *unclipped* box. Clamp both
        // samples to src_area so that neighboring sprites cannot bleed in.
        let center = |i: u16, n: u16, size: u16| {
            ((2 * u64::from(i) + 1) * u64::from(n) * 128 / u64::from(size)) as u32
        };
        let u = center(x, src.width, dst.width);
        let v = center(y, src.height, dst.height);
        if !linear {
            return self.pixel(src.x + (u >> 8) as u16, src.y + (v >> 8) as u16);
        }
        let axis = |mid: u32, offset: u16, size: u16| {
            let t = mid.saturating_sub(128);
            let i = (t >> 8) as u16;
            (offset + i, offset + (i + 1).min(size - 1), t & 255)
        };
        let (x0, x1, wx) = axis(u, src.x, src.width);
        let (y0, y1, wy) = axis(v, src.y, src.height);
        let a = self.pixel(x0, y0).to_le_bytes();
        let b = self.pixel(x1, y0).to_le_bytes();
        let c = self.pixel(x0, y1).to_le_bytes();
        let d = self.pixel(x1, y1).to_le_bytes();
        u32::from_le_bytes(std::array::from_fn(|i| {
            let mix = |l, r| u32::from(l) * (256 - wx) + u32::from(r) * wx;
            ((mix(a[i], b[i]) * (256 - wy) + mix(c[i], d[i]) * wy + 32768) >> 16) as u8
        }))
    }
}

fn solid(b: &[u8], at: usize, id: u16) -> Result<u32> {
    if b.get(at) != Some(&1) {
        return Err(Error::Unsupported(id));
    }
    u32_at(b, at + 1)
}

fn no_mask(b: &[u8], at: usize, id: u16) -> Result<()> {
    if u32_at(b, at + 9)? != 0 {
        return Err(Error::Unsupported(id));
    }
    Ok(())
}

fn scale(b: &[u8], at: usize) -> Result<bool> {
    match b.get(at) {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(Error::Protocol),
    }
}

pub(super) fn paint(
    display: &mut super::Display,
    surface: u32,
    id: u16,
    b: &[u8],
    p: usize,
    dst: Rect,
    clips: &[Rect],
) -> Result<()> {
    let (source, op) = match id {
        104 => {
            let x = small(b, p)?;
            let y = small(b, p + 4)?;
            let snapshot =
                rfb_codec::copy_region_from(display.surface_mut(surface)?, Rect { x, y, ..dst })
                    .ok_or(Error::Protocol)?;
            let image = Image {
                width: dst.width,
                height: dst.height,
                stride: usize::from(dst.width) * 4,
                data: snapshot.into(),
                alpha: false,
                bytes: 4,
                flip: false,
            };
            (
                Source::Pixels(image, Rect { x: 0, y: 0, ..dst }, false),
                Op::Copy,
            )
        }
        302 => {
            let brush = solid(b, p, id)?;
            no_mask(b, p + 7, id)?;
            (Source::Solid(brush), Op::raster(u16_at(b, p + 5)?, 2)?)
        }
        306..=308 => {
            no_mask(b, p, id)?;
            let code = match id {
                306 => BLACK,
                307 => WHITE,
                _ => INVERT,
            };
            (Source::Solid(0), Op::raster(code, 2)?)
        }
        _ => {
            let (start, end, linear, op) = match id {
                303 => {
                    let brush = solid(b, p + 20, id)?;
                    let rop = Rop::new(u16_at(b, p + 25)?, 2, 1)?;
                    no_mask(b, p + 28, id)?;
                    (p, p + 41, scale(b, p + 27)?, Op::Opaque(brush, rop))
                }
                304 | 305 => {
                    no_mask(b, p + 23, id)?;
                    (
                        p,
                        p + 36,
                        scale(b, p + 22)?,
                        Op::raster(u16_at(b, p + 20)?, 1)?,
                    )
                }
                309 => {
                    let brush = solid(b, p + 20, id)?;
                    no_mask(b, p + 27, id)?;
                    (p, p + 40, scale(b, p + 26)?, Op::Ternary(brush, b[p + 25]))
                }
                312 => (p, p + 28, false, Op::Key(u32_at(b, p + 24)?)),
                313 => {
                    let flags = u16_at(b, p)?;
                    if flags & 0xfc != 0 {
                        return Err(Error::Protocol);
                    }
                    (p + 2, p + 22, false, Op::Over(b[p + 1]))
                }
                _ => return Err(Error::Unsupported(id)),
            };
            let ptr = u32_at(b, start)? as usize;
            if ptr < end {
                return Err(Error::Protocol);
            }
            let descriptor = b.get(ptr..).ok_or(Error::Protocol)?;
            if descriptor.get(8) == Some(&104) {
                let src = display.surface_mut(u32_at(descriptor, 18)?)?;
                let area = rect(b, start + 4, src.width(), src.height())?;
                // Snapshot only the requested source. A self-copy can overlap.
                let data = rfb_codec::copy_region_from(src, area).ok_or(Error::Protocol)?;
                let image = Image {
                    width: area.width,
                    height: area.height,
                    bytes: 4,
                    stride: usize::from(area.width) * 4,
                    flip: false,
                    alpha: false,
                    data: data.into(),
                };
                (
                    Source::Pixels(image, Rect { x: 0, y: 0, ..area }, linear),
                    op,
                )
            } else {
                let image = display.images.decode(b, ptr)?;
                let src = rect(b, start + 4, image.width, image.height)?;
                (Source::Pixels(image, src, linear), op)
            }
        }
    };
    blit(display.surface_mut(surface)?, source, op, dst, clips);
    Ok(())
}

pub(super) fn video(f: &mut Framebuffer, image: Image<'_>, src: Rect, dst: Rect, clips: &[Rect]) {
    blit(f, Source::Pixels(image, src, true), Op::Copy, dst, clips);
}

fn blit(f: &mut Framebuffer, source: Source<'_>, op: Op, dst: Rect, clips: &[Rect]) {
    // Clip rectangles represent a union. A pixel covered twice must not
    // receive XOR, inversion or alpha blending twice.
    let mut visited = if clips.len() > 1 && !matches!(op, Op::Copy) {
        vec![0u64; (usize::from(dst.width) * usize::from(dst.height)).div_ceil(64)]
    } else {
        Vec::new()
    };
    let width = usize::from(f.width());
    for area in clips {
        let dx = area.x - dst.x;
        for y in area.y..area.y + area.height {
            let dy = y - dst.y;
            let start = (usize::from(y) * width + usize::from(area.x)) * 4;
            let row = &mut f.pixels_mut()[start..start + usize::from(area.width) * 4];
            let row = row.as_chunks_mut::<4>().0;
            // Plain bitmap copies dominate the uncompressed path.
            if matches!(op, Op::Copy) {
                match &source {
                    Source::Solid(c) => {
                        row.fill((*c | OPAQUE).to_le_bytes());
                        continue;
                    }
                    Source::Pixels(img, src, _)
                        if src.width == dst.width && src.height == dst.height =>
                    {
                        let data = img.row(src.x + dx, src.y + dy);
                        for (pixel, color) in row.iter_mut().zip(data.chunks_exact(img.bytes)) {
                            *pixel = [color[0], color[1], color[2], 255];
                        }
                        continue;
                    }
                    _ => (),
                }
            }
            for (i, pixel) in row.iter_mut().enumerate() {
                let x = dx + i as u16;
                if !visited.is_empty() {
                    let index = usize::from(dy) * usize::from(dst.width) + usize::from(x);
                    let word = &mut visited[index >> 6];
                    let mask = 1u64 << (index & 63);
                    if *word & mask != 0 {
                        continue;
                    }
                    *word |= mask;
                }
                let color = match &source {
                    Source::Solid(c) => *c,
                    Source::Pixels(img, src, linear) => img.sample(*src, dst, x, dy, *linear),
                };
                op.write(pixel, color);
            }
        }
    }
}
