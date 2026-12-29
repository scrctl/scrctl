//! A Sunshine audio block consists of four wire payloads and two possible
//! repair rows. Recover erasures before removing CBC padding or decoding.

// GameStream audio uses its own fixed Reed-Solomon coefficients.
const ROWS: [[u8; 4]; 2] = [[0x77, 0x40, 0x38, 0x0e], [0xc7, 0xa7, 0x0d, 0x6c]];

#[derive(Default)]
pub(crate) struct Block {
    pub data: [Option<Box<[u8]>>; 4],
    parity: [Option<Box<[u8]>>; 2],
}

impl Block {
    pub fn has_parity(&self) -> bool {
        self.parity.iter().any(Option::is_some)
    }

    pub fn insert(&mut self, index: usize, bytes: &[u8]) -> bool {
        let slot = if index < 4 {
            &mut self.data[index]
        } else {
            &mut self.parity[index - 4]
        };
        if slot.is_some() {
            return false;
        }
        *slot = Some(bytes.into());
        true
    }

    // Subtract the received payloads' contributions from a parity row.
    // Variable-size media is still playable, but cannot use this FEC format.
    fn residual(&self, row: usize) -> Option<Box<[u8]>> {
        let mut out = self.parity[row].clone()?;
        for (data, coefficient) in self.data.iter().zip(ROWS[row]) {
            let Some(data) = data else { continue };
            if data.len() != out.len() {
                return None;
            }
            for (dst, src) in out.iter_mut().zip(data) {
                *dst ^= mul(coefficient, *src);
            }
        }
        Some(out)
    }

    // Only fill a hole with a decodable candidate. A corrupt parity row
    // must not prevent repair with the other row or a late media packet.
    pub fn repair(&mut self, valid: impl Fn(usize, &[u8]) -> bool) {
        let mut lost = (0..4).filter(|&i| self.data[i].is_none());
        let Some(a) = lost.next() else { return };
        let Some(b) = lost.next() else {
            for (row, coefficients) in ROWS.iter().enumerate() {
                if let Some(mut result) = self.residual(row) {
                    let scale = inverse(coefficients[a]);
                    for byte in &mut result {
                        *byte = mul(scale, *byte);
                    }
                    if valid(a, &result) {
                        self.data[a] = Some(result);
                        break;
                    }
                }
            }
            return;
        };
        if lost.next().is_some() || self.parity.iter().any(Option::is_none) {
            return;
        }
        let (Some(mut x), Some(mut y)) = (self.residual(0), self.residual(1)) else {
            return;
        };
        // Two missing payloads require both equations. Each pair of columns
        // in ROWS has a non-zero determinant.
        let [p, q] = ROWS;
        let scale = inverse(mul(p[a], q[b]) ^ mul(p[b], q[a]));
        for (u, v) in x.iter_mut().zip(y.iter_mut()) {
            let (r, s) = (*u, *v);
            *u = mul(scale, mul(r, q[b]) ^ mul(s, p[b]));
            *v = mul(scale, mul(r, q[a]) ^ mul(s, p[a]));
        }
        if valid(a, &x) && valid(b, &y) {
            self.data[a] = Some(x);
            self.data[b] = Some(y);
        }
    }
}

// GF(256) for the Reed-Solomon code, with reduction polynomial 0x11d.
fn mul(mut a: u8, mut b: u8) -> u8 {
    let mut out = 0;
    while b != 0 {
        if b & 1 != 0 {
            out ^= a;
        }
        a = (a << 1) ^ if a & 0x80 != 0 { 0x1d } else { 0 };
        b >>= 1;
    }
    out
}

fn inverse(a: u8) -> u8 {
    // a^(2^8-2) for a nonzero coefficient.
    let mut out = 1;
    let mut power = a;
    for _ in 0..7 {
        power = mul(power, power);
        out = mul(out, power);
    }
    out
}
