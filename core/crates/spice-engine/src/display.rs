#[path = "draw.rs"]
mod draw;
#[path = "draw_image.rs"]
mod draw_image;
#[path = "jpeg.rs"]
mod jpeg;
#[path = "lz.rs"]
mod lz;
#[path = "quic.rs"]
mod quic;
#[path = "raster.rs"]
mod raster;
#[path = "stream.rs"]
pub(super) mod stream;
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
// Keep the original clip for video. A sized frame may have a different
// destination from STREAM_CREATE and must intersect the clip anew.
enum Clip {
    All,
    Rects(Vec<Rect>),
}

impl Clip {
    fn parse(b: &[u8], at: usize, w: u16, h: u16) -> Result<(Self, usize)> {
        match b.get(at) {
            Some(0) => Ok((Self::All, at + 1)),
            Some(1) => {
                let n = u32_at(b, at + 1)? as usize;
                if n > 4096 {
                    return Err(Error::Protocol);
                }
                let rects = (0..n)
                    .map(|i| rect(b, at + 5 + 16 * i, w, h))
                    .collect::<Result<Vec<_>>>()?;
                Ok((Self::Rects(rects), at + 5 + 16 * n))
            }
            _ => Err(Error::Protocol),
        }
    }

    fn visible(&self, dst: Rect, w: u16, h: u16) -> Result<Vec<Rect>> {
        let Self::Rects(rects) = self else {
            return Ok(vec![dst]);
        };
        let mut clips = Vec::new();
        let mut budget = 2 * usize::from(w) * usize::from(h);
        for clip in rects {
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
                    .checked_sub(usize::from(width) * usize::from(height))
                    .ok_or(Error::Protocol)?;
                clips.push(Rect {
                    x,
                    y,
                    width,
                    height,
                });
            }
        }
        Ok(clips)
    }
}

#[derive(Default)]
pub(crate) struct Display {
    pub frame: Option<Framebuffer>,
    offscreen: std::collections::HashMap<u32, Framebuffer>,
    seq: u64,
    images: draw_image::Images,
    pub(super) streams: stream::Streams,
}

impl Display {
    // Surface zero belongs to the visible desktop. Scratch surfaces have
    // their own ID space per display channel and never publish damage.
    pub(super) fn scratch_pixels(&self) -> usize {
        self.offscreen.values().map(|f| f.pixels().len() / 4).sum()
    }

    fn surface_mut(&mut self, surface: u32) -> Result<&mut Framebuffer> {
        if surface == 0 {
            self.frame.as_mut()
        } else {
            self.offscreen.get_mut(&surface)
        }
        .ok_or(Error::Protocol)
    }

