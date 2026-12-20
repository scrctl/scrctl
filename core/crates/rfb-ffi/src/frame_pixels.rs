//! Return-only encoding for the pixel-region accessors. Keep the standard
//! UniFFI optional byte sequence ABI used by existing mobile clients.
use crate::UniFfiTag;
use uniffi::{LowerReturn, MetadataBuffer, RustBuffer, RustCallError, TypeId};

pub(crate) struct FramePixels(Option<Vec<u8>>);

impl FramePixels {
    // UniFFI Option tag followed by a signed big-endian byte count.
    pub(crate) const PREFIX: [u8; 5] = [1, 0, 0, 0, 0];

    pub(crate) fn prefixed(bytes: Option<Vec<u8>>) -> Self {
        Self(bytes)
    }

    pub(crate) fn from_pixels(bytes: Option<Vec<u8>>) -> Self {
        Self(bytes.map(|pixels| {
            let mut out = Vec::with_capacity(Self::PREFIX.len() + pixels.len());
            out.extend_from_slice(&Self::PREFIX);
            out.extend_from_slice(&pixels);
            out
        }))
    }
}

impl TypeId<UniFfiTag> for FramePixels {
    const TYPE_ID_META: MetadataBuffer = <Option<Vec<u8>> as TypeId<UniFfiTag>>::TYPE_ID_META;
}

// SAFETY: the return type and bytes match UniFFI's Option<Vec<u8>> converter.
// RustBuffer owns the allocation and the foreign binding uses its usual free.
#[expect(
    unsafe_code,
    reason = "UniFFI requires its return ABI contract to be asserted"
)]
unsafe impl LowerReturn<UniFfiTag> for FramePixels {
    type ReturnType = RustBuffer;

    fn lower_return(value: Self) -> Result<RustBuffer, RustCallError> {
        let Some(mut buffer) = value.0 else {
            return Ok(RustBuffer::from_vec(vec![0]));
        };
        let len = i32::try_from(buffer.len() - Self::PREFIX.len())
            .expect("UniFFI byte sequence length exceeds i32");
        buffer[1..5].copy_from_slice(&len.to_be_bytes());
        Ok(RustBuffer::from_vec(buffer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uniffi::Lower;

    #[test]
    fn bulk_pixels_match_the_standard_converter() {
        for pixels in [
            None,
            Some(Vec::new()),
            Some(vec![0]),
            Some((0..=255).collect()),
            Some((0..65537).map(|i| (i ^ (i >> 8)) as u8).collect()),
        ] {
            let expected = <Option<Vec<u8>> as Lower<UniFfiTag>>::lower(pixels.clone());
            let actual = FramePixels::lower_return(FramePixels::from_pixels(pixels))
                .unwrap_or_else(|_| panic!("pixel encoding failed"));
            assert_eq!(actual.destroy_into_vec(), expected.destroy_into_vec());
        }
    }

    #[test]
    fn prefixed_regions_match_standard_wire_format() {
        use rfb_codec::{Framebuffer, Rect, copy_region_with_prefix};
        let mut fb = Framebuffer::new(71, 13);
        for (i, v) in fb.pixels_mut().iter_mut().enumerate() {
            *v = i as u8;
        }
        for scale in [0u16, 1, 2, 3, 4, 8, 64] {
            for x in 0..=4 {
                let rect = Rect {
                    x,
                    y: 3,
                    width: 67,
                    height: 10,
                };
                let bytes =
                    copy_region_with_prefix(&fb, rect, scale, &FramePixels::PREFIX).unwrap();
                let ptr = bytes.as_ptr();
                let actual = FramePixels::lower_return(FramePixels::prefixed(Some(bytes)))
                    .unwrap_or_else(|_| panic!())
                    .destroy_into_vec();
                assert_eq!(ptr, actual.as_ptr());
                let step = usize::from(scale.max(1));
                let mut pixels = Vec::new();
                for row in 3 / step..=12 / step {
                    for col in usize::from(x) / step..=usize::from(x + 66) / step {
                        let offset = (row * 71 + col) * step * 4;
                        pixels.extend_from_slice(&fb.pixels()[offset..offset + 4]);
                    }
                }
                assert_eq!(
                    actual,
                    <Option<Vec<u8>> as Lower<UniFfiTag>>::lower(Some(pixels)).destroy_into_vec()
                );
            }
        }
    }

    #[test]
    fn existing_mobile_bindings_accept_both_accessors() {
        assert_eq!(
            crate::uniffi_rfb_ffi_checksum_method_remotesession_copy_region(),
            60773
        );
        assert_eq!(
            crate::uniffi_rfb_ffi_checksum_method_remotesession_copy_region_scaled(),
            46113
        );
    }
}
