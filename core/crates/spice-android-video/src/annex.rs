#[derive(Default)]
pub struct Unit<'a> {
    pub sps: Option<&'a [u8]>,
    pub pps: Option<&'a [u8]>,
    pub slices: Option<&'a [u8]>,
}

// SPICE sends one Annex B access unit, possibly with several slices.
// MediaCodec receives the parameter sets in its configuration exactly once.
pub fn parse(data: &[u8]) -> Option<Unit<'_>> {
    if data.is_empty() || data.len() > 16 * 1024 * 1024 {
        return None;
    }
    let mut unit = Unit::default();
    let mut pos = 0;
    let mut count = 0;
    while pos < data.len() {
        count += 1;
        if count > 4096 {
            return None;
        }
        let rest = &data[pos..];
        let header = rest
            .strip_prefix(&[0, 0, 0, 1])
            .or_else(|| rest.strip_prefix(&[0, 0, 1]))?;
        let first = *header.first()?;
        if first & 0x80 != 0 {
            return None;
        }
        let mut end = header
            .windows(3)
            .position(|w| w == [0, 0, 1])
            .unwrap_or(header.len());
        if end < header.len() && end > 0 && header[end - 1] == 0 {
            end -= 1;
        }
        if end == 0 {
            return None;
        }
        let nal = &header[..end];
        match first & 31 {
            7 | 8 => {
                if unit.slices.is_some() || nal.len() < 2 || nal.len() > 65536 {
                    return None;
                }
                let slot = if first & 31 == 7 {
                    &mut unit.sps
                } else {
                    &mut unit.pps
                };
                if slot.replace(nal).is_some_and(|old| old != nal) {
                    return None;
                }
            }
            1 | 5 => {
                unit.slices.get_or_insert(rest);
            }
            6 | 9..=12 => {}
            _ => return None,
        }
        pos = data.len() - header.len() + end;
    }
    Some(unit)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mixed_prefixes_and_multiple_slices() {
        let data = [
            0, 0, 1, 9, 16, 0, 0, 0, 1, 103, 1, 0, 0, 3, 1, 0, 0, 1, 104, 2, 0, 0, 0, 1, 101, 3, 0,
            0, 1, 65, 4,
        ];
        let unit = parse(&data).unwrap();
        assert_eq!(unit.sps, Some(&data[9..15]));
        assert_eq!(unit.pps, Some(&data[18..20]));
        assert_eq!(unit.slices, Some(&data[20..]));
        assert!(parse(&data[..20]).unwrap().slices.is_none());
    }
    #[test]
    fn validates_probe_and_rejects_truncated_or_mixed_config() {
        let unit = parse(include_bytes!("red-320x240.h264")).unwrap();
        assert!(unit.sps.is_some() && unit.pps.is_some() && unit.slices.is_some());
        for bad in [
            &[][..],
            &[0, 0, 1],
            &[0, 0, 1, 0x80],
            &[1, 2, 3],
            &[0, 0, 1, 103],
            &[0, 0, 1, 65, 4, 0, 0, 1, 103, 5],
            &[0, 0, 1, 103, 2, 0, 0, 1, 103, 3],
        ] {
            assert!(parse(bad).is_none());
        }
    }
}
