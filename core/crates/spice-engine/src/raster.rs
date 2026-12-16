//! DRAW_TEXT and cosmetic DRAW_STROKE. Decode to bounded coverage
//! before painting, so a malformed final glyph or segment cannot leave a
//! partially rendered command on the surface.
use super::{Display, Error, Rect, Result, draw::Brush, u16_at, u32_at};

type Point = (i64, i64);

fn fixed(point: &[u8]) -> Result<Point> {
    Ok((coord(point, 0)?, coord(point, 4)?))
}

fn rounded((x, y): Point) -> Point {
    // Signed 28.4, with exact halves rounded down.
    ((x + 7) >> 4, (y + 7) >> 4)
}

#[derive(Default)]
struct Dash {
    lengths: Vec<u8>,
    gap_first: bool,
    index: usize,
    remaining: u8,
    gap: bool,
}

impl Dash {
    fn parse(b: &[u8], attr: usize, end: usize) -> Result<Self> {
        let flags = b[attr];
        if flags == 0 {
            return Ok(Self::default());
        }
        let count = usize::from(b[attr + 1]);
        let ptr = u32_at(b, attr + 2)? as usize;
        if count == 0 || ptr < end {
            return Err(Error::Protocol);
        }
        let styles = b.get(ptr..).ok_or(Error::Protocol)?;
        let mut lengths = Vec::with_capacity(count);
        for i in 0..count {
            let n = (coord(styles, 4 * i)? + 7) >> 4;
            if !(1..=255).contains(&n) {
                return Err(Error::Protocol);
            }
            lengths.push(n as u8);
        }
        Ok(Self {
            lengths,
            gap_first: flags & 4 != 0,
            ..Self::default()
        })
    }

    fn restart(&mut self) {
        self.index = 0;
        self.remaining = self.lengths.first().copied().unwrap_or(0);
        self.gap = self.gap_first;
    }

