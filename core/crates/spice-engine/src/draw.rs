//! Rendering for 32-bit surfaces. Validate the complete command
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

enum Op<'a> {
    Copy,
    Raster(Rop),
    Opaque(Brush<'a>, Rop),
    Ternary(Brush<'a>, u8),
    Key(u32),
    Over(u8),
}

impl Op<'_> {
    fn raster(desc: u16, input: u16) -> Result<Self> {
        if desc == PUT {
            Ok(Self::Copy)
        } else {
            Ok(Self::Raster(Rop::new(desc, input, 4)?))
        }
    }
    fn write(&self, dest: &mut [u8; 4], src: u32, x: u16, y: u16) {
        let d = u32::from_le_bytes(*dest);
        let out = match *self {
            Self::Copy => src,
            Self::Raster(op) => op.apply(src, d),
            Self::Opaque(ref brush, op) => op.apply(brush.color(x, y), src),
            Self::Ternary(ref brush, code) => {
                let brush = brush.color(x, y);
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
    Brush(Brush<'a>),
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

pub(super) enum Brush<'a> {
    Solid(u32),
    Pattern(Image<'a>, i32, i32),
}

impl<'a> Brush<'a> {
    // Unlike a solid brush, a pattern carries a message-relative image
    // pointer and a signed origin. The ROP and mask follow the union.
    pub(super) fn end(b: &[u8], at: usize, id: u16) -> Result<usize> {
        match b.get(at) {
            Some(1) => Ok(at + 5),
            Some(2) => Ok(at + 13),
            Some(_) => Err(Error::Unsupported(id)),
            None => Err(Error::Protocol),
        }
    }

    pub(super) fn decode(
        display: &mut super::Display,
        b: &'a [u8],
        at: usize,
        end: usize,
    ) -> Result<Self> {
        let value = u32_at(b, at + 1)?;
        if b[at] == 1 {
            return Ok(Self::Solid(value));
        }
        let ptr = value as usize;
        if ptr < end {
            return Err(Error::Protocol);
        }
        let descriptor = b.get(ptr..).ok_or(Error::Protocol)?;
        let tile = if descriptor.get(8) == Some(&104) {
            // Snapshot a surface once, including when it is also the target.
            let f = display.surface_mut(u32_at(descriptor, 18)?)?;
            Image {
                width: f.width(),
                height: f.height(),
                bytes: 4,
                stride: usize::from(f.width()) * 4,
                flip: false,
                alpha: false,
                data: f.pixels().to_vec().into(),
            }
        } else {
            display.images.decode(b, ptr)?
        };
        Ok(Self::Pattern(
            tile,
            u32_at(b, at + 5)? as i32,
            u32_at(b, at + 9)? as i32,
        ))
    }

    pub(super) fn color(&self, x: u16, y: u16) -> u32 {
        match self {
            Self::Solid(c) => *c,
            Self::Pattern(image, ox, oy) => {
                // Phase is in surface coordinates, even across disjoint clips.
                let axis = |v: u16, origin: i32, size: u16| {
                    (i64::from(v) - i64::from(origin)).rem_euclid(i64::from(size)) as u16
                };
                image.pixel(axis(x, *ox, image.width), axis(y, *oy, image.height))
            }
        }
    }
}

// QMask refers to a one-bit image. Read it directly, without allocating an
// expanded RGBA image or interpreting mask bits as palette indices.
struct Mask<'a> {
    data: &'a [u8],
    stride: usize,
    width: u16,
    height: u16,
    x: i32,
    y: i32,
    invert: bool,
    flip: bool,
    msb_first: bool,
}

impl<'a> Mask<'a> {
    fn parse(b: &'a [u8], at: usize, id: u16) -> Result<Option<Self>> {
        let ptr = u32_at(b, at + 9)? as usize;
        if ptr == 0 {
            return Ok(None);
        }
        if ptr < at + 13 || b[at] > 1 {
            return Err(Error::Protocol);
        }
        let image = b.get(ptr..).ok_or(Error::Protocol)?;
        let data = image.get(36..).ok_or(Error::Protocol)?;
        if image[8] != 0 || !matches!(image[18], 1 | 2) || image[19] & !4 != 0 {
            return Err(Error::Unsupported(id));
        }
        let width = small(image, 10)?;
        let height = small(image, 14)?;
        super::bounds(width, height)?;
        let stride = u32_at(image, 28)? as usize;
        if width != small(image, 20)?
            || height != small(image, 24)?
            || stride < usize::from(width).div_ceil(8)
            || stride > data.len() / usize::from(height)
        {
            return Err(Error::Protocol);
        }
        Ok(Some(Self {
            data,
            stride,
            width,
            height,
            x: u32_at(b, at + 1)? as i32,
            y: u32_at(b, at + 5)? as i32,
            invert: b[at] == 1,
            flip: image[19] & 4 == 0,
            msb_first: image[18] == 2,
        }))
    }

    // Coordinates are relative to the unclipped destination. Inversion
    // applies only within the mask even when the origin is negative.
    fn visible(&self, dx: u16, dy: u16) -> bool {
        let x = self.x.saturating_add(i32::from(dx)) as usize;
        let y = self.y.saturating_add(i32::from(dy)) as usize;
        if x >= usize::from(self.width) || y >= usize::from(self.height) {
            return false;
        }
        let row = if self.flip {
            usize::from(self.height) - 1 - y
        } else {
            y
        };
        let bit = if self.msb_first { 7 - x % 8 } else { x % 8 };
        (self.data[row * self.stride + x / 8] & (1 << bit) != 0) != self.invert
    }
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
    let (source, op, mask) = match id {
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
                None,
            )
        }
        302 => {
            let rop = Brush::end(b, p, id)?;
            let mask = Mask::parse(b, rop + 2, id)?;
            let brush = Brush::decode(display, b, p, rop + 15)?;
            (Source::Brush(brush), Op::raster(u16_at(b, rop)?, 2)?, mask)
        }
        306..=308 => {
            let code = match id {
                306 => BLACK,
                307 => WHITE,
                _ => INVERT,
            };
            (
                Source::Brush(Brush::Solid(0)),
                Op::raster(code, 2)?,
                Mask::parse(b, p, id)?,
            )
        }
        303 | 309 => {
            let rop = Brush::end(b, p + 20, id)?;
            let mode = rop + if id == 303 { 2 } else { 1 };
            let mask = Mask::parse(b, mode + 1, id)?;
            let end = mode + 14;
            // Decode in wire order so the pattern can use an earlier palette.
            let source = pixels(display, b, p, end, scale(b, mode)?)?;
            let brush = Brush::decode(display, b, p + 20, end)?;
            let op = if id == 303 {
                Op::Opaque(brush, Rop::new(u16_at(b, rop)?, 2, 1)?)
            } else {
                Op::Ternary(brush, b[rop])
            };
            (source, op, mask)
        }
        304 | 305 => {
            let mask = Mask::parse(b, p + 23, id)?;
            let op = Op::raster(u16_at(b, p + 20)?, 1)?;
            (pixels(display, b, p, p + 36, scale(b, p + 22)?)?, op, mask)
        }
        312 => (
            pixels(display, b, p, p + 28, false)?,
            Op::Key(u32_at(b, p + 24)?),
            None,
        ),
        313 => {
            let flags = u16_at(b, p)?;
            if flags & 0xfc != 0 {
                return Err(Error::Protocol);
            }
            (
                pixels(display, b, p + 2, p + 22, false)?,
                Op::Over(b[p + 1]),
                None,
            )
        }
        _ => return Err(Error::Unsupported(id)),
    };
    blit(display.surface_mut(surface)?, source, op, dst, clips, mask);
    Ok(())
}

fn pixels<'a>(
    display: &mut super::Display,
    b: &'a [u8],
    start: usize,
    end: usize,
    linear: bool,
) -> Result<Source<'a>> {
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
        Ok(Source::Pixels(image, Rect { x: 0, y: 0, ..area }, linear))
    } else {
        let image = display.images.decode(b, ptr)?;
        let src = rect(b, start + 4, image.width, image.height)?;
        Ok(Source::Pixels(image, src, linear))
    }
}

