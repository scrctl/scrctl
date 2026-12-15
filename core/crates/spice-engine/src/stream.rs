//! MJPEG runs in display-channel order. This client does not advertise
//! STREAM_REPORT and submits each decoded frame immediately, without an
//! audio clock or an additional queue of decoded images.
use super::{
    Clip, Error, Framebuffer, Rect, Result, bounds, draw, draw_image::Image, jpeg, rect, small,
    u32_at,
};
use std::collections::HashMap;

const MJPEG: u8 = 1;
const MAX_STREAMS: usize = 64;

#[derive(Default)]
pub(super) struct Streams(HashMap<u32, Stream>);

struct Stream {
    top_down: bool,
    base: Geometry,
    clip: Clip,
    tables: jpeg::Tables,
}

#[derive(Clone, Copy)]
struct Geometry {
    width: u16,
    height: u16,
    src: Rect,
    dst: Rect,
}

fn size(b: &[u8], at: usize) -> Result<(u16, u16)> {
    let w = small(b, at)?;
    let h = small(b, at + 4)?;
    bounds(w, h)?;
    Ok((w, h))
}

fn clip(b: &[u8], at: usize, f: &Framebuffer) -> Result<Clip> {
    let (clip, end) = Clip::parse(b, at, f.width(), f.height())?;
    if end != b.len() {
        return Err(Error::Protocol);
    }
    Ok(clip)
}

impl Streams {
    pub(super) fn clear(&mut self) {
        self.0.clear();
    }

    pub(super) fn destroy(&mut self, b: &[u8]) -> Result<()> {
        if b.len() != 4 {
            return Err(Error::Protocol);
        }
        self.0.remove(&u32_at(b, 0)?);
        Ok(())
    }