    // Advance even for clipped pixels, retaining phase across segment boundaries.
    fn ink(&mut self) -> bool {
        if self.remaining == 0 {
            return true;
        }
        let ink = !self.gap;
        self.remaining -= 1;
        if self.remaining == 0 {
            self.index = (self.index + 1) % self.lengths.len();
            self.remaining = self.lengths[self.index];
            self.gap = !self.gap;
        }
        ink
    }
}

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

    fn glyphs(&mut self, b: &[u8]) -> Result<Point> {
        let mut origin = (i64::MAX, i64::MAX);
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
            origin = (origin.0.min(left), origin.1.min(top));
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
        Ok(if origin.0 == i64::MAX { (0, 0) } else { origin })
    }

    fn line(&mut self, (mut x, mut y): Point, (x1, y1): Point, dash: &mut Dash) -> Result<()> {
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
            if dash.ink() {
                self.add(x, y, 255);
            }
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

    fn cubic(&mut self, [a, b, c, d]: [Point; 4], depth: u8, dash: &mut Dash) -> Result<()> {
        // Match the SPICE software canvas flatness test in 28.4 space.
        // Products of squared distances need more than 64 bits at wire limits.
        self.consume(1)?;
        let delta = |p: Point, q: Point| (p.0 - q.0, p.1 - q.1);
        let dot = |(x, y): Point, (u, v): Point| {
            (i128::from(x) * i128::from(u) + i128::from(y) * i128::from(v)) >> 4
        };
        let chord = delta(d, a);
        let len = dot(chord, chord);
        let near = |v| {
            let projection = dot(v, chord);
            dot(v, v) * len - projection * projection < 8 * len
        };
        if (len != 0 && near(delta(b, a)) && near(delta(d, c)))
            || [b, c, d]
                .iter()
                .all(|p| (p.0 - a.0).abs() < 4 && (p.1 - a.1).abs() < 4)
        {
            return self.line(rounded(a), rounded(d), dash);
        }
        // A loop may have the same endpoints. Subdivide until the complete
        // control polygon collapses into one pixel, with a hard stack bound.
        if [b, c, d].iter().all(|&p| rounded(p) == rounded(a)) {
            return Ok(());
        }
        if depth == 0 {
            return Err(Error::Protocol);
        }
        let mid = |p: Point, q: Point| ((p.0 + q.0) / 2, (p.1 + q.1) / 2);
        let (ab, bc, cd) = (mid(a, b), mid(b, c), mid(c, d));
        let (abc, bcd) = (mid(ab, bc), mid(bc, cd));
        let m = mid(abc, bcd);
        self.cubic([a, ab, abc, m], depth - 1, dash)?;
        self.cubic([m, bcd, cd, d], depth - 1, dash)
    }

    fn path(&mut self, b: &[u8], mut dash: Dash) -> Result<()> {
        let segments = u32_at(b, 0)?;
        let mut path = &b[4..];
        let mut open = None;
        for _ in 0..segments {
            let (header, tail) = path.split_first_chunk::<5>().ok_or(Error::Protocol)?;
            let flags = header[0];
            if flags & !27 != 0 {
                return Err(Error::Unsupported(310));
            }
            let n = u32_at(header, 1)? as usize;
            if n == 0 || n > tail.len() / 8 || flags & 10 == 8 {
                return Err(Error::Protocol);
            }
            self.consume(n)?;
            let (points, rest) = tail.split_at(n * 8);
            path = rest;
            let mut points = points.as_chunks::<8>().0;
            if flags & 1 != 0 {
                let first = rounded(fixed(&points[0])?);
                open = Some((first, first));
                points = &points[1..];
                dash.restart();
            }
            let (first, mut last) = open.ok_or(Error::Protocol)?;
            if flags & 16 != 0 {
                let (curves, extra) = points.as_chunks::<3>();
                if !extra.is_empty() || curves.is_empty() {
                    return Err(Error::Protocol);
                }
                for [b, c, d] in curves {
                    let start = (last.0 * 16, last.1 * 16);
                    let end = fixed(d)?;
                    self.cubic([start, fixed(b)?, fixed(c)?, end], 24, &mut dash)?;
                    last = rounded(end);
                }
            } else {
                for point in points {
                    let next = rounded(fixed(point)?);
                    self.line(last, next, &mut dash)?;
                    last = next;
                }
            }
            open = Some((first, last));
            if flags & 2 != 0 {
                let (first, last) = open.take().ok_or(Error::Protocol)?;
                if flags & 8 != 0 {
                    self.line(last, first, &mut dash)?;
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
    display: &mut Display,
    surface: u32,
    id: u16,
    b: &[u8],
    p: usize,
    dst: Rect,
    clips: &[Rect],
) -> Result<()> {
    let ptr = u32_at(b, p)? as usize;
    let brush = if id == 310 {
        match b.get(p + 4) {
            Some(0) => p + 5,
            Some(8 | 12) => p + 10,
            Some(_) => return Err(Error::Unsupported(id)),
            None => return Err(Error::Protocol),
        }
    } else {
        p + 20
    };
    let back = Brush::end(b, brush, id)?;
    let mut mode = back;
    let mut background = None;
    if id == 311 {
        let area = [
            coord(b, p + 4)?,
            coord(b, p + 8)?,
            coord(b, p + 12)?,
            coord(b, p + 16)?,
        ];
        if b.get(back) == Some(&0) && (area[0] >= area[2] || area[1] >= area[3]) {
            mode += 1;
        } else {
            mode = Brush::end(b, back, id)?;
            background = Some(area);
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
    let origin = if id == 310 {
        mask.path(&b[ptr..], Dash::parse(b, p + 4, mode + 4)?)?;
        (0, 0)
    } else {
        mask.glyphs(&b[ptr..])?
    };
    // Resolve both patterns before writing, including self-referencing surfaces.
    let mut foreground = Brush::decode(display, b, brush, mode + 4)?;
    // SPICE composites text at the glyph mask's top-left with source (0, 0).
    // The background and stroke, by contrast, are painted in surface space.
    if let Brush::Pattern(tile, x, y) = &mut foreground {
        *x = (i64::from(*x) + origin.0).rem_euclid(i64::from(tile.width)) as i32;
        *y = (i64::from(*y) + origin.1).rem_euclid(i64::from(tile.height)) as i32;
    }
    let background = background
        .map(|area| Brush::decode(display, b, back, mode + 4).map(|brush| (area, brush)))
        .transpose()?;
    let f = display.surface_mut(surface)?;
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
                let row = &mut pixels[line + x0 as usize..line + x1 as usize];
                match &bg {
                    Brush::Solid(value) => row.fill((*value | 0xff00_0000).to_le_bytes()),
                    Brush::Pattern(..) => {
                        for (x, pixel) in (x0..x1).zip(row) {
                            *pixel = (bg.color(x as u16, y as u16) | 0xff00_0000).to_le_bytes();
                        }
                    }
                }
            }
        }
    }
    for r in clips {
        for y in r.y..r.y + r.height {
            let index = usize::from(y - dst.y) * width + usize::from(r.x - dst.x);
            let start = usize::from(y) * stride + usize::from(r.x);
            for (i, (pixel, alpha)) in pixels[start..start + usize::from(r.width)]
                .iter_mut()
                .zip(&mut mask.data[index..])
                .enumerate()
            {
                // Overlapping clips and glyphs contribute only once.
                let a = u32::from(std::mem::take(alpha));
                if a == 0 {
                    continue;
                }
                let color = foreground.color(r.x + i as u16, y);
                if a == 255 {
                    *pixel = (color | 0xff00_0000).to_le_bytes();
                    continue;
                }
                let color = color.to_le_bytes();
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
