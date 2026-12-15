//! DRAW_TEXT and solid cosmetic DRAW_STROKE. Decode to bounded coverage
//! before painting, so a malformed final glyph or segment cannot leave a
//! partially rendered command on the surface.
use super::{Error, Framebuffer, Rect, Result, u16_at, u32_at};

struct Coverage {
    dst: Rect,
    data: Vec<u8>,
    remaining: usize,
}

impl Coverage {
    fn consume(&mut self, count: usize) -> Result<()> {
        self.remaining = self.remaining.checked_sub(count).ok_or(Error::Protocol)?;
        Ok(())
    }

    fn add(&mut self, x: i64, y: i64, a: u8) {
        let x = x - i64::from(self.dst.x);
        let y = y - i64::from(self.dst.y);
        if (0..i64::from(self.dst.width)).contains(&x)
            && (0..i64::from(self.dst.height)).contains(&y)
        {
            let value = &mut self.data[y as usize * usize::from(self.dst.width) + x as usize];
            *value = (*value).max(a);
        }
    }

    fn glyphs(&mut self, b: &[u8]) -> Result<()> {
        let count = u16_at(b, 0)?;
        let flags = *b.get(2).ok_or(Error::Protocol)?;
        let bits = match flags & !8 {
            1 => 1,
            2 => 4,
            4 => 8,
            _ => return Err(Error::Unsupported(311)),
        };
        let mut glyphs = &b[3..];
        for _ in 0..count {
            let (header, tail) = glyphs.split_first_chunk::<20>().ok_or(Error::Protocol)?;
            let left = coord(header, 0)? + coord(header, 8)?;
            let top = coord(header, 4)? + coord(header, 12)?;
            let w = usize::from(u16_at(header, 16)?);
            let h = usize::from(u16_at(header, 18)?);
            if w == 0 || h == 0 {
                glyphs = tail;
                continue;
            }
            self.consume(w * h)?;
            let stride = (w * bits).div_ceil(8);
            let (data, rest) = tail.split_at_checked(stride * h).ok_or(Error::Protocol)?;
            glyphs = rest;
            for y in 0..h {
                let row = if flags & 8 != 0 { y } else { h - 1 - y };
                let line = &data[row * stride..];
                for x in 0..w {
                    let alpha = match bits {
                        1 => {
                            if line[x / 8] & (0x80 >> (x % 8)) != 0 {
                                255
                            } else {
                                0
                            }
                        }
                        4 => (line[x / 2] << ((x % 2) * 4)) & 0xf0,
                        _ => line[x],
                    };
                    self.add(left + x as i64, top + y as i64, alpha);
                }
            }
        }
        Ok(())
    }

    fn line(&mut self, (mut x, mut y): (i64, i64), (x1, y1): (i64, i64)) -> Result<()> {
        // The final endpoint belongs to the next edge (CapNotLast).
        // On exact half steps the reference rasterizer biases a decreasing
        // major axis toward the axial step.
        let (dx, dy) = (x1 - x, y1 - y);
        let (sx, sy) = (dx.signum(), dy.signum());
        let (ax, ay) = (dx.abs(), dy.abs());
        let major = ax.max(ay);
        let minor = ax.min(ay);
        self.consume(major as usize)?;
        let mut error = major - i64::from(if ax >= ay { sx < 0 } else { sy < 0 });
        for _ in 0..major {
            self.add(x, y, 255);
            error += 2 * minor;
            let step = error >= 2 * major;
            if ax >= ay || step {
                x += sx;
            }
            if ay > ax || step {
                y += sy;
            }
            if step {
                error -= 2 * major;
            }
        }
        Ok(())
    }

