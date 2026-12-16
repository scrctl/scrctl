//! SPICE QUIC v0 images. The wire order is RGB, with an independent alpha
//! stream after each RGB row in RGBA images. All output is tightly packed BGRA.
use crate::{Error, Result};

// The update schedule is part of the bitstream format. Only the low six bits
// of each successive QUIC v0 sampling value can affect a model update.
const SKIPS: [u8; 256] = [
    2, 23, 19, 21, 7, 18, 40, 14, 12, 32, 47, 44, 36, 6, 18, 11, 4, 19, 42, 29, 16, 63, 57, 51, 16,
    3, 5, 14, 15, 30, 20, 9, 36, 45, 3, 57, 61, 0, 8, 5, 41, 14, 43, 27, 43, 59, 31, 35, 39, 60,
    42, 38, 13, 54, 62, 1, 26, 3, 11, 61, 52, 34, 7, 48, 4, 59, 22, 12, 22, 8, 50, 4, 10, 6, 44, 8,
    11, 46, 31, 51, 53, 17, 1, 43, 46, 60, 36, 54, 10, 27, 39, 44, 22, 41, 23, 2, 44, 0, 40, 53,
    40, 48, 16, 43, 32, 28, 33, 12, 20, 2, 56, 62, 55, 58, 18, 20, 13, 55, 38, 29, 57, 19, 49, 33,
    47, 63, 59, 0, 35, 61, 19, 25, 46, 38, 60, 4, 35, 1, 26, 40, 28, 10, 5, 14, 25, 18, 48, 49, 20,
    59, 62, 34, 46, 7, 33, 52, 34, 58, 9, 29, 8, 55, 62, 60, 37, 36, 37, 50, 6, 3, 10, 28, 48, 24,
    26, 61, 57, 30, 11, 54, 2, 6, 50, 47, 7, 17, 35, 53, 32, 12, 23, 17, 5, 21, 49, 55, 51, 45, 52,
    27, 39, 25, 39, 63, 22, 24, 42, 52, 56, 38, 41, 41, 56, 32, 13, 24, 26, 51, 27, 56, 58, 37, 24,
    42, 15, 28, 17, 30, 31, 15, 16, 23, 25, 54, 33, 34, 1, 29, 31, 50, 53, 21, 49, 15, 47, 9, 0,
    58, 37, 45, 30, 13, 9, 45, 63, 21,
];
const DECAY: [u32; 7] = [110, 550, 900, 800, 550, 400, 350];

// Words are little endian, but symbols start at the most significant bit.
struct Bits<'a> {
    words: &'a [[u8; 4]],
    window: u64,
    valid: u32,
}

impl Bits<'_> {
    fn refill(&mut self) {
        if self.valid < 26
            && let Some((word, tail)) = self.words.split_first()
        {
            self.window |= u64::from(u32::from_le_bytes(*word)) << (32 - self.valid);
            self.valid += 32;
            self.words = tail;
        }
    }

    fn take(&mut self, n: u32) -> Result<u32> {
        if n > self.valid {
            return Err(Error::Protocol);
        }
        let result = (self.window >> (64 - n)) as u32;
        self.window <<= n;
        self.valid -= n;
        Ok(result)
    }

    // Rice codes switch to a fixed length tail when the unary prefix would
    // exceed the 26-bit code budget. Some tail values are unassigned.
    fn symbol<const DEPTH: usize>(&mut self, k: usize) -> Result<u8> {
        self.refill();
        let zeros = self.window.leading_zeros() as usize;
        let (prefix, suffix) = escape::<DEPTH>(k);
        let value = if zeros < prefix {
            let code = self.take((zeros + 1 + k) as u32)? as usize;
            (zeros << k) + (code & ((1 << k) - 1))
        } else {
            (prefix << k) + self.take((prefix + suffix) as u32)? as usize
        };
        if value >= 1 << DEPTH {
            return Err(Error::Protocol);
        }
        Ok(value as u8)
    }

    fn run(&mut self, state: &mut u8, remaining: usize) -> Result<usize> {
        let mut len = 0;
        loop {
            let power = match *state {
                0..=15 => *state / 4,
                16..=23 => *state / 2 - 4,
                _ => *state - 16,
            };
            self.refill();
            if self.take(1)? == 0 {
                if power > 0 {
                    len += self.take(power.into())? as usize;
                }
                *state = state.saturating_sub(1);
                return (len <= remaining).then_some(len).ok_or(Error::Protocol);
            }
            len += 1 << power;
            if len > remaining {
                return Err(Error::Protocol);
            }
            *state = (*state + 1).min(31);
        }
    }
}

