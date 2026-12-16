//! Composes independent display channels without duplicating their framebuffers.
use crate::{Error, Event, Rect, Result, Screen, display::Display};
use std::{collections::BTreeMap, sync::Mutex};
const MAX_PIXELS: usize = 16_777_216;
const MAX_CHANNELS: usize = 64;

pub(crate) struct Desktop {
    channels: BTreeMap<u8, Display>,
    layouts: BTreeMap<u8, Vec<Screen>>,
    seq: u64,
}
impl Desktop {
    pub fn new(primary: Display) -> Self {
        Self {
            channels: BTreeMap::from([(0, primary)]),
            layouts: BTreeMap::new(),
            seq: 0,
        }
    }
    fn geometry(&self) -> Option<(u16, u16)> {
        self.channels.get(&0)?.frame.as_ref()?;
        let mut width = 0usize;
        let mut height = 0usize;
        for d in self.channels.values() {
            if let Some(f) = &d.frame {
                width += usize::from(f.width());
                height = height.max(usize::from(f.height()));
            }
        }
        Some((width.try_into().ok()?, height.try_into().ok()?))
    }
    pub fn size(&self) -> Option<(u16, u16)> {
        self.geometry()
    }
    pub fn offset(&self, channel: u8) -> Option<(u16, u16)> {
        self.geometry()?;
        self.channels.get(&channel)?.frame.as_ref()?;
        let x: usize = self
            .channels
            .range(..channel)
            .filter_map(|(_, d)| d.frame.as_ref())
            .map(|f| usize::from(f.width()))
            .sum();
        Some((x.try_into().ok()?, 0))
    }
    pub fn pointer(&self, x: u16, y: u16) -> Option<(u8, u16, u16)> {
        self.geometry()?;
        let mut left = 0usize;
        for (&id, d) in &self.channels {
            if let Some(f) = &d.frame {
                let right = left + usize::from(f.width());
                if usize::from(x) >= left && usize::from(x) < right && y < f.height() {
                    return Some((id, (usize::from(x) - left) as u16, y));
                }
                left = right;
            }
        }
        None
    }
    pub fn copy_region(&self, rect: Rect, scale: u16) -> Option<Vec<u8>> {
        if self.channels.len() == 1 {
            return rfb_codec::copy_region_scaled_from(
                self.channels.get(&0)?.frame.as_ref()?,
                rect,
                scale,
            );
        }
        let (width, height) = self.geometry()?;
        let x = usize::from(rect.x);
        let y = usize::from(rect.y);
        let w = usize::from(rect.width);
        let h = usize::from(rect.height);
        if w == 0 || h == 0 || x + w > usize::from(width) || y + h > usize::from(height) {
            return None;
        }
        let scale = usize::from(scale.max(1));
        let (first_x, last_x) = (x / scale, (x + w - 1) / scale);
        let (first_y, last_y) = (y / scale, (y + h - 1) / scale);
        // Resolve the display for each sampled column once, not once per pixel.
        let mut columns = Vec::with_capacity(last_x - first_x + 1);
        let mut active = self.channels.values().filter_map(|d| d.frame.as_ref());
        let mut current = active.next();
        let mut left = 0usize;
        for col in first_x..=last_x {
            let sx = col * scale;
            while let Some(frame) = current {
                if sx < left + usize::from(frame.width()) {
                    break;
                }
                left += usize::from(frame.width());
                current = active.next();
            }
            columns.push(current.map(|frame| (frame, sx - left)));
        }
        let mut out = Vec::with_capacity((last_x - first_x + 1) * (last_y - first_y + 1) * 4);
        for row in first_y..=last_y {
            let sy = row * scale;
            for column in &columns {
                if let Some((frame, lx)) =
                    column.filter(|(frame, _)| sy < usize::from(frame.height()))
                {
                    let i = (sy * usize::from(frame.width()) + lx) * 4;
                    out.extend_from_slice(&frame.pixels()[i..i + 4]);
                } else {
                    out.extend_from_slice(&[0; 4]);
                }
            }
        }
        Some(out)
    }
    fn check_surface(&self, id: u8, b: &[u8]) -> Result<()> {
        let w = usize::try_from(crate::wire::u32_at(b, 4)?).map_err(|_| Error::Protocol)?;
        let h = usize::try_from(crate::wire::u32_at(b, 8)?).map_err(|_| Error::Protocol)?;
        if w == 0 || h == 0 || w > u16::MAX as usize || h > u16::MAX as usize {
            return Err(Error::Protocol);
        }
        let mut total = w.checked_mul(h).ok_or(Error::Protocol)?;
        if crate::wire::u32_at(b, 0)? != 0 {
            let used: usize = self.channels.values().map(Display::scratch_pixels).sum();
            return if total <= MAX_PIXELS.saturating_sub(used) {
                Ok(())
            } else {
                Err(Error::Protocol)
            };
        }
        let mut sum_w = w;
        let mut max_h = h;
        for (&other, d) in &self.channels {
            if other != id
                && let Some(f) = &d.frame
            {
                let a = usize::from(f.width());
                let b = usize::from(f.height());
                total = total.checked_add(a * b).ok_or(Error::Protocol)?;
                sum_w += a;
                max_h = max_h.max(b);
            }
        }
        if total > MAX_PIXELS
            || sum_w > u16::MAX as usize
            || sum_w
                .checked_mul(max_h)
                .filter(|&n| n <= MAX_PIXELS)
                .is_none()
        {
            return Err(Error::Protocol);
        }
        Ok(())
    }
    fn next_seq(&mut self) -> Result<u64> {
        self.seq = self.seq.checked_add(1).ok_or(Error::Protocol)?;
        Ok(self.seq)
    }
    fn layout(&self, w: u16, h: u16) -> Vec<Screen> {
        let active: Vec<_> = self
            .channels
            .iter()
            .filter(|(_, d)| d.frame.is_some())
            .collect();
        if active.len() == 1 {
            let id = *active[0].0;
            if let Some(layout) = self.layouts.get(&id) {
                return layout
                    .iter()
                    .map(|s| Screen {
                        id: s.id,
                        rect: s.rect,
                        flags: s.flags,
                    })
                    .collect();
            }
        }
        let mut x = 0u16;
        let mut out = Vec::new();
        for (&id, d) in active {
            let f = d.frame.as_ref().expect("active frame");
            out.push(Screen {
                id: u32::from(id),
                rect: Rect {
                    x,
                    y: 0,
                    width: f.width(),
                    height: f.height(),
                },
                flags: 0,
            });
            x += f.width();
        }
        debug_assert!(x == w && h > 0);
        out
    }
    fn damage(&mut self, channel: u8, mut rects: Vec<Rect>) -> Result<Vec<Event>> {
        if rects.is_empty() {
            return Ok(Vec::new());
        }
        let Some((x, y)) = self.offset(channel) else {
            return Ok(Vec::new());
        };
        for r in &mut rects {
            r.x += x;
            r.y += y;
        }
        Ok(vec![Event::Frame(self.next_seq()?, rects)])
    }