    pub(super) fn handle(&mut self, f: &mut Framebuffer, id: u16, b: &[u8]) -> Result<Vec<Rect>> {
        if id == 122 {
            let key = u32_at(b, 4)?;
            if self.0.len() >= MAX_STREAMS || self.0.contains_key(&key) {
                return Err(Error::Protocol);
            }
            let flags = *b.get(8).ok_or(Error::Protocol)?;
            let codec = *b.get(9).ok_or(Error::Protocol)?;
            if u32_at(b, 0)? != 0 || flags & !1 != 0 || codec != MJPEG {
                return Err(Error::Unsupported(id));
            }
            // stamp occupies bytes 10..18 in the packed wire structure.
            let (width, height) = size(b, 18)?;
            let (sw, sh) = size(b, 26)?;
            if sw > width || sh > height {
                return Err(Error::Protocol);
            }
            let src = Rect {
                x: 0,
                y: 0,
                width: sw,
                height: sh,
            };
            let dst = rect(b, 34, f.width(), f.height())?;
            let stream = Stream {
                top_down: flags & 1 != 0,
                base: Geometry {
                    width,
                    height,
                    src,
                    dst,
                },
                clip: clip(b, 50, f)?,
                tables: jpeg::Tables::default(),
            };
            self.0.insert(key, stream);
            return Ok(Vec::new());
        }
        let stream = self.0.get_mut(&u32_at(b, 0)?).ok_or(Error::Protocol)?;
        // Every DATA header has a multimedia timestamp following the id.
        // DATA_SIZED overrides geometry for this frame alone.
        let (geometry, offset) = match id {
            124 => {
                stream.clip = clip(b, 4, f)?;
                return Ok(Vec::new());
            }
            123 => (stream.base, 8),
            316 => {
                let (width, height) = size(b, 8)?;
                let src = Rect {
                    x: 0,
                    y: 0,
                    width,
                    height,
                };
                let dst = rect(b, 16, f.width(), f.height())?;
                (
                    Geometry {
                        width,
                        height,
                        src,
                        dst,
                    },
                    32,
                )
            }
            _ => return Err(Error::Unsupported(id)),
        };
        let n = u32_at(b, offset)? as usize;
        let data = &b[offset + 4..];
        if data.len() != n {
            return Err(Error::Protocol);
        }
        let Geometry {
            width,
            height,
            src,
            dst,
        } = geometry;
        let clips = stream.clip.visible(dst, f.width(), f.height())?;
        // A fully occluded frame may still redefine a table used next time.
        let jpeg = stream.tables.frame(data)?;
        if !clips.is_empty() {
            let pixels = jpeg::decode(&jpeg, usize::from(width), usize::from(height))?;
            let image = Image {
                width,
                height,
                bytes: 4,
                stride: usize::from(width) * 4,
                flip: !stream.top_down,
                alpha: false,
                data: pixels.into(),
            };
            draw::video(f, image, src, dst, &clips);
        }
        Ok(clips)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Event, display::Display};
    const FRAME: &[u8] = include_bytes!("../../rfb-codec/src/testdata/tiny.jpg");
    fn words(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }
    fn display() -> Display {
        let mut d = Display::default();
        d.message(314, &words(&[0, 16, 8, 32, 1])).unwrap();
        d
    }
    fn create(id: u32) -> Vec<u8> {
        let mut msg = words(&[0, id]);
        msg.extend([1, MJPEG]);
        msg.extend([0; 8]);
        msg.extend(words(&[8, 8, 8, 8, 0, 0, 8, 8]));
        msg.push(0);
        msg
    }
    fn data(id: u32, bytes: &[u8]) -> Vec<u8> {
        let mut msg = words(&[id, 1234, bytes.len() as u32]);
        msg.extend(bytes);
        msg
    }
    fn area(event: Option<Event>, seq: u64) -> Rect {
        let Some(Event::Frame(n, damage)) = event else {
            panic!("missing damage")
        };
        assert_eq!(n, seq);
        assert_eq!(damage.len(), 1);
        damage[0]
    }
    #[test]
    fn sized_frames_intersect_current_clip_without_replacing_geometry() {
        let mut d = display();
        d.message(122, &create(7)).unwrap();
        let mut msg = words(&[7]);
        msg.push(1);
        msg.extend(words(&[1, 0, 6, 8, 10]));
        d.message(124, &msg).unwrap();
        let mut sized = words(&[7, 1234, 8, 8, 0, 8, 8, 16, FRAME.len() as u32]);
        sized.extend(FRAME);
        let right = Rect {
            x: 8,
            y: 0,
            width: 2,
            height: 8,
        };
        assert_eq!(area(d.message(316, &sized).unwrap(), 1), right);
        let left = Rect { x: 6, ..right };
        assert_eq!(area(d.message(123, &data(7, FRAME)).unwrap(), 2), left);
        let f = d.frame.as_ref().unwrap();
        let bgra = jpeg::decode(FRAME, 8, 8).unwrap();
        assert_eq!(&f.pixels()[..24], &[0; 24]);
        assert_eq!(&f.pixels()[24..32], &bgra[24..32]);
        assert_eq!(&f.pixels()[32..40], &bgra[..8]);
        assert_eq!(&f.pixels()[40..64], &[0; 24]);
        d.message(124, &[7, 0, 0, 0, 0]).unwrap();
        assert_eq!(area(d.message(123, &data(7, FRAME)).unwrap(), 3).width, 8);
    }
    #[test]
    fn abbreviated_frames_restore_only_their_own_tables() {
        let mut d = display();
        let mut clipped = create(4);
        clipped[50] = 1;
        clipped.extend(0u32.to_le_bytes());
        d.message(122, &clipped).unwrap();
        assert!(d.message(123, &data(4, FRAME)).unwrap().is_none());
        let start = FRAME.windows(2).position(|m| m == [0xff, 0xc0]).unwrap();
        let mut abbrev = vec![0xff, 0xd8];
        abbrev.extend(&FRAME[start..]); // no DQT
        d.message(124, &[4, 0, 0, 0, 0]).unwrap();
        assert_eq!(area(d.message(123, &data(4, &abbrev)).unwrap(), 1).width, 8);
        d.message(122, &create(5)).unwrap();
        assert!(d.message(123, &data(5, &abbrev)).is_err());
        d.message(125, &4u32.to_le_bytes()).unwrap();
        assert!(d.message(123, &data(4, FRAME)).is_err());
        d.message(122, &create(4)).unwrap();
        assert!(d.message(123, &data(4, &abbrev)).is_err());
        d.message(126, &[]).unwrap();
        assert!(d.message(123, &data(5, FRAME)).is_err());
    }
    #[test]
    fn bottom_up_video_scales_with_clipping() {
        let mut f = Framebuffer::new(2, 4);
        let image = Image {
            width: 1,
            height: 2,
            bytes: 4,
            stride: 4,
            alpha: false,
            flip: true,
            data: vec![0, 0, 0, 255, 200, 0, 0, 255].into(),
        };
        let src = Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 2,
        };
        let dst = Rect {
            x: 0,
            y: 0,
            width: 2,
            height: 4,
        };
        draw::video(
            &mut f,
            image,
            src,
            dst,
            &[Rect {
                x: 1,
                width: 1,
                ..dst
            }],
        );
        let values = f.pixels().iter().step_by(4).copied().collect::<Vec<_>>();
        assert_eq!(values, [0, 200, 0, 150, 0, 50, 0, 0]);
    }
    #[test]
    fn rejects_bad_streams_without_painting_or_reusing_destroyed_state() {
        let mut d = display();
        let mut msg = create(8);
        for n in 0..msg.len() {
            assert!(d.message(122, &msg[..n]).is_err());
        }
        msg[9] = 2;
        assert!(matches!(d.message(122, &msg), Err(Error::Unsupported(122))));
        msg[9] = 1;
        msg[26] = 9;
        assert!(d.message(122, &msg).is_err());
        d.message(122, &create(8)).unwrap();
        let packet = data(8, FRAME);
        for n in 0..packet.len() {
            assert!(d.message(123, &packet[..n]).is_err());
        }
        let mut sized = words(&[8, 0, 7, 8, 0, 0, 8, 8, FRAME.len() as u32]);
        sized.extend(FRAME);
        assert!(d.message(316, &sized).is_err());
        assert_eq!(d.frame.as_ref().unwrap().pixels(), &[0; 512]);
        d.message(315, &0u32.to_le_bytes()).unwrap();
        d.message(314, &words(&[0, 16, 8, 32, 1])).unwrap();
        assert!(d.message(123, &packet).is_err());
    }
}
