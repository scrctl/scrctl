use super::*;
use std::collections::HashMap;

fn key(b: &[u8]) -> Result<u64> {
    Ok(u64::from_le_bytes(*b.first_chunk().ok_or(Error::Protocol)?))
}
fn hidden() -> CursorShape {
    CursorShape {
        hotspot_x: 0,
        hotspot_y: 0,
        width: 0,
        height: 0,
        pixels: Vec::new(),
    }
}
fn decode(b: &[u8], cache: &mut HashMap<u64, CursorShape>) -> Result<CursorShape> {
    let flags = u16_at(b, 0)?;
    if flags & 1 != 0 {
        return Ok(hidden());
    }
    let id = key(&b[2..])?;
    if flags & 4 != 0 {
        return cache.get(&id).cloned().ok_or(Error::Protocol);
    }
    let width = u16_at(b, 11)?;
    let height = u16_at(b, 13)?;
    let hotspot_x = u16_at(b, 15)?;
    let hotspot_y = u16_at(b, 17)?;
    if width > 512 || height > 512 || hotspot_x >= width || hotspot_y >= height {
        return Err(Error::Protocol);
    }
    let n = width as usize * height as usize;
    let data = &b[19..];
    let pixels = match b[10] {
        0 => data.get(..4 * n).ok_or(Error::Protocol)?.to_vec(),
        1 | 6 => {
            let stride = (width as usize).div_ceil(8);
            let mono = b[10] == 1;
            let mask_len = stride * height as usize;
            let offset = if mono { 0 } else { n * 4 };
            if data.len() < offset + mask_len * if mono { 2 } else { 1 } {
                return Err(Error::Protocol);
            }
            let mut pixels = Vec::with_capacity(n * 4);
            for i in 0..n {
                let x = i % width as usize;
                let j = i / width as usize * stride + x / 8;
                let bit = 0x80 >> (x % 8);
                let alpha = if data[offset + j] & bit != 0 { 0 } else { 255 };
                if mono {
                    let c = if data[mask_len + j] & bit != 0 {
                        255
                    } else {
                        0
                    };
                    pixels.extend([c, c, c, alpha]);
                } else {
                    pixels.extend(&data[4 * i..4 * i + 3]);
                    pixels.push(alpha);
                }
            }
            pixels
        }
        _ => return Ok(hidden()),
    };
    let shape = CursorShape {
        width,
        height,
        hotspot_x,
        hotspot_y,
        pixels,
    };
    if flags & 2 != 0 {
        if cache.len() >= 512
            || cache.values().map(|s| s.pixels.len()).sum::<usize>() + shape.pixels.len()
                > 16 * 1024 * 1024
        {
            return Err(Error::Protocol);
        }
        cache.insert(id, shape.clone());
    }
    Ok(shape)
}
pub(crate) async fn run(
    mut ch: Channel,
    tx: mpsc::Sender<Event>,
    motion: Arc<Mutex<input::Motion>>,
    desktop: Arc<Mutex<desktop::Desktop>>,
    channel: u8,
) -> Result<()> {
    let mut cache = HashMap::new();
    let mut current = hidden();
    let mut visible = false;
    loop {
        let (id, b) = ch.next().await?;
        let mut position = None;
        if matches!(id, 101..=105) {
            let shown = match id {
                101 => b.get(8).is_some_and(|&v| v != 0),
                103 => b.get(4).is_some_and(|&v| v != 0),
                104 => true,
                _ => false,
            };
            let pos = if shown {
                let (x, y) = (u16_at(&b, 0)?, u16_at(&b, 2)?);
                // Cursor positions are signed. Ignore off-screen sentinels.
                let offset = desktop.lock().map_err(|_| Error::Closed)?.offset(channel);
                offset
                    .filter(|_| x <= i16::MAX as u16 && y <= i16::MAX as u16)
                    .and_then(|(dx, dy)| Some((dx.checked_add(x)?, dy.checked_add(y)?)))
            } else {
                None
            };
            position = pos;
            motion.lock().map_err(|_| Error::Closed)?.observe(pos);
        }
        let shape = match id {
            101 | 103 => {
                let off = if id == 101 {
                    cache.clear();
                    9
                } else {
                    5
                };
                current = decode(b.get(off..).ok_or(Error::Protocol)?, &mut cache)?;
                visible = b[off - 1] != 0;
                if visible { current.clone() } else { hidden() }
            }
            102 => {
                cache.clear();
                current = hidden();
                visible = false;
                hidden()
            }
            105 => {
                visible = false;
                hidden()
            }
            104 => {
                if !visible {
                    emit(&tx, Event::Cursor(current.clone())).await?;
                    visible = true;
                }
                if let Some((x, y)) = position {
                    emit(&tx, Event::Position(x, y)).await?;
                }
                continue;
            }
            106 => continue,
            107 => {
                cache.remove(&key(&b)?);
                continue;
            }
            108 => {
                cache.clear();
                continue;
            }
            _ => return Err(Error::Unsupported(id)),
        };
        emit(&tx, Event::Cursor(shape)).await?;
    }
}