    // Caller holds the session's paint ordering guard through publication.
    // Only writers take that guard. The framebuffer mutex is never held
    // while waiting on MediaCodec, VideoToolbox or a software JPEG decoder.
    pub async fn video(
        surface: &Mutex<Self>,
        channel: u8,
        kind: u16,
        packet: Vec<u8>,
    ) -> Result<Vec<Event>> {
        let (mut streams, size) = {
            let mut desktop = surface.lock().map_err(|_| Error::Closed)?;
            let display = desktop.channels.get_mut(&channel).ok_or(Error::Protocol)?;
            let frame = display.frame.as_ref().ok_or(Error::Protocol)?;
            (
                std::mem::take(&mut display.streams),
                (frame.width(), frame.height()),
            )
        };
        // At most one job per session. A cancelled task cannot paint a late
        // frame: the worker owns only the compressed packet and decoder state.
        let (streams, decoded) = tokio::task::spawn_blocking(move || {
            let decoded = streams.decode(kind, &packet, size);
            (streams, decoded)
        })
        .await
        .map_err(|_| Error::Closed)?;
        let mut desktop = surface.lock().map_err(|_| Error::Closed)?;
        let display = desktop.channels.get_mut(&channel).ok_or(Error::Protocol)?;
        display.streams = streams;
        let frame = display.frame.as_mut().ok_or(Error::Protocol)?;
        if (frame.width(), frame.height()) != size {
            return Err(Error::Protocol);
        }
        let rects = decoded?.paint(frame, &mut display.streams);
        desktop.damage(channel, rects)
    }

