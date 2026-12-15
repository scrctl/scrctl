use super::*;
use rfb_codec::Framebuffer;

fn small(b: &[u8], at: usize) -> Result<u16> {
    u32_at(b, at)?.try_into().map_err(|_| Error::Protocol)
}
fn bounds(w: u16, h: u16) -> Result<()> {
    if w == 0 || h == 0 || usize::from(w) * usize::from(h) > 16_777_216 {
        return Err(Error::Protocol);
    }
    Ok(())
}
fn rect(b: &[u8], off: usize, w: u16, h: u16) -> Result<Rect> {
    let y = small(b, off)?;
    let x = small(b, off + 4)?;
    let bottom = small(b, off + 8)?;
    let right = small(b, off + 12)?;
    if right <= x || bottom <= y || right > w || bottom > h {
        return Err(Error::Protocol);
    }
    Ok(Rect {
        x,
        y,
        width: right - x,
        height: bottom - y,
    })
}
#[derive(Default)]
pub(crate) struct Display {
    pub frame: Option<Framebuffer>,
    seq: u64,
}

impl Display {
    pub fn message(&mut self, id: u16, b: &[u8]) -> Result<Option<Event>> {
        match id {
            102 | 105..=108 | 126 => return Ok(None),
            103 => {
                self.frame = None;
                return Ok(None);
            }
            314 => {
                if u32_at(b, 0)? != 0
                    || !matches!(u32_at(b, 12)?, 32 | 96)
                    || u32_at(b, 16)? & 1 == 0
                {
                    return Err(Error::Unsupported(id));
                }
                let w = small(b, 4)?;
                let h = small(b, 8)?;
                bounds(w, h)?;
                self.frame = Some(Framebuffer::new(w, h));
                return Ok(Some(Event::Resized(w, h)));
            }
            315 => {
                if u32_at(b, 0)? == 0 {
                    self.frame = None;
                }
                return Ok(None);
            }
            _ => (),
        }
        let f = self.frame.as_mut().ok_or(Error::Protocol)?;
        let (w, h) = (f.width(), f.height());
        if id == 317 {
            let count = u16_at(b, 0)? as usize;
            if count > 64 || b.len() != 4 + 28 * count {
                return Err(Error::Protocol);
            }
            let mut screens = Vec::new();
            for head in b[4..].as_chunks::<28>().0 {
                if u32_at(head, 4)? != 0 {
                    return Err(Error::Unsupported(id));
                }
                let width = small(head, 8)?;
                let height = small(head, 12)?;
                if width == 0 || height == 0 {
                    continue;
                }
                let x = small(head, 16)?;
                let y = small(head, 20)?;
                if x > w || y > h || width > w - x || height > h - y {
                    return Err(Error::Protocol);
                }
                screens.push(Screen {
                    id: u32_at(head, 0)?,
                    rect: Rect {
                        x,
                        y,
                        width,
                        height,
                    },
                    flags: u32_at(head, 24)?,
                });
            }
            return Ok(Some(Event::Layout(w, h, screens)));
        }
        if !matches!(id, 104 | 302 | 304 | 306 | 307) {
            return Err(Error::Unsupported(id));
        }
        if u32_at(b, 0)? != 0 {
            return Err(Error::Unsupported(id));
        }
        let dst = rect(b, 4, w, h)?;
        let (p, clips) = match b.get(20) {
            Some(0) => (21, vec![dst]),
            Some(1) => {
                let n = u32_at(b, 21)? as usize;
                if n > 4096 {
                    return Err(Error::Protocol);
                }
                let mut clips = Vec::new();
                let mut budget = 2 * w as usize * h as usize;
                for i in 0..n {
                    let clip = rect(b, 25 + 16 * i, w, h)?;
                    let x = clip.x.max(dst.x);
                    let y = clip.y.max(dst.y);
                    let width = (clip.x + clip.width)
                        .min(dst.x + dst.width)
                        .saturating_sub(x);
                    let height = (clip.y + clip.height)
                        .min(dst.y + dst.height)
                        .saturating_sub(y);
                    if width > 0 && height > 0 {
                        budget = budget
                            .checked_sub(width as usize * height as usize)
                            .ok_or(Error::Protocol)?;
                        clips.push(Rect {
                            x,
                            y,
                            width,
                            height,
                        });
                    }
                }
                (25 + 16 * n, clips)
            }
            _ => return Err(Error::Protocol),
        };
        let snapshot;
        let source = match id {
            304 => {
                if u16_at(b, p + 20)? != 8 || u32_at(b, p + 32)? != 0 {
                    return Err(Error::Unsupported(id));
                }
                let image = b.get(u32_at(b, p)? as usize..).ok_or(Error::Protocol)?;
                let kind = *image.get(8).ok_or(Error::Protocol)?;
                if kind != 0 {
                    return Err(Error::Encoding(kind));
                }
                let iw = small(image, 10)?;
                let ih = small(image, 14)?;
                bounds(iw, ih)?;
                if small(image, 20)? != iw || small(image, 24)? != ih || image[19] & 2 != 0 {
                    return Err(Error::Protocol);
                }
                let bytes = match image[18] {
                    8 | 9 => 4,
                    7 => 3,
                    _ => return Err(Error::Unsupported(id)),
                };
                let stride = u32_at(image, 28)? as usize;
                if stride < iw as usize * bytes
                    || stride > image.len().saturating_sub(36) / ih as usize
                {
                    return Err(Error::Protocol);
                }
                let src = rect(b, p + 4, iw, ih)?;
                if (src.width, src.height) != (dst.width, dst.height) {
                    return Err(Error::Unsupported(id));
                }
                Source::Pixels {
                    data: &image[36..],
                    src,
                    stride,
                    bytes,
                    flip: if image[19] & 4 == 0 { Some(ih) } else { None },
                }
            }
            104 => {
                let x = small(b, p)?;
                let y = small(b, p + 4)?;
                snapshot =
                    rfb_codec::copy_region_from(f, Rect { x, y, ..dst }).ok_or(Error::Protocol)?;
                Source::Pixels {
                    data: &snapshot,
                    src: Rect { x: 0, y: 0, ..dst },
                    stride: dst.width as usize * 4,
                    bytes: 4,
                    flip: None,
                }
            }
            302 => {
                if b.get(p) != Some(&1) || u16_at(b, p + 5)? != 8 || u32_at(b, p + 16)? != 0 {
                    return Err(Error::Unsupported(id));
                }
                Source::Color(u32_at(b, p + 1)?.to_le_bytes())
            }
            _ => {
                if u32_at(b, p + 9)? != 0 {
                    return Err(Error::Unsupported(id));
                }
                Source::Color([if id == 306 { 0 } else { 255 }; 4])
            }
        };
        for area in &clips {
            for y in area.y..area.y + area.height {
                let start = (y as usize * w as usize + area.x as usize) * 4;
                let row = &mut f.pixels_mut()[start..start + area.width as usize * 4];
                match &source {
                    Source::Color(color) => {
                        for px in row.as_chunks_mut::<4>().0.iter_mut() {
                            px.copy_from_slice(color);
                            px[3] = 255;
                        }
                    }
                    Source::Pixels {
                        data,
                        src,
                        stride,
                        bytes,
                        flip,
                    } => {
                        let sy = src.y + (y - dst.y);
                        let sy = flip.map_or(sy, |h| h - 1 - sy);
                        let offset =
                            sy as usize * stride + (src.x + (area.x - dst.x)) as usize * bytes;
                        for (px, rgb) in row
                            .as_chunks_mut::<4>()
                            .0
                            .iter_mut()
                            .zip(data[offset..].chunks_exact(*bytes))
                        {
                            px[..3].copy_from_slice(&rgb[..3]);
                            px[3] = 255;
                        }
                    }
                }
            }
        }
        if clips.is_empty() {
            return Ok(None);
        }
        self.seq += 1;
        Ok(Some(Event::Frame(self.seq, clips)))
    }
}
enum Source<'a> {
    Color([u8; 4]),
    Pixels {
        data: &'a [u8],
        src: Rect,
        stride: usize,
        bytes: usize,
        flip: Option<u16>,
    },
}
#[cfg(test)]
mod tests {
    use super::*;
    fn words(data: &[u32]) -> Vec<u8> {
        data.iter().flat_map(|n| n.to_le_bytes()).collect()
    }
    fn surface() -> Display {
        let mut d = Display::default();
        d.message(314, &words(&[0, 4, 2, 32, 1])).unwrap();
        d
    }
    fn bitmap() -> Vec<u8> {
        let mut msg = words(&[0, 0, 0, 2, 4]);
        msg.push(0);
        msg.extend(words(&[57, 0, 0, 2, 4]));
        msg.push(8);
        msg.resize(57, 0);
        msg.extend([0; 10]);
        msg.extend(words(&[4, 2]));
        msg.extend([7, 0]);
        msg.extend(words(&[4, 2, 16, 0]));
        for i in [11, 22] {
            for _ in 0..4 {
                msg.extend([i, 0, 0]);
            }
            msg.extend([250; 4]);
        }
        msg
    }
    #[test]
    fn bottom_up_stride_and_copybits() {
        let mut d = surface();
        d.message(304, &bitmap()).unwrap();
        let f = d.frame.as_ref().unwrap();
        assert_eq!(&f.pixels()[..4], &[22, 0, 0, 255]);
        assert_eq!(&f.pixels()[16..20], &[11, 0, 0, 255]);
        let mut msg = words(&[0, 1, 0, 2, 4]);
        msg.push(0);
        msg.extend(words(&[0, 0]));
        d.message(104, &msg).unwrap();
        assert_eq!(d.frame.as_ref().unwrap().pixels()[16], 22);
    }
    #[test]
    fn reject_truncation_and_excessive_dimensions() {
        let mut d = surface();
        let msg = bitmap();
        for len in 0..msg.len() {
            assert!(d.message(304, &msg[..len]).is_err());
        }
        assert!(d.message(314, &words(&[0, 65535, 65535, 32, 1])).is_err());
        assert!(d.message(317, &words(&[1, 0, 0, 4, 2, 1, 0, 0])).is_err());
        assert_eq!(d.frame.unwrap().pixels(), &[0; 32]);
    }
    #[test]
    fn clipping_and_monitor_layout() {
        let mut d = surface();
        let mut msg = words(&[0, 0, 0, 2, 4]);
        msg.push(1);
        msg.extend(words(&[1, 1, 3, 2, 4]));
        msg.extend([0; 13]);
        d.message(307, &msg).unwrap();
        assert_eq!(&d.frame.as_ref().unwrap().pixels()[..28], &[0; 28]);
        assert_eq!(&d.frame.as_ref().unwrap().pixels()[28..], &[255; 4]);
        let Some(Event::Layout(4, 2, heads)) = d
            .message(
                317,
                &words(&[0x20002, 0, 0, 2, 2, 0, 0, 0, 1, 0, 2, 2, 2, 0, 0]),
            )
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(heads.len(), 2);
        assert_eq!(heads[1].rect.x, 2);
    }
}
