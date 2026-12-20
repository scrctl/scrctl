//! Video decoding runs in display-channel order. This client does not advertise
//! STREAM_REPORT and submits each decoded frame immediately, without an
//! audio clock or an additional queue of decoded images.
use super::{
    Clip, Error, Framebuffer, Rect, Result, bounds, draw, draw_image::Image, jpeg, rect, small,
    u32_at,
};
use std::collections::HashMap;

#[cfg(target_os = "android")]
use spice_android_video::Decoder as AvcDecoder;
#[cfg(target_vendor = "apple")]
use spice_apple_video::Decoder as AvcDecoder;

const MJPEG: u8 = 1;
const MAX_STREAMS: usize = 64;

#[derive(Default)]
pub(crate) struct Streams {
    entries: HashMap<u32, Stream>,
    // At most one prior surface per channel, never one per stream.
    spare: Vec<u8>,
}

struct Stream {
    top_down: bool,
    base: Geometry,
    clip: Clip,
    decoder: Decoder,
}

enum Decoder {
    Mjpeg(Box<jpeg::Tables>),
    #[cfg(any(target_vendor = "apple", target_os = "android"))]
    H264(AvcDecoder),
}

impl Decoder {
    fn frame(
        &mut self,
        data: &[u8],
        width: u16,
        height: u16,
        visible: bool,
        _spare: &mut Vec<u8>,
    ) -> Result<Option<Vec<u8>>> {
        match self {
            Self::Mjpeg(tables) => {
                // A fully occluded frame may redefine tables used next time.
                let frame = tables.frame(data)?;
                visible
                    .then(|| jpeg::decode(&frame, width.into(), height.into()))
                    .transpose()
            }
            // Decode occluded reference pictures too. Only presentation is skipped.
            #[cfg(any(target_vendor = "apple", target_os = "android"))]
            Self::H264(decoder) => {
                let ready = decoder
                    .decode_into(data, width, height, visible.then_some(&mut *_spare))
                    .map_err(|_| Error::Protocol)?;
                Ok(ready.then(|| std::mem::take(_spare)))
            }
        }
    }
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
        self.entries.clear();
        self.spare = Vec::new();
    }

    pub(super) fn destroy(&mut self, b: &[u8]) -> Result<()> {
        if b.len() != 4 {
            return Err(Error::Protocol);
        }
        self.entries.remove(&u32_at(b, 0)?);
        self.spare = Vec::new();
        Ok(())
    }

    pub(super) fn handle(&mut self, f: &mut Framebuffer, id: u16, b: &[u8]) -> Result<Vec<Rect>> {
        if id == 122 {
            let key = u32_at(b, 4)?;
            if self.entries.len() >= MAX_STREAMS || self.entries.contains_key(&key) {
                return Err(Error::Protocol);
            }
            let flags = *b.get(8).ok_or(Error::Protocol)?;
            let codec = *b.get(9).ok_or(Error::Protocol)?;
            if u32_at(b, 0)? != 0 || flags & !1 != 0 {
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
                decoder: match codec {
                    MJPEG => Decoder::Mjpeg(Box::default()),
                    #[cfg(any(target_vendor = "apple", target_os = "android"))]
                    3 => {
                        #[cfg(target_os = "android")]
                        if !spice_android_video::available() {
                            return Err(Error::Unsupported(id));
                        }
                        // Limit concurrent native sessions separately from lightweight MJPEG.
                        if self
                            .entries
                            .values()
                            .filter(|s| matches!(s.decoder, Decoder::H264(_)))
                            .count()
                            >= 4
                        {
                            return Err(Error::Unsupported(id));
                        }
                        Decoder::H264(AvcDecoder::new())
                    }
                    _ => return Err(Error::Unsupported(id)),
                },
            };
            self.entries.insert(key, stream);
            return Ok(Vec::new());
        }
        if id == 124 {
            let stream = self
                .entries
                .get_mut(&u32_at(b, 0)?)
                .ok_or(Error::Protocol)?;
            stream.clip = clip(b, 4, f)?;
            return Ok(Vec::new());
        }
        Ok(self.decode(id, b, (f.width(), f.height()))?.paint(f, self))
    }

    // No surface references cross the codec boundary. The session can lend
    // the channel's decoder state to a blocking worker while readers continue
    // to use the last complete framebuffer.
    pub(crate) fn decode(&mut self, id: u16, b: &[u8], (w, h): (u16, u16)) -> Result<Decoded> {
        let stream = self
            .entries
            .get_mut(&u32_at(b, 0)?)
            .ok_or(Error::Protocol)?;
        // DATA_SIZED overrides geometry for this frame alone.
        let (geometry, offset) = match id {
            123 => (stream.base, 8),
            316 => {
                let (width, height) = size(b, 8)?;
                let src = Rect {
                    x: 0,
                    y: 0,
                    width,
                    height,
                };
                let dst = rect(b, 16, w, h)?;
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
            width, height, dst, ..
        } = geometry;
        let clips = stream.clip.visible(dst, w, h)?;
        let pixels =
            stream
                .decoder
                .frame(data, width, height, !clips.is_empty(), &mut self.spare)?;
        Ok(Decoded {
            geometry,
            clips,
            pixels,
            flip: !stream.top_down,
            recycle: !matches!(stream.decoder, Decoder::Mjpeg(_)),
        })
    }
}

