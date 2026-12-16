//! Return-only encoding for the pixel-region accessors. Keep the standard
//! UniFFI optional byte sequence ABI used by existing mobile clients.
use crate::UniFfiTag;
use uniffi::{LowerReturn, MetadataBuffer, RustBuffer, RustCallError, TypeId};

pub(crate) struct FramePixels(pub(crate) Option<Vec<u8>>);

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
        let Some(bytes) = value.0 else {
            return Ok(RustBuffer::from_vec(vec![0]));
        };
        let len = i32::try_from(bytes.len()).expect("UniFFI byte sequence length exceeds i32");
        let mut buffer = Vec::with_capacity(5 + bytes.len());
        buffer.push(1);
        buffer.extend_from_slice(&len.to_be_bytes());
        buffer.extend_from_slice(&bytes);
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
            let actual = FramePixels::lower_return(FramePixels(pixels))
                .unwrap_or_else(|_| panic!("pixel encoding failed"));
            assert_eq!(actual.destroy_into_vec(), expected.destroy_into_vec());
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