    pub fn message(&mut self, id: u16, b: &[u8]) -> Result<Option<Event>> {
        self.images.invalidate(id, b)?;
        match id {
            102 | 105..=108 => return Ok(None),
            125 => {
                self.streams.destroy(b)?;
                return Ok(None);
            }
            126 => {
                if !b.is_empty() {
                    return Err(Error::Protocol);
                }
                self.streams.clear();
                return Ok(None);
            }
            103 => {
                self.offscreen.clear();
                self.streams.clear();
                self.frame = None;
                return Ok(None);
            }
            314 => {
                let surface = u32_at(b, 0)?;
                let w = small(b, 4)?;
                let h = small(b, 8)?;
                bounds(w, h)?;
                let format = u32_at(b, 12)?;
                let flags = u32_at(b, 16)?;
                if flags & !3 != 0 || (flags & 1 != 0) != (surface == 0) {
                    return Err(Error::Unsupported(id));
                }
                if surface != 0 {
                    // ARGB scratch surfaces need alpha-preserving raster ops.
                    if format != 32 {
                        return Err(Error::Unsupported(id));
                    }
                    if self.offscreen.len() >= 256
                        || self.offscreen.contains_key(&surface)
                        || self.scratch_pixels() + usize::from(w) * usize::from(h) > 16_777_216
                    {
                        return Err(Error::Protocol);
                    }
                    self.offscreen.insert(surface, Framebuffer::new(w, h));
                    return Ok(None);
                }
                if !matches!(format, 32 | 96) {
                    return Err(Error::Unsupported(id));
                }
                self.streams.clear();
                self.frame = Some(Framebuffer::new(w, h));
                return Ok(Some(Event::Resized(w, h)));
            }
            315 => {
                let surface = u32_at(b, 0)?;
                if surface == 0 {
                    self.streams.clear();
                    self.frame = None;
                } else {
                    self.offscreen.remove(&surface);
                }
                return Ok(None);
            }
            _ => (),
        }
        if matches!(id, 122..=124 | 316) {
            let f = self.frame.as_mut().ok_or(Error::Protocol)?;
            let clips = self.streams.handle(f, id, b)?;
            return Ok(self.publish(clips));
        }
        if id == 317 {
            let f = self.frame.as_ref().ok_or(Error::Protocol)?;
            let (w, h) = (f.width(), f.height());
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
        if !matches!(id, 104 | 302..=313) {
            return Err(Error::Unsupported(id));
        }
        let surface = u32_at(b, 0)?;
        let f = self.surface_mut(surface)?;
        let (w, h) = (f.width(), f.height());
        let dst = rect(b, 4, w, h)?;
        let (clip, p) = Clip::parse(b, 20, w, h)?;
        let clips = clip.visible(dst, w, h)?;
        if matches!(id, 310 | 311) {
            raster::paint(self, surface, id, b, p, dst, &clips)?;
        } else {
            draw::paint(self, surface, id, b, p, dst, &clips)?;
        }
        if surface != 0 {
            return Ok(None);
        }
        Ok(self.publish(clips))
    }
    fn publish(&mut self, clips: Vec<Rect>) -> Option<Event> {
        if clips.is_empty() {
            return None;
        }
        self.seq += 1;
        Some(Event::Frame(self.seq, clips))
    }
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

    fn base() -> Vec<u8> {
        let mut msg = words(&[0, 0, 0, 2, 4]);
        msg.push(0);
        msg
    }
    fn descriptor(kind: u8, w: u32, h: u32) -> Vec<u8> {
        let mut data = vec![0; 8];
        data.extend([kind, 0]);
        data.extend(words(&[w, h]));
        data
    }
    fn copy(w: u32, h: u32, scale: u8) -> Vec<u8> {
        let mut msg = base();
        msg.extend(words(&[57, 0, 0, h, w]));
        msg.extend([8, 0, scale]);
        msg.extend([0; 13]);
        msg
    }
    fn pixels(d: &Display) -> &[u8] {
        d.frame.as_ref().unwrap().pixels()
    }
    #[test]
    fn scratch_draw_only_publishes_when_copied_to_primary() {
        let mut d = surface();
        let create = words(&[9, 4, 2, 32, 0]);
        assert!(d.message(314, &create).unwrap().is_none());
        assert!(d.message(314, &create).is_err());
        let mut paint = bitmap();
        paint[0] = 9;
        assert!(d.message(304, &paint).unwrap().is_none());
        assert_eq!(pixels(&d), &[0; 32]);
        let mut msg = copy(4, 2, 0);
        msg.extend(descriptor(104, 4, 2));
        msg.extend(words(&[9]));
        assert!(matches!(
            d.message(304, &msg).unwrap(),
            Some(Event::Frame(1, _))
        ));
        assert_eq!((pixels(&d)[0], pixels(&d)[16]), (22, 11));
        d.message(315, &words(&[9])).unwrap();
        assert!(d.message(304, &msg).is_err());
        assert_eq!(d.scratch_pixels(), 0);
        assert_eq!(pixels(&d)[0], 22);
        d.message(314, &create).unwrap();
        d.message(103, &[]).unwrap();
        assert_eq!(d.scratch_pixels(), 0);
    }
    #[test]
    fn lz4_chains_blocks_and_rejects_incomplete_rows_before_display() {
        let mut d = surface();
        let row: Vec<u8> = (0..16).collect();
        let mut data = vec![0, 8];
        // Repeat 11 bytes at distance 16 (previous row), then five literals.
        let encoded = vec![7, 16, 0, 0x50, 11, 12, 13, 77, 15];
        for block in [lz4_flex::block::compress(&row), encoded] {
            data.extend((block.len() as u32).to_be_bytes());
            data.extend(block);
        }
        let make = |body: &[u8]| {
            let mut msg = copy(4, 2, 1);
            msg.extend(descriptor(109, 4, 2));
            msg.extend((body.len() as u32).to_le_bytes());
            msg.extend(body);
            msg
        };
        for i in 0..data.len() {
            assert!(d.message(304, &make(&data[..i])).is_err());
        }
        assert_eq!(pixels(&d), &[0; 32]);
        d.message(304, &make(&data)).unwrap();
        assert_eq!(&pixels(&d)[..4], &[0, 1, 2, 255]);
        assert_eq!(pixels(&d)[14], 77);
        assert_eq!(pixels(&d)[30], 14);
        data.push(1);
        assert!(d.message(304, &make(&data)).is_err());
        let mut data = vec![1, 6];
        let block = lz4_flex::block::compress(&[0x1f, 0].repeat(8));
        data.extend((block.len() as u32).to_be_bytes());
        data.extend(block);
        d.message(304, &make(&data)).unwrap();
        assert_eq!(pixels(&d), [255, 0, 0, 255].repeat(8));
    }
    #[test]
    fn indexed_rows_use_cached_palette_until_invalidation() {
        let mut d = surface();
        let mut msg = copy(4, 2, 0);
        msg.extend(descriptor(0, 4, 2));
        msg.extend([2, 5]);
        msg.extend(words(&[4, 2, 1, 95]));
        msg.extend([0b1010_0000, 0b0101_0000]);
        msg.extend(89u64.to_le_bytes());
        msg.extend(2u16.to_le_bytes());
        msg.extend(words(&[0, 0x804020]));
        d.message(304, &msg).unwrap();
        assert_eq!(&pixels(&d)[..8], &[32, 64, 128, 255, 0, 0, 0, 255]);
        msg.truncate(89);
        msg[75] = 1;
        msg[76] = 6;
        msg.extend(89u64.to_le_bytes());
        msg.extend([0b1010, 0b0101]);
        d.message(304, &msg).unwrap();
        assert_eq!(&pixels(&d)[..8], &[0, 0, 0, 255, 32, 64, 128, 255]);
        d.message(107, &89u64.to_le_bytes()).unwrap();
        assert!(d.message(304, &msg).is_err());
    }
    #[test]
    fn scaling_uses_pixel_centers_and_rejects_short_rows() {
        let mut d = surface();
        let mut msg = copy(2, 1, 1);
        msg.extend(descriptor(0, 2, 1));
        msg.extend([6, 4]);
        msg.extend(words(&[2, 1, 4, 0]));
        msg.extend([0, 0, 31, 0]);
        d.message(304, &msg).unwrap();
        assert_eq!(
            pixels(&d).iter().step_by(4).copied().collect::<Vec<_>>(),
            [0, 0, 255, 255, 0, 0, 255, 255]
        );
        msg[43] = 0;
        d.message(304, &msg).unwrap();
        assert_eq!(
            pixels(&d).iter().step_by(4).copied().collect::<Vec<_>>(),
            [0, 64, 191, 255, 0, 64, 191, 255]
        );
        let before = pixels(&d).to_vec();
        msg[85] = 3;
        assert!(d.message(304, &msg).is_err());
        assert_eq!(pixels(&d), before);
    }
    #[test]
    fn overlapping_clips_invert_once_and_nonempty_masks_are_not_ignored() {
        let mut d = surface();
        let mut msg = base();
        msg[20] = 1;
        msg.extend(words(&[2, 0, 0, 2, 3, 0, 1, 2, 4]));
        msg.extend([0; 13]);
        d.message(308, &msg).unwrap();
        assert_eq!(pixels(&d), &[255; 32]);
        msg.pop();
        msg.push(1);
        assert!(d.message(308, &msg).is_err());
        assert_eq!(pixels(&d), &[255; 32]);
        let mut fill = base();
        fill.push(1);
        fill.extend(words(&[0xff00]));
        fill.extend([64, 0]);
        fill.extend([0; 13]);
        d.message(302, &fill).unwrap();
        assert_eq!(pixels(&d), [255, 0, 255, 255].repeat(8));
    }
    fn pattern() -> Vec<u8> {
        let mut tile = descriptor(0, 2, 2);
        tile.extend([8, 4]);
        tile.extend(words(&[2, 2, 8, 0, 1, 2, 3, 4]));
        tile
    }

    #[test]
    fn pattern_fill_uses_surface_phase_and_preserves_pixels_on_truncation() {
        let mut d = surface();
        let mut msg = words(&[0, 0, 1, 2, 4]);
        msg.push(1);
        msg.extend(words(&[2, 0, 1, 2, 2, 0, 2, 2, 4]));
        msg.push(2);
        let ptr = msg.len() as u32 + 12 + 2 + 13;
        msg.extend(words(&[ptr, u32::MAX, 1]));
        msg.extend([8, 0]);
        msg.extend([0; 13]);
        msg.extend(pattern());
        for len in 0..msg.len() {
            assert!(d.message(302, &msg[..len]).is_err());
        }
        assert_eq!(pixels(&d), &[0; 32]);
        d.message(302, &msg).unwrap();
        assert_eq!(
            pixels(&d).iter().step_by(4).copied().collect::<Vec<_>>(),
            [0, 3, 4, 3, 0, 1, 2, 1]
        );
    }

    #[test]
    fn pattern_opaque_and_rop3_use_source_and_mask_after_variable_brush() {
        for id in [303, 309] {
            let mut d = surface();
            let mut msg = base();
            let src = if id == 303 { 70 } else { 69 };
            msg.extend(words(&[src, 0, 0, 2, 2]));
            msg.push(2);
            let pat = src + pattern().len() as u32;
            msg.extend(words(&[pat, 1, 0]));
            if id == 303 {
                msg.extend([64, 0]); // brush XOR source
            } else {
                msg.push(0x3c); // P XOR S
            }
            msg.push(1);
            msg.extend([0; 9]);
            msg.extend(words(&[pat + pattern().len() as u32]));
            assert_eq!(msg.len(), src as usize);
            msg.extend(pattern());
            msg.extend(pattern());
            msg.extend(descriptor(0, 4, 2));
            msg.extend([1, 4]);
            msg.extend(words(&[4, 2, 1, 0]));
            msg.extend([0b0111, 0b1010]);
            d.message(id, &msg).unwrap();
            assert_eq!(
                pixels(&d).iter().step_by(4).copied().collect::<Vec<_>>(),
                [3, 0, 0, 0, 0, 0, 0, 7]
            );
        }
    }

    #[test]
    fn surface_pattern_snapshots_before_self_fill_and_rejects_bad_pointer() {
        let mut d = surface();
        d.message(304, &bitmap()).unwrap();
        let mut msg = base();
        msg.push(2);
        msg.extend(words(&[48, 0, 1]));
        msg.extend([8, 0]);
        msg.extend([0; 13]);
        msg.extend(descriptor(104, 4, 2));
        msg.extend(words(&[0]));
        assert!(d.message(302, &msg).is_err());
        msg[22] = 49;
        d.message(302, &msg).unwrap();
        assert_eq!(pixels(&d)[0], 11);
        assert_eq!(pixels(&d)[16], 22);
    }

    #[test]
    fn masks_respect_bit_order_stride_origin_clipping_and_inversion() {
        for (format, flags, data) in [(1, 4, [1, 0xff, 2, 0xff]), (2, 0, [0x40, 0xff, 0x80, 0xff])]
        {
            let mut d = surface();
            let mut msg = base();
            msg[20] = 1;
            msg.extend(words(&[1, 0, 1, 2, 4]));
            msg.push(1);
            msg.extend(words(&[u32::MAX, 0, 54]));
            msg.extend(descriptor(0, 2, 2));
            msg.extend([format, flags]);
            msg.extend(words(&[2, 2, 2, 0]));
            msg.extend(data);
            for size in 54..msg.len() {
                assert!(d.message(307, &msg[..size]).is_err());
            }
            assert_eq!(pixels(&d), &[0; 32]);
            d.message(307, &msg).unwrap();
            let white = |d: &Display| {
                pixels(d)
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|x| x[0])
                    .collect::<Vec<_>>()
            };
            assert_eq!(white(&d), [0, 0, 255, 0, 0, 255, 0, 0]);
            msg[41] = 0;
            d.message(307, &msg).unwrap();
            assert_eq!(white(&d), [0, 255, 255, 0, 0, 255, 255, 0]);
        }
    }
    #[test]
    fn color_key_and_premultiplied_alpha() {
        let mut d = surface();
        let mut white = base();
        white.extend([0; 13]);
        d.message(307, &white).unwrap();
        let mut img = descriptor(0, 1, 1);
        img.extend([9, 4]);
        img.extend(words(&[1, 1, 4, 0]));
        img.extend([128, 0, 0, 128]);
        let mut key = base();
        key.extend(words(&[49, 0, 0, 1, 1, 0, 128]));
        key.extend(&img);
        d.message(312, &key).unwrap();
        assert_eq!(pixels(&d), &[255; 32]);
        let mut alpha = base();
        alpha.extend([0, 255]);
        alpha.extend(words(&[43, 0, 0, 1, 1]));
        alpha.extend(img);
        d.message(313, &alpha).unwrap();
        assert_eq!(pixels(&d), [255, 127, 127, 255].repeat(8));
    }
    #[test]
    fn compressed_payloads_have_exact_boundaries() {
        let mut d = surface();
        let mut msg = copy(4, 1, 1);
        msg.extend(descriptor(101, 4, 1));
        msg.extend(34u32.to_le_bytes());
        for v in [0x20205a4cu32, 0x10001, 8, 4, 1, 16, 1] {
            msg.extend(v.to_be_bytes());
        }
        msg.extend([0, 1, 2, 3, 0x60, 0]);
        for n in 57..msg.len() {
            assert!(d.message(304, &msg[..n]).is_err());
        }
        d.message(304, &msg).unwrap();
        assert_eq!(pixels(&d), [1, 2, 3, 255].repeat(8));
        msg[65] = 109;
        assert!(matches!(d.message(304, &msg), Err(Error::Protocol)));
        msg[65] = 255;
        assert!(matches!(d.message(304, &msg), Err(Error::Encoding(255))));
    }
    #[test]
    fn jpeg_alpha_uses_separate_orientation_and_lengths() {
        let jpeg = include_bytes!("../../rfb-codec/src/testdata/tiny.jpg");
        let mut mask = Vec::new();
        for v in [0x20205a4cu32, 0x10001, 10, 8, 8, 32, 0] {
            mask.extend(v.to_be_bytes());
        }
        for a in [32u8, 64] {
            mask.push(31);
            mask.extend([a; 32]);
        }
        let mut data = descriptor(108, 8, 8);
        data.push(0);
        data.extend(words(&[
            jpeg.len() as u32,
            (jpeg.len() + mask.len()) as u32,
        ]));
        data.extend(jpeg);
        data.extend(mask);
        let mut images = draw_image::Images::default();
        let im = images.decode(&data, 0).unwrap();
        assert!(im.alpha);
        assert_eq!((im.data[3], im.data[255]), (64, 32));
        assert_eq!(&im.data[..3], &jpeg::decode(jpeg, 8, 8).unwrap()[..3]);
        data[18] = 1;
        assert!(images.decode(&data, 0).is_err());
        data[18] = 0;
        data.pop();
        assert!(images.decode(&data, 0).is_err());
    }
    fn glyphs(flags: u8, count: u16, background: bool) -> Vec<u8> {
        let mut msg = base();
        msg.extend(words(&[
            if background { 55 } else { 51 },
            0,
            0,
            if background { 2 } else { 0 },
            4,
        ]));
        msg.push(1);
        msg.extend(words(&[255]));
        if background {
            msg.push(1);
            msg.extend(words(&[0xff00]));
        } else {
            msg.push(0);
        }
        msg.extend([8, 0, 8, 0]);
        msg.extend(count.to_le_bytes());
        msg.push(flags);
        msg
    }

