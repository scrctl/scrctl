use super::{Error, Result};
use std::io::Cursor;
use zune_jpeg::{
    JpegDecoder,
    zune_core::{colorspace::ColorSpace, options::DecoderOptions},
};

pub(super) fn decode(data: &[u8], width: usize, height: usize) -> Result<Vec<u8>> {
    // Do not allocate a full JPEG image before validating its dimensions
    // against the bounded SPICE descriptor.
    let options = DecoderOptions::default()
        .set_max_width(width)
        .set_max_height(height)
        .set_strict_mode(true)
        .jpeg_set_out_colorspace(ColorSpace::BGRA);
    let mut decoder = JpegDecoder::new_with_options(Cursor::new(data), options);
    decoder.decode_headers().map_err(|_| Error::Protocol)?;
    let info = decoder.info().ok_or(Error::Protocol)?;
    if usize::from(info.width) != width || usize::from(info.height) != height {
        return Err(Error::Protocol);
    }
    let pixels = decoder.decode().map_err(|_| Error::Protocol)?;
    if pixels.len() == width * height {
        return Ok(pixels.into_iter().flat_map(|v| [v, v, v, 255]).collect());
    }
    if pixels.len() != width * height * 4 {
        return Err(Error::Protocol);
    }
    Ok(pixels)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn jpeg_channels_and_descriptor() {
        let image = include_bytes!("../../rfb-codec/src/testdata/tiny.jpg");
        let expected = JpegDecoder::new(Cursor::new(&image[..])).decode().unwrap();
        let actual = decode(image, 8, 8).unwrap();
        assert_eq!(actual.len(), 256);
        for (px, rgb) in actual
            .as_chunks::<4>()
            .0
            .iter()
            .zip(expected.as_chunks::<3>().0.iter())
        {
            assert_eq!(*px, [rgb[2], rgb[1], rgb[0], 255]);
        }
        assert!(decode(image, 9, 8).is_err());
        assert!(decode(image, 7, 8).is_err());
        assert!(decode(&image[..10], 8, 8).is_err());
    }
}