pub(crate) struct Decoded {
    geometry: Geometry,
    clips: Vec<Rect>,
    pixels: Option<Vec<u8>>,
    flip: bool,
    recycle: bool,
}

impl Decoded {
    pub(crate) fn paint(self, f: &mut Framebuffer, streams: &mut Streams) -> Vec<Rect> {
        let Some(mut pixels) = self.pixels else {
            // A parameter-only access unit must not publish stale damage.
            return Vec::new();
        };
        let Geometry {
            width,
            height,
            src,
            dst,
        } = self.geometry;
        let full = Rect {
            x: 0,
            y: 0,
            width: f.width(),
            height: f.height(),
        };
        // An unscaled top-down surface can become the framebuffer itself.
        // Padded, flipped, clipped and partially covered images still blit.
        if !self.flip
            && (width, height) == (full.width, full.height)
            && src == full
            && dst == full
            && self.clips.as_slice() == [full]
            && f.swap_pixels(&mut pixels)
        {
            if self.recycle {
                streams.spare = pixels;
            }
        } else if !self.clips.is_empty() {
            let image = Image {
                width,
                height,
                bytes: 4,
                stride: usize::from(width) * 4,
                flip: self.flip,
                alpha: false,
                data: pixels.into(),
            };
            draw::video(f, image, src, dst, &self.clips);
        }
        self.clips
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
    fn only_complete_top_down_pictures_exchange_the_surface() {
        let mut f = Framebuffer::new(2, 2);
        let mut streams = Streams::default();
        let full = Rect {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
        };
        let picture = |pixels, flip, clip| Decoded {
            geometry: Geometry {
                width: 2,
                height: 2,
                src: full,
                dst: full,
            },
            pixels: Some(pixels),
            clips: vec![clip],
            flip,
            recycle: true,
        };
        let mut too_short = vec![1; 15];
        assert!(!f.swap_pixels(&mut too_short));
        assert_eq!(too_short, [1; 15]);
        let first = f.pixels().as_ptr();
        let pixels = vec![17; 16];
        let second = pixels.as_ptr();
        assert_eq!(
            picture(pixels, false, full).paint(&mut f, &mut streams),
            [full]
        );
        assert_eq!(f.pixels().as_ptr(), second);
        assert_eq!(streams.spare.as_ptr(), first);
        assert_eq!(f.pixels(), [17; 16]);

        let top = Rect { height: 1, ..full };
        picture(vec![13; 16], false, top).paint(&mut f, &mut streams);
        assert_eq!(f.pixels().as_ptr(), second);
        assert_eq!(&f.pixels()[..8], &[13; 8]);
        assert_eq!(&f.pixels()[8..], &[17; 8]);
        picture((0..16).collect(), true, full).paint(&mut f, &mut streams);
        assert_eq!(f.pixels().as_ptr(), second);
        assert_eq!(f.pixels()[0], 8);
        assert_eq!(f.pixels()[8], 0);
        streams.clear();
        assert_eq!(streams.spare.capacity(), 0);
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
    fn opaque_bgra_spans_respect_padding_flip_and_offset() {
        let mut f = Framebuffer::new(4, 3);
        let image = Image {
            width: 3,
            height: 2,
            bytes: 4,
            stride: 16,
            flip: true,
            alpha: false,
            data: (0..8)
                .flat_map(|n| [n, 42, 0, 255])
                .collect::<Vec<_>>()
                .into(),
        };
        let src = Rect {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
        };
        let dst = Rect { x: 1, y: 1, ..src };
        draw::video(
            &mut f,
            image,
            src,
            dst,
            &[Rect {
                x: 2,
                width: 1,
                ..dst
            }],
        );
        let mut expected = [0; 48];
        expected[24..28].copy_from_slice(&[5, 42, 0, 255]);
        expected[40..44].copy_from_slice(&[1, 42, 0, 255]);
        assert_eq!(f.pixels(), expected);
    }

    #[cfg(target_vendor = "apple")]
    #[test]
    fn hidden_h264_reference_survives_until_visible_delta() {
        let mut d = Display::default();
        d.message(314, &words(&[0, 64, 48, 32, 1])).unwrap();
        let mut msg = words(&[0, 6]);
        msg.extend([1, 3]);
        msg.extend([0; 8]);
        msg.extend(words(&[64, 48, 64, 48, 0, 0, 48, 64]));
        msg.extend([1, 0, 0, 0, 0]);
        d.message(122, &msg).unwrap();
        let key = include_bytes!("../../spice-apple-video/tests/data/ip-frame-0.h264");
        let delta = include_bytes!("../../spice-apple-video/tests/data/ip-frame-1.h264");
        assert!(d.message(123, &data(6, key)).unwrap().is_none());
        assert!(d.frame.as_ref().unwrap().pixels().iter().all(|&v| v == 0));
        d.message(124, &[6, 0, 0, 0, 0]).unwrap();
        let damage = area(d.message(123, &data(6, delta)).unwrap(), 1);
        assert_eq!((damage.width, damage.height), (64, 48));
        assert!(
            d.frame
                .as_ref()
                .unwrap()
                .pixels()
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| p[3] == 255)
        );
    }

    #[test]
    #[cfg(not(target_os = "android"))]
    fn h264_negotiation_matches_decoder_and_damage() {
        let mut d = Display::default();
        d.message(314, &words(&[0, 64, 32, 32, 1])).unwrap();
        let mut msg = words(&[0, 3]);
        msg.extend([1, 3]);
        msg.extend([0; 8]);
        msg.extend(words(&[64, 32, 64, 32, 0, 0, 32, 64]));
        msg.push(0);
        #[cfg(not(target_vendor = "apple"))]
        assert!(matches!(d.message(122, &msg), Err(Error::Unsupported(122))));
        #[cfg(target_vendor = "apple")]
        {
            d.message(122, &msg).unwrap();
            let frame = include_bytes!("../../spice-apple-video/tests/data/blue-64x32.h264");
            let damage = area(d.message(123, &data(3, frame)).unwrap(), 1);
            assert_eq!((damage.width, damage.height), (64, 32));
            let pixels = d.frame.as_ref().unwrap().pixels();
            assert!(pixels[0] > 180 && pixels[2] < 60 && pixels[3] == 255);
            d.message(125, &3u32.to_le_bytes()).unwrap();
            assert!(d.message(123, &data(3, frame)).is_err());
        }
    }
    #[cfg(target_os = "android")]
    #[test]
    fn android_avc_negotiation_and_surface() {
        let mut d = Display::default();
        d.message(314, &words(&[0, 320, 240, 32, 1])).unwrap();
        let mut msg = words(&[0, 3]);
        msg.extend([1, 3]);
        msg.extend([0; 8]);
        msg.extend(words(&[320, 240, 320, 240, 0, 0, 240, 320]));
        msg.push(0);
        if !spice_android_video::available() {
            assert!(matches!(d.message(122, &msg), Err(Error::Unsupported(122))));
            return;
        }
        d.message(122, &msg).unwrap();
        let frame = include_bytes!("../../spice-android-video/src/red-320x240.h264");
        let damage = area(d.message(123, &data(3, frame)).unwrap(), 1);
        assert_eq!((damage.width, damage.height), (320, 240));
        assert!(
            d.frame
                .as_ref()
                .unwrap()
                .pixels()
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| p[2] > 215 && p[1] < 40 && p[0] < 40 && p[3] == 255)
        );
        let first = d.frame.as_ref().unwrap().pixels().as_ptr();
        let spare = d.streams.spare.as_ptr();
        // A hidden reference consumes codec output but cannot change the visible picture.
        d.message(124, &[3, 0, 0, 0, 1, 0, 0, 0, 0]).unwrap();
        assert!(d.message(123, &data(3, frame)).unwrap().is_none());
        assert_eq!(d.frame.as_ref().unwrap().pixels().as_ptr(), first);
        d.message(124, &[3, 0, 0, 0, 0]).unwrap();
        area(d.message(123, &data(3, frame)).unwrap(), 2);
        assert_eq!(d.frame.as_ref().unwrap().pixels().as_ptr(), spare);
        assert_eq!(d.streams.spare.as_ptr(), first);
        d.message(125, &3u32.to_le_bytes()).unwrap();
        assert_eq!(d.streams.spare.capacity(), 0);
        assert!(d.message(123, &data(3, frame)).is_err());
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
    #[test]
    fn video_wait_does_not_lock_readers_and_commit_translates_damage() {
        use crate::desktop::Desktop;
        use std::sync::Mutex;
        // Occupy the only blocking worker so we can examine a pending
        // decode deterministically without adding sleeps or codec hooks.
        let rt = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        rt.block_on(async {
            let mut desktop = Desktop::new(display());
            desktop.message(2, 314, &words(&[0, 16, 8, 32, 1])).unwrap();
            desktop.message(2, 122, &create(7)).unwrap();
            let surface = Mutex::new(desktop);
            let (unblock, wait) = std::sync::mpsc::channel();
            let worker = tokio::task::spawn_blocking(move || wait.recv());
            let task = Desktop::video(&surface, 2, 123, data(7, FRAME));
            tokio::pin!(task);
            tokio::select! {
                biased;
                _ = &mut task => panic!("decode ran on the reader's executor"),
                _ = std::future::ready(()) => {}
            }
            let region = Rect {
                x: 16,
                y: 0,
                width: 8,
                height: 8,
            };
            let before = surface.try_lock().unwrap().copy_region(region, 1).unwrap();
            assert_eq!(before, vec![0; 8 * 8 * 4]);
            unblock.send(()).unwrap();
            worker.await.unwrap().unwrap();
            let events = task.await.unwrap();
            assert!(matches!(&events[..],[Event::Frame(2,rs)] if rs == &[region]));
            let expected = jpeg::decode(FRAME, 8, 8).unwrap();
            assert_eq!(
                surface.lock().unwrap().copy_region(region, 1).unwrap(),
                expected
            );
            // A malformed size must not paint or lose the per-stream tables.
            assert!(
                Desktop::video(&surface, 2, 123, words(&[7, 0, 1]))
                    .await
                    .is_err()
            );
            let mut sized = words(&[7, 0, 8, 8, 0, 8, 8, 16, FRAME.len() as u32]);
            sized.extend(FRAME);
            let next = Desktop::video(&surface, 2, 316, sized).await.unwrap();
            assert!(matches!(&next[..],[Event::Frame(3,rs)] if rs == &[Rect{x:24,..region}]));
            surface
                .lock()
                .unwrap()
                .message(2, 125, &words(&[7]))
                .unwrap();
            assert!(
                Desktop::video(&surface, 2, 123, data(7, FRAME))
                    .await
                    .is_err()
            );
        });
    }
}