    fn glyph(msg: &mut Vec<u8>, w: u16, h: u16, data: &[u8]) {
        msg.extend(words(&[2, 0, u32::MAX, 0]));
        msg.extend(w.to_le_bytes());
        msg.extend(h.to_le_bytes());
        msg.extend(data);
    }

    fn blue(d: &Display) -> Vec<u8> {
        pixels(d).as_chunks::<4>().0.iter().map(|v| v[0]).collect()
    }

    #[test]
    fn text_is_atomic_and_respects_origin_background_and_row_order() {
        let mut d = surface();
        let mut msg = glyphs(1, 1, true);
        glyph(&mut msg, 3, 2, &[0x40, 0xa0]);
        for len in 0..msg.len() {
            assert!(d.message(311, &msg[..len]).is_err());
        }
        assert_eq!(pixels(&d), &[0; 32]);
        d.message(311, &msg).unwrap();
        assert_eq!(blue(&d), [0, 255, 0, 255, 0, 0, 255, 0]);
        assert_eq!(&pixels(&d)[..4], &[0, 255, 0, 255]);
        let mut a4 = glyphs(2 | 8, 1, false);
        glyph(&mut a4, 3, 2, &[0x18, 0xf0, 0x24, 0x60]);
        let mut d = surface();
        d.message(311, &a4).unwrap();
        assert_eq!(blue(&d), [0, 16, 128, 240, 0, 32, 64, 96]);
    }

