//! Experimental Apple viewer display configuration (0x1d, version 1).
//! This message is independent of the RFB desktop resize extension.

const HEADER: usize = 12;
const DISPLAY: usize = 156;
const MODE: usize = 28;
const MAX_MODES: usize = 200;
const MM_PER_PIXEL: f64 = 25.4 / 264.0;

/// Logical dimensions in points. HiDPI requests two pixels per point per axis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayMode {
    pub width: u16,
    pub height: u16,
    pub hidpi: bool,
}

/// One virtual SDR display. The media transport is configured separately.
pub struct SingleSdrDisplay<'a> {
    pub modes: &'a [DisplayMode],
    pub dynamic_resolution: bool,
}

impl SingleSdrDisplay<'_> {
    /// Encode the observed 60 Hz layout. Reject invalid dimensions instead of
    /// truncating to the 16-bit framebuffer dimensions supported by this client.
    pub fn encode(&self) -> Option<Vec<u8>> {
        if !(1..=MAX_MODES).contains(&self.modes.len()) {
            return None;
        }
        let size = DISPLAY + MODE * self.modes.len();
        let mut bytes = vec![0; HEADER + size];
        bytes[0] = 0x1d;
        bytes[2..4].copy_from_slice(&u16::try_from(HEADER + size - 4).ok()?.to_be_bytes());
        bytes[4..6].copy_from_slice(&1_u16.to_be_bytes());
        bytes[6..8].copy_from_slice(&1_u16.to_be_bytes());
        let display = &mut bytes[HEADER..];
        display[..2].copy_from_slice(&u16::try_from(size).ok()?.to_be_bytes());
        let name = b"Scrctl";
        display[2..2 + name.len()].copy_from_slice(name);
        display[122..126].copy_from_slice(&u32::from(self.dynamic_resolution).to_be_bytes());
        // Constant emitted for the first display by the native 27.2.1 viewer.
        display[150..154].copy_from_slice(&7_u32.to_be_bytes());
        display[154..156].copy_from_slice(&u16::try_from(self.modes.len()).ok()?.to_be_bytes());
        let (mut max_w, mut max_h) = (0, 0);
        for (mode, dst) in self
            .modes
            .iter()
            .zip(display[DISPLAY..].as_chunks_mut::<MODE>().0)
        {
            if mode.width == 0 || mode.height == 0 {
                return None;
            }
            let scale = if mode.hidpi { 2 } else { 1 };
            let w = u32::from(mode.width.checked_mul(scale)?);
            let h = u32::from(mode.height.checked_mul(scale)?);
            max_w = max_w.max(w);
            max_h = max_h.max(h);
            dst[0..4].copy_from_slice(&w.to_be_bytes());
            dst[4..8].copy_from_slice(&h.to_be_bytes());
            dst[8..12].copy_from_slice(&u32::from(mode.width).to_be_bytes());
            dst[12..16].copy_from_slice(&u32::from(mode.height).to_be_bytes());
            dst[16..24].copy_from_slice(&60_f64.to_be_bytes());
            // Leave HDR and other mode flags clear.
        }
        // macOS allocates the backing store only once. Reserve both
        // orientations before the first mode is applied.
        if self.dynamic_resolution && self.modes.len() == 1 {
            max_w = max_w.max(max_h).max(2560);
            max_h = max_w;
        }
        let mm = |pixels| ((f64::from(pixels) * MM_PER_PIXEL) as f32).to_be_bytes();
        display[130..134].copy_from_slice(&mm(max_w));
        display[134..138].copy_from_slice(&mm(max_h));
        display[138..142].copy_from_slice(&max_w.to_be_bytes());
        display[142..146].copy_from_slice(&max_h.to_be_bytes());
        Some(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HD: DisplayMode = DisplayMode {
        width: 1920,
        height: 1080,
        hidpi: false,
    };

    #[test]
    fn pixel_and_point_sizes_are_independent() {
        let packet = SingleSdrDisplay {
            modes: &[HD, DisplayMode { hidpi: true, ..HD }],
            dynamic_resolution: true,
        }
        .encode()
        .unwrap();
        assert_eq!(packet.len(), 224);
        assert_eq!(
            &packet[..14],
            &[29, 0, 0, 220, 0, 1, 0, 1, 0, 0, 0, 0, 0, 212]
        );
        assert_eq!(&packet[134..138], &[0, 0, 0, 1]);
        assert_eq!(
            &packet[142..146],
            &((3840.0 * 25.4 / 264.0) as f32).to_be_bytes()
        );
        assert_eq!(&packet[150..158], &[0, 0, 15, 0, 0, 0, 8, 112]);
        assert_eq!(&packet[162..168], &[0, 0, 0, 7, 0, 2]);
        assert_eq!(&packet[168..176], &[0, 0, 7, 128, 0, 0, 4, 56]);
        assert_eq!(
            &packet[196..212],
            &[0, 0, 15, 0, 0, 0, 8, 112, 0, 0, 7, 128, 0, 0, 4, 56]
        );
        assert_eq!(&packet[212..], &[0x40, 0x4e, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn rejects_empty_oversized_and_unrepresentable_modes() {
        let encode = |modes| {
            SingleSdrDisplay {
                modes,
                dynamic_resolution: false,
            }
            .encode()
        };
        assert!(encode(&[]).is_none());
        assert!(encode(&[HD; 201]).is_none());
        assert!(encode(&[DisplayMode { height: 0, ..HD }]).is_none());
        assert!(
            encode(&[DisplayMode {
                width: 32768,
                hidpi: true,
                ..HD
            }])
            .is_none()
        );
        assert_eq!(encode(&[HD; 200]).unwrap().len(), 5768);
    }
}

#[test]
fn dynamic_single_mode_reserves_both_orientations() {
    let modes = [DisplayMode {
        width: 720,
        height: 1536,
        hidpi: true,
    }];
    let packet = SingleSdrDisplay {
        modes: &modes,
        dynamic_resolution: true,
    }
    .encode()
    .unwrap();
    assert_eq!(&packet[150..154], &3072_u32.to_be_bytes());
    assert_eq!(&packet[154..158], &3072_u32.to_be_bytes());
    assert_eq!(&packet[168..172], &1440_u32.to_be_bytes());
}