pub(super) fn video(f: &mut Framebuffer, image: Image<'_>, src: Rect, dst: Rect, clips: &[Rect]) {
    // Video decoders produce opaque BGRA, unlike general xRGB bitmaps.
    // Unscaled frames can copy each visible span without rebuilding pixels.
    if (src.width, src.height) == (dst.width, dst.height) {
        debug_assert_eq!(image.bytes, 4);
        let stride = usize::from(f.width()) * 4;
        for area in clips {
            let x = src.x + (area.x - dst.x);
            let len = usize::from(area.width) * 4;
            for y in area.y..area.y + area.height {
                let start = usize::from(y) * stride + usize::from(area.x) * 4;
                let data = image.row(x, src.y + (y - dst.y));
                f.pixels_mut()[start..start + len].copy_from_slice(&data[..len]);
            }
        }
        return;
    }
    blit(
        f,
        Source::Pixels(image, src, true),
        Op::Copy,
        dst,
        clips,
        None,
    );
}

fn blit(
    f: &mut Framebuffer,
    source: Source<'_>,
    op: Op<'_>,
    dst: Rect,
    clips: &[Rect],
    mask: Option<Mask<'_>>,
) {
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
            if mask.is_none() && matches!(op, Op::Copy) {
                match &source {
                    Source::Brush(Brush::Solid(c)) => {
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
                if mask.as_ref().is_some_and(|m| !m.visible(x, dy)) {
                    continue;
                }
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
                    Source::Brush(brush) => brush.color(dst.x + x, y),
                    Source::Pixels(img, src, linear) => img.sample(*src, dst, x, dy, *linear),
                };
                op.write(pixel, color, dst.x + x, y);
            }
        }
    }
}