    #[test]
    fn text_uses_maximum_coverage_even_for_overlapping_clips() {
        let mut msg = glyphs(4 | 8, 2, false);
        glyph(&mut msg, 4, 1, &[100, 200, 100, 255]);
        glyph(&mut msg, 4, 1, &[120, 40, 230, 255]);
        msg[20] = 1;
        msg.splice(21..21, words(&[2, 0, 1, 1, 3, 0, 1, 1, 3]));
        msg[57..61].copy_from_slice(&87u32.to_le_bytes());
        let mut d = surface();
        d.message(311, &msg).unwrap();
        assert_eq!(blue(&d), [0, 120, 200, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn patterned_text_uses_independent_brush_origins_and_validates_both_tiles() {
        let mut msg = base();
        msg.extend(words(&[71, 0, 0, 2, 4]));
        let mut body = vec![1, 0, 9];
        glyph(&mut body, 3, 2, &[0xa0, 0x40]);
        let tile = 71 + body.len() as u32;
        msg.push(2);
        msg.extend(words(&[tile, 1, 0]));
        msg.push(2);
        msg.extend(words(&[tile + pattern().len() as u32, 0, 1]));
        msg.extend([8, 0, 8, 0]);
        msg.extend(body);
        msg.extend(pattern());
        msg.extend(pattern());
        let mut d = surface();
        for len in 0..msg.len() {
            assert!(d.message(311, &msg[..len]).is_err());
        }
        assert_eq!(pixels(&d), &[0; 32]);
        d.message(311, &msg).unwrap();
        assert_eq!(blue(&d), [3, 2, 3, 2, 1, 2, 3, 2]);
    }

    #[test]
    fn patterned_cubic_stroke_is_curved_and_requires_control_point_triples() {
        let mut msg = base();
        msg.extend(words(&[43]));
        msg.extend([0, 2]);
        msg.extend(words(&[84, 0, 0]));
        msg.extend([8, 0, 8, 0]);
        msg.extend(words(&[1]));
        msg.push(1 | 2 | 16);
        msg.extend(words(&[4, 0, 0, 0, 16, 64, 16, 64, 0]));
        msg.extend(pattern());
        let mut d = surface();
        msg[48] = 3;
        assert!(d.message(310, &msg).is_err());
        msg[48] = 4;
        for len in 0..msg.len() {
            assert!(d.message(310, &msg[..len]).is_err());
        }
        assert_eq!(pixels(&d), &[0; 32]);
        d.message(310, &msg).unwrap();
        assert_eq!(blue(&d), [1, 0, 0, 2, 0, 4, 3, 0]);
        // Coincident controls and endpoints must terminate without painting.
        msg[52..84].fill(0);
        d.message(310, &msg).unwrap();
        assert_eq!(blue(&d), [1, 0, 0, 2, 0, 4, 3, 0]);
    }

    #[test]
    fn styled_strokes_count_clipped_pixels_and_restart_only_at_begin() {
        let mut msg = base();
        msg.extend(words(&[48]));
        msg.extend([8, 2]);
        msg.extend(words(&[40]));
        msg.push(1);
        msg.extend(words(&[255]));
        msg.extend([8, 0, 8, 0]);
        msg.extend(words(&[32, 16]));
        msg.extend(words(&[3]));
        msg.push(1);
        msg.extend(words(&[2, (-16i32) as u32, 0, 16, 0]));
        msg.push(2);
        msg.extend(words(&[1, 64, 0]));
        msg.push(3);
        msg.extend(words(&[2, 0, 16, 64, 16]));
        let mut d = surface();
        msg[40] = 0;
        assert!(d.message(310, &msg).is_err());
        msg[40] = 32;
        msg[27..31].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(d.message(310, &msg).is_err());
        msg[27..31].copy_from_slice(&40u32.to_le_bytes());
        assert_eq!(pixels(&d), &[0; 32]);
        d.message(310, &msg).unwrap();
        assert_eq!(blue(&d), [255, 0, 255, 255, 255, 255, 0, 255]);
        msg[25] |= 4;
        let mut d = surface();
        d.message(310, &msg).unwrap();
        assert_eq!(blue(&d), [0, 255, 0, 0, 0, 0, 255, 0]);
    }

    #[test]
    fn solid_strokes_continue_across_segments_and_exclude_last_pixel() {
        let mut msg = base();
        msg.extend(words(&[35]));
        msg.extend([0, 1]);
        msg.extend(words(&[255]));
        msg.extend([8, 0, 8, 0]);
        msg.extend(words(&[2]));
        msg.push(1);
        msg.extend(words(&[2, (-16i32) as u32, 0, 56, 0]));
        msg.push(2);
        msg.extend(words(&[1, 48, 16]));
        let mut d = surface();
        for len in 0..msg.len() {
            assert!(d.message(310, &msg[..len]).is_err());
        }
        msg[39] |= 16;
        assert!(d.message(310, &msg).is_err());
        assert_eq!(pixels(&d), &[0; 32]);
        msg[39] = 1;
        d.message(310, &msg).unwrap();
        assert_eq!(blue(&d), [255, 255, 255, 255, 0, 0, 0, 0]);
    }

    #[test]
    fn stroke_closes_to_start_and_bounds_work_for_extreme_points() {
        let mut msg = base();
        msg.extend(words(&[35]));
        msg.extend([0, 1]);
        msg.extend(words(&[255]));
        msg.extend([8, 0, 8, 0]);
        msg.extend(words(&[1]));
        msg.push(11);
        msg.extend(words(&[3, 0, 0, 32, 0, 32, 16]));
        let mut d = surface();
        let end = msg.len();
        msg[end - 4..].copy_from_slice(&i32::MAX.to_le_bytes());
        assert!(d.message(310, &msg).is_err());
        assert_eq!(pixels(&d), &[0; 32]);
        msg[end - 4..].copy_from_slice(&16u32.to_le_bytes());
        d.message(310, &msg).unwrap();
        assert_eq!(blue(&d), [255, 255, 255, 0, 0, 255, 255, 0]);
    }
}