    pub fn message(&mut self, channel: u8, kind: u16, b: &[u8]) -> Result<Vec<Event>> {
        if !self.channels.contains_key(&channel) && self.channels.len() >= MAX_CHANNELS {
            return Err(Error::Protocol);
        }
        if kind == 314 {
            self.check_surface(channel, b)?;
        }
        let before = self.geometry();
        let had = self
            .channels
            .get(&channel)
            .and_then(|d| d.frame.as_ref())
            .is_some();
        let event = self.channels.entry(channel).or_default().message(kind, b)?;
        let has = self
            .channels
            .get(&channel)
            .and_then(|d| d.frame.as_ref())
            .is_some();
        if matches!(event, Some(Event::Resized(..))) || (had && !has) {
            self.layouts.remove(&channel);
        }
        let after = self.geometry();
        if let Some(Event::Layout(_, _, screens)) = event.as_ref() {
            self.layouts.insert(
                channel,
                screens
                    .iter()
                    .map(|s| Screen {
                        id: s.id,
                        rect: s.rect,
                        flags: s.flags,
                    })
                    .collect(),
            );
        }
        let mut out = Vec::new();
        if before != after || had != has {
            if let Some((w, h)) = after {
                out.push(Event::Resized(w, h));
                out.push(Event::Layout(w, h, self.layout(w, h)));
                let seq = self.next_seq()?;
                out.push(Event::Frame(
                    seq,
                    vec![Rect {
                        x: 0,
                        y: 0,
                        width: w,
                        height: h,
                    }],
                ));
            }
            if after.is_none() && before.is_some() {
                out.push(Event::Resized(0, 0));
                out.push(Event::Layout(0, 0, Vec::new()));
            }
            return Ok(out);
        }
        match event {
            Some(Event::Frame(_, rects)) => return self.damage(channel, rects),
            Some(Event::Layout(..)) => {
                if let Some((w, h)) = after {
                    out.push(Event::Layout(w, h, self.layout(w, h)));
                }
            }
            Some(Event::Resized(..)) => {
                if let Some((w, h)) = after {
                    out.push(Event::Resized(w, h));
                    out.push(Event::Layout(w, h, self.layout(w, h)));
                    out.push(Event::Frame(
                        self.next_seq()?,
                        vec![Rect {
                            x: 0,
                            y: 0,
                            width: w,
                            height: h,
                        }],
                    ));
                }
            }
            Some(e) => out.push(e),
            None => (),
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn words(xs: &[u32]) -> Vec<u8> {
        xs.iter().flat_map(|n| n.to_le_bytes()).collect()
    }
    fn create(d: &mut Desktop, id: u8, w: u32, h: u32) -> Vec<Event> {
        d.message(id, 314, &words(&[0, w, h, 32, 1])).unwrap()
    }
    fn paint(d: &mut Desktop, id: u8, w: u32, h: u32) -> Vec<Event> {
        let mut b = words(&[0, 0, 0, h, w]);
        b.push(0);
        b.extend([0; 13]);
        d.message(id, 307, &b).unwrap()
    }
    #[test]
    fn scratch_surfaces_preserve_head_layout_and_share_a_budget() {
        let mut d = Desktop::new(Display::default());
        create(&mut d, 0, 4, 2);
        d.message(0, 317, &words(&[0x10001, 7, 0, 4, 2, 0, 0, 0]))
            .unwrap();
        let scratch = words(&[1, 4, 2, 32, 0]);
        for channel in [0, 2] {
            assert!(d.message(channel, 314, &scratch).unwrap().is_empty());
        }
        assert_eq!(d.size(), Some((4, 2)));
        assert_eq!(d.layout(4, 2)[0].id, 7);
        assert!(d.message(2, 314, &words(&[2, 4096, 4096, 32, 0])).is_err());
        assert_eq!(d.channels[&2].scratch_pixels(), 8);
        assert!(d.message(0, 315, &words(&[1])).unwrap().is_empty());
        assert_eq!(d.channels[&0].scratch_pixels(), 0);
        assert_eq!(d.channels[&2].scratch_pixels(), 8);
    }
    #[test]
    fn side_by_side_mapping_and_copy() {
        let mut d = Desktop::new(Display::default());
        create(&mut d, 0, 3, 2);
        create(&mut d, 2, 2, 1);
        assert_eq!(d.size(), Some((5, 2)));
        assert_eq!(d.offset(2), Some((3, 0)));
        assert_eq!(d.pointer(2, 1), Some((0, 2, 1)));
        assert_eq!(d.pointer(3, 0), Some((2, 0, 0)));
        assert_eq!(d.pointer(4, 1), None);
        d.channels
            .get_mut(&0)
            .unwrap()
            .frame
            .as_mut()
            .unwrap()
            .pixels_mut()
            .fill(7);
        d.channels
            .get_mut(&2)
            .unwrap()
            .frame
            .as_mut()
            .unwrap()
            .pixels_mut()
            .fill(9);
        let rect = Rect {
            x: 2,
            y: 0,
            width: 3,
            height: 2,
        };
        assert_eq!(
            d.copy_region(rect, 1).unwrap(),
            [vec![7; 4], vec![9; 8], vec![7; 4], vec![0; 8]].concat()
        );
        assert_eq!(
            d.copy_region(rect, 2).unwrap(),
            [vec![7; 4], vec![9; 4]].concat()
        );
        assert!(
            d.copy_region(
                Rect {
                    x: 5,
                    y: 0,
                    width: 1,
                    height: 1
                },
                1
            )
            .is_none()
        );
    }
    #[test]
    fn translated_damage_and_unique_sequence() {
        let mut d = Desktop::new(Display::default());
        let e = create(&mut d, 0, 3, 2);
        let a = match e.last().unwrap() {
            Event::Frame(n, _) => *n,
            _ => panic!(),
        };
        let e = create(&mut d, 7, 2, 1);
        let b = match e.last().unwrap() {
            Event::Frame(n, _) => *n,
            _ => panic!(),
        };
        let e = paint(&mut d, 7, 2, 1);
        let (c, r) = match &e[0] {
            Event::Frame(n, r) => (*n, r[0]),
            _ => panic!(),
        };
        assert!(a < b && b < c);
        assert_eq!(
            r,
            Rect {
                x: 3,
                y: 0,
                width: 2,
                height: 1
            }
        );
        let e = d.message(7, 315, &0u32.to_le_bytes()).unwrap();
        assert!(matches!(e.first(), Some(Event::Resized(3, 2))));
        assert_eq!(d.pointer(3, 0), None);
    }
    #[test]
    fn reject_composite_overflow_before_allocation() {
        let mut d = Desktop::new(Display::default());
        create(&mut d, 0, 4096, 2048);
        assert!(d.message(1, 314, &words(&[0, 4096, 2049, 32, 1])).is_err());
        assert_eq!(d.size(), Some((4096, 2048)));
        assert!(!d.channels.contains_key(&1));
    }
    #[test]
    fn primary_destroy_emits_empty_layout() {
        let mut d = Desktop::new(Display::default());
        create(&mut d, 0, 3, 2);
        let e = d.message(0, 315, &0u32.to_le_bytes()).unwrap();
        assert!(matches!(e.first(), Some(Event::Resized(0, 0))));
        assert!(d.size().is_none());
    }
    #[test]
    fn single_channel_layout_restored_after_secondary_leaves() {
        let mut d = Desktop::new(Display::default());
        create(&mut d, 0, 4, 2);
        let input = words(&[0x20002, 0, 0, 2, 2, 0, 0, 0, 1, 0, 2, 2, 2, 0, 0]);
        let e = d.message(0, 317, &input).unwrap();
        assert!(matches!(&e[0], Event::Layout(4,2,heads) if heads.len()==2 && heads[1].rect.x==2));
        create(&mut d, 3, 1, 2);
        let e = d.message(3, 315, &0u32.to_le_bytes()).unwrap();
        assert!(matches!(&e[1], Event::Layout(4,2,heads) if heads.len()==2 && heads[1].rect.x==2));
    }
}