    fn path(&mut self, b: &[u8]) -> Result<()> {
        let segments = u32_at(b, 0)?;
        let mut path = &b[4..];
        let mut open = None;
        for _ in 0..segments {
            let (header, tail) = path.split_first_chunk::<5>().ok_or(Error::Protocol)?;
            let flags = header[0];
            if flags & !11 != 0 {
                return Err(Error::Unsupported(310));
            }
            let n = u32_at(header, 1)? as usize;
            if n == 0 || n > tail.len() / 8 || flags & 10 == 8 {
                return Err(Error::Protocol);
            }
            self.consume(n)?;
            let (points, rest) = tail.split_at(n * 8);
            path = rest;
            for (i, point) in points.as_chunks::<8>().0.iter().enumerate() {
                // QXL uses signed 28.4 coordinates, rounding exact halves down.
                let next = ((coord(point, 0)? + 7) >> 4, (coord(point, 4)? + 7) >> 4);
                if i == 0 && flags & 1 != 0 {
                    open = Some((next, next));
                } else {
                    let (first, last) = open.ok_or(Error::Protocol)?;
                    self.line(last, next)?;
                    open = Some((first, next));
                }
            }
            if flags & 2 != 0 {
                let (first, last) = open.take().ok_or(Error::Protocol)?;
                if flags & 8 != 0 {
                    self.line(last, first)?;
                }
            }
        }
        Ok(())
    }
}

fn coord(b: &[u8], p: usize) -> Result<i64> {
    Ok(i64::from(u32_at(b, p)? as i32))
}

pub(super) fn paint(
    f: &mut Framebuffer,
    id: u16,
    b: &[u8],
    p: usize,
    dst: Rect,
    clips: &[Rect],
) -> Result<()> {
    let ptr = u32_at(b, p)? as usize;
    let mut background = None;
    let brush = if id == 310 {
        if b.get(p + 4) != Some(&0) {
            return Err(Error::Unsupported(id));
        }
        p + 5
    } else {
        p + 20
    };
    if b.get(brush) != Some(&1) {
        return Err(Error::Unsupported(id));
    }
    let color = u32_at(b, brush + 1)?.to_le_bytes();
    let mut mode = brush + 5;
    if id == 311 {
        let area = [
            coord(b, p + 4)?,
            coord(b, p + 8)?,
            coord(b, p + 12)?,
            coord(b, p + 16)?,
        ];
        match b.get(mode) {
            Some(0) if area[0] >= area[2] || area[1] >= area[3] => mode += 1,
            Some(1) => {
                let bg = u32_at(b, mode + 1)? | 0xff00_0000;
                background = Some((area, bg.to_le_bytes()));
                mode += 5;
            }
            _ => return Err(Error::Unsupported(id)),
        }
    }
    if ptr < mode + 4 || ptr > b.len() {
        return Err(Error::Protocol);
    }
    if u16_at(b, mode)? != 8 {
        return Err(Error::Unsupported(id));
    }
    let width = usize::from(dst.width);
    let mut mask = Coverage {
        dst,
        data: vec![0; width * usize::from(dst.height)],
        remaining: 16_777_216,
    };
    if id == 310 {
        mask.path(&b[ptr..])?;
    } else {
        mask.glyphs(&b[ptr..])?;
    }
    let stride = usize::from(f.width());
    let pixels = f.pixels_mut().as_chunks_mut::<4>().0;
    if let Some(([top, left, bottom, right], bg)) = background {
        for r in clips {
            let x0 = left.max(i64::from(r.x));
            let x1 = right.min(i64::from(r.x + r.width));
            if x1 <= x0 {
                continue;
            }
            for y in top.max(i64::from(r.y))..bottom.min(i64::from(r.y + r.height)) {
                let line = stride * y as usize;
                pixels[line + x0 as usize..line + x1 as usize].fill(bg);
            }
        }
    }
    for r in clips {
        for y in r.y..r.y + r.height {
            let index = usize::from(y - dst.y) * width + usize::from(r.x - dst.x);
            let start = usize::from(y) * stride + usize::from(r.x);
            for (pixel, alpha) in pixels[start..start + usize::from(r.width)]
                .iter_mut()
                .zip(&mut mask.data[index..])
            {
                // Overlapping clips and glyphs contribute only once.
                let a = u32::from(std::mem::take(alpha));
                if a == 0 {
                    continue;
                }
                for c in 0..3 {
                    pixel[c] = ((u32::from(color[c]) * a + u32::from(pixel[c]) * (255 - a) + 127)
                        / 255) as u8;
                }
                pixel[3] = 255;
            }
        }
    }
    Ok(())
}