fn escape<const DEPTH: usize>(k: usize) -> (usize, usize) {
    let prefix = (26 - DEPTH).min((1 << (DEPTH - k)) - 1);
    let count = (1usize << DEPTH) - (prefix << k);
    (prefix, count.next_power_of_two().ilog2() as usize)
}

#[derive(Clone, Copy)]
struct Bucket<const DEPTH: usize> {
    costs: [u32; DEPTH],
    best: usize,
}

impl<const DEPTH: usize> Bucket<DEPTH> {
    fn observe(&mut self, value: u8, threshold: u32) {
        let mut min = u32::MAX;
        for (k, cost) in self.costs.iter_mut().enumerate() {
            let quotient = usize::from(value) >> k;
            let (prefix, suffix) = escape::<DEPTH>(k);
            let len = if quotient < prefix {
                quotient + k + 1
            } else {
                prefix + suffix
            };
            *cost += len as u32;
            // Ties favor a longer suffix.
            if *cost <= min {
                min = *cost;
                self.best = k;
            }
        }
        if min > threshold {
            for cost in &mut self.costs {
                *cost /= 2;
            }
        }
    }
}

// RGB channels share the update clock and run state, not the probability model.
// For gray and alpha N=1, and for RGB555 DEPTH=5.
struct Plane<const N: usize, const DEPTH: usize> {
    components: [usize; N],
    history: Vec<[u8; N]>,
    buckets: [[Bucket<DEPTH>; DEPTH]; N],
    wait: u8,
    sequence: u8,
    run_state: u8,
}

impl<const N: usize, const DEPTH: usize> Plane<N, DEPTH> {
    fn new(width: usize, components: [usize; N]) -> Self {
        let initial = Bucket {
            costs: [0; DEPTH],
            best: DEPTH - 1,
        };
        Self {
            components,
            history: vec![[0; N]; width],
            buckets: [[initial; DEPTH]; N],
            wait: 0,
            sequence: 0,
            run_state: 0,
        }
    }

    fn same(&self, a: &[u8; 4], b: &[u8; 4]) -> bool {
        self.components.iter().all(|&c| a[c] == b[c])
    }

    fn row(&mut self, bits: &mut Bits<'_>, pixels: &mut [[u8; 4]], y: usize) -> Result<()> {
        let width = self.history.len();
        let (above, row) = pixels.split_at_mut(y * width);
        let prev = &above[above.len().saturating_sub(width)..];
        let mut x = 0;
        while x < width {
            let index = y * width + x;
            let stage = (index / 2048).min(6);
            if y != 0
                && x > 2
                && self.same(&row[x - 2], &row[x - 1])
                && self.same(&prev[x - 1], &prev[x])
            {
                // Runs stop at an update-mask boundary. A zero run is followed
                // by one literal. Skipped entries retain the previous row's residuals.
                let mut remaining = width - x;
                if stage < 6 {
                    remaining = remaining.min(2048 - (index % 2048));
                }
                let count = bits.run(&mut self.run_state, remaining)?;
                if count != 0 {
                    let last = row[x - 1];
                    for pixel in &mut row[x..x + count] {
                        for c in self.components {
                            pixel[c] = last[c];
                        }
                    }
                    x += count;
                    continue;
                }
            }

            // The left context for column zero comes from column zero above it.
            let context = self.history[x.saturating_sub(1)];
            for (i, c) in self.components.into_iter().enumerate() {
                let group = (u16::from(context[i]) + 1).ilog2() as usize;
                let bucket = &mut self.buckets[i][group.min(DEPTH - 1)];
                let residual = bits.symbol::<DEPTH>(bucket.best)?;
                self.history[x][i] = residual;
                let predictor = match (x, y) {
                    (0, 0) => 0,
                    (0, _) => prev[x][c],
                    (_, 0) => row[x - 1][c],
                    _ => ((u16::from(row[x - 1][c]) + u16::from(prev[x][c])) / 2) as u8,
                };
                let delta = (residual >> 1) ^ (residual & 1).wrapping_neg();
                row[x][c] = predictor.wrapping_add(delta) & (u8::MAX >> (8 - DEPTH));
                if self.wait == 0 {
                    bucket.observe(residual, DECAY[stage]);
                }
            }
            if self.wait == 0 {
                self.wait = SKIPS[usize::from(self.sequence)] & ((1 << stage) - 1);
                self.sequence = self.sequence.wrapping_add(1);
            } else {
                self.wait -= 1;
            }
            x += 1;
        }
        Ok(())
    }
}

pub(super) fn decode(data: &[u8], width: usize, height: usize) -> Result<Vec<u8>> {
    let (words, tail) = data.as_chunks::<4>();
    let [magic, version, kind, w, h, stream @ .., sentinel] = words else {
        return Err(Error::Protocol);
    };
    if !tail.is_empty()
        || magic != b"QUIC"
        || *version != [0; 4]
        || *sentinel != [0; 4]
        || u32::from_le_bytes(*w) as usize != width
        || u32::from_le_bytes(*h) as usize != height
        || !(1..=65535).contains(&width)
        || !(1..=65535).contains(&height)
        || width * height > 16_777_216
        || stream.is_empty()
    {
        return Err(Error::Protocol);
    }
    let kind = u32::from_le_bytes(*kind);
    let channels = match kind {
        1 => 1,
        2..=4 => 3,
        5 => 4,
        _ => return Err(Error::Protocol),
    };
    // Every channel needs at least one bit per literal. Runs cannot start
    // on row zero or in the first three columns of any later row.
    let literals = width + width.min(3) * (height - 1);
    if stream.len() < (literals * channels).div_ceil(32) {
        return Err(Error::Protocol);
    }
    let mut bits = Bits {
        words: stream,
        window: 0,
        valid: 0,
    };
    let mut output = vec![255; width * height * 4];
    let pixels = output.as_chunks_mut::<4>().0;
    match kind {
        1 => {
            let mut gray = Plane::<1, 8>::new(width, [0]);
            for y in 0..height {
                gray.row(&mut bits, pixels, y)?;
            }
            for p in pixels {
                p[1] = p[0];
                p[2] = p[0];
            }
        }
        2 => {
            let mut rgb = Plane::<3, 5>::new(width, [2, 1, 0]);
            for y in 0..height {
                rgb.row(&mut bits, pixels, y)?;
            }
            for p in pixels {
                for v in &mut p[..3] {
                    *v = (*v << 3) | (*v >> 2);
                }
            }
        }
        _ => {
            let mut rgb = Plane::<3, 8>::new(width, [2, 1, 0]);
            let mut alpha = (kind == 5).then(|| Plane::<1, 8>::new(width, [3]));
            for y in 0..height {
                rgb.row(&mut bits, pixels, y)?;
                if let Some(a) = &mut alpha {
                    a.row(&mut bits, pixels, y)?;
                }
            }
        }
    }
    if !bits.words.is_empty() || bits.valid >= 32 || bits.window != 0 {
        return Err(Error::Protocol);
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Payload words are from encoding synthetic pixels with the SPICE 0.15.2
    // spice-common encoder. The tests themselves need no native libraries.
    fn image(kind: u32, w: u32, h: u32, payload: &[u32]) -> Vec<u8> {
        [u32::from_le_bytes(*b"QUIC"), 0, kind, w, h]
            .into_iter()
            .chain(payload.iter().copied())
            .chain([0])
            .flat_map(u32::to_le_bytes)
            .collect()
    }

    #[test]
    fn rgb24_and_rgb32_share_the_color_stream() {
        for kind in [3, 4] {
            let input = image(
                kind,
                8,
                4,
                &[0xa2428480, 0x80808101, 0x1080a206, 0x39cfce7e, 0xfff9ffd0],
            );
            assert_eq!(decode(&input, 8, 4).unwrap(), [2, 97, 17, 255].repeat(32));
        }
        let rgb555 = image(2, 1, 1, &[0xa2200000]);
        assert_eq!(decode(&rgb555, 1, 1).unwrap(), [0, 99, 16, 255]);
    }

    #[test]
    fn alpha_has_its_own_predictor_after_each_color_row() {
        let input = image(
            5,
            4,
            3,
            &[
                0xa24284be, 0xc296fd85, 0x2dfb0b62, 0xb7e7e7e4, 0xa5032c40, 0xab4c40ab, 0x4c4f5e92,
                0xdea15eb9, 0x4a0a589e, 0xbd3102ba, 0x62057496, 0x750af500,
            ],
        );
        let output = decode(&input, 4, 3).unwrap();
        for (i, p) in output.as_chunks::<4>().0.iter().enumerate() {
            let (x, y) = (i % 4, i / 4);
            assert_eq!(
                *p,
                [
                    (11 * x + 41 * y + 2) as u8,
                    (33 * x + 104 * y + 97) as u8,
                    (31 * x + 37 * y + 17) as u8,
                    (127 * x + 11 * y + 170) as u8,
                ]
            );
        }
        for len in 0..input.len() {
            assert!(decode(&input[..len], 4, 3).is_err());
        }
    }

    #[test]
    fn runs_split_at_all_six_model_transitions() {
        let input = image(
            1,
            257,
            53,
            &[
                0x80ffffff, 0xffffffff, 0xffffffff, 0xffffffff, 0xffffffff, 0xffffffff, 0xffffffff,
                0xffffffff, 0xff000004, 0x24a4bfff, 0xfe891659, 0x6fc8b2cb, 0x3e459657, 0xe459657e,
                0x459657e4, 0x59657608, 0x459659f2, 0x2cb2bf22, 0xcb2bf22c, 0xb2bf22cb, 0x2bf22cb2,
                0xbf22cb2b, 0xf22cb2b7, 0x082200d6, 0xdcf91659, 0x5f916595, 0xf916595f, 0x916595f9,
                0x16595f91, 0x6595f916, 0x59598611, 0x65967c8b, 0x2cafc8b2, 0xcafc8b2c, 0xafc8b2ca,
                0xfc8b2caf, 0xc8b2cafc, 0x88035b6b, 0xc408b2cb, 0x3e459657, 0xe459657e, 0x459657e4,
                0x59657e45, 0x9657e459, 0x657e4596, 0x55628459, 0x659f22cb, 0x2bf22cb2, 0xbf22cb2b,
                0xf22cb2bf, 0x22cb2bf2, 0x200d6dbf, 0x22cb2a71, 0x822cb2cf, 0x916595f9, 0x16595f91,
                0x6595f916, 0x595f8000,
            ],
        );
        let out = decode(&input, 257, 53).unwrap();
        for (y, row) in out.as_chunks::<{ 257 * 4 }>().0.iter().enumerate() {
            let value = (y * 17) as u8;
            assert_eq!(row.as_slice(), [value, value, value, 255].repeat(257));
        }
    }

    #[test]
    fn rejects_bad_headers_sizes_padding_and_runs() {
        let input = image(4, 4, 2, &[0x808080ff, 0xffe00000]);
        assert_eq!(decode(&input, 4, 2).unwrap(), [0, 0, 0, 255].repeat(8));
        for offset in [0, 4, 9, 12, 16, 24, 28] {
            let mut bad = input.clone();
            bad[offset] ^= 1;
            assert!(decode(&bad, 4, 2).is_err());
        }
        for (w, h) in [(0, 1), (1, 0), (65536, 1), (4097, 4096)] {
            assert!(decode(&image(4, w, h, &[0]), w as usize, h as usize).is_err());
        }
        // Two hits where there is only one pixel left in this row.
        assert!(decode(&image(4, 4, 2, &[0x808080ff, 0xfff00000]), 4, 2).is_err());
        // A first gray literal of zero selects k=0. Its escape base is 18,
        // so an escaped suffix of 255 exceeds the component range.
        assert!(decode(&image(1, 2, 1, &[0x8000003f, 0xc0000000]), 2, 1).is_err());
    }
}
