//! Pictures of the bot: checking, scaling and converting them.

use crate::{Error, Result};
use image::{
    DynamicImage, ImageFormat, ImageReader, Limits, Rgba, RgbaImage,
    codecs::{jpeg::JpegEncoder, png::PngDecoder, webp::WebPDecoder},
    imageops::{self, FilterType},
};
use std::io::Cursor;

pub const ICON_MAX_BYTES: usize = 2 << 20;
const ICON_MAX_SIDE: u32 = 2048;
const ICON_SIDE: u32 = 512;
const JPEG_QUALITY: u8 = 92;

fn invalid(what: &str) -> Error {
    Error::new(400, "invalid_icon", what)
}

fn decode(bytes: &[u8], formats: &[ImageFormat], max_side: Option<u32>) -> Result<DynamicImage> {
    let unreadable = || invalid("The picture cannot be read.");
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    if !reader.format().is_some_and(|f| formats.contains(&f)) {
        return Err(invalid("Use another picture format."));
    }
    let mut limits = Limits::default();
    (limits.max_image_width, limits.max_image_height) = (max_side, max_side);
    reader.limits(limits);
    reader.decode().map_err(|_| unreadable())
}

/// An icon the owner uploaded, as a square PNG.
pub fn icon(bytes: &[u8]) -> Result<Vec<u8>> {
    if bytes.len() > ICON_MAX_BYTES {
        return Err(invalid("The picture can have at most 2 MiB."));
    }
    let moves = PngDecoder::new(Cursor::new(bytes)).is_ok_and(|d| d.is_apng().unwrap_or(true))
        || WebPDecoder::new(Cursor::new(bytes)).is_ok_and(|d| d.has_animation());
    if moves {
        return Err(invalid("Use a picture that does not move."));
    }
    let formats = [ImageFormat::Png, ImageFormat::Jpeg, ImageFormat::WebP];
    let picture = decode(bytes, &formats, Some(ICON_MAX_SIDE)).map_err(|e| Error {
        message: format!("{} It must be a PNG, JPEG or WebP of at most 2048 px per side.", e.message),
        ..e
    })?;
    let side = picture.width().min(picture.height());
    let (left, top) = ((picture.width() - side) / 2, (picture.height() - side) / 2);
    let mut out = Cursor::new(vec![]);
    // Cut before scaling: a long narrow picture would grow to gigabytes otherwise.
    picture
        .crop_imm(left, top, side, side)
        .resize_exact(ICON_SIDE, ICON_SIDE, FilterType::Lanczos3)
        .into_rgba8()
        .write_to(&mut out, ImageFormat::Png)
        .map_err(|e| Error::internal(format!("icon not written: {e}")))?;
    Ok(out.into_inner())
}

/// The JPEG that Telegram takes. Transparent parts become white.
pub fn jpeg(bytes: &[u8]) -> Result<Vec<u8>> {
    let picture = decode(bytes, &[ImageFormat::Png, ImageFormat::Jpeg, ImageFormat::Gif], None)?.into_rgba8();
    let mut flat = RgbaImage::from_pixel(picture.width(), picture.height(), Rgba([255; 4]));
    imageops::overlay(&mut flat, &picture, 0, 0);
    let mut out = vec![];
    DynamicImage::ImageRgba8(flat)
        .into_rgb8()
        .write_with_encoder(JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY))
        .map_err(|e| Error::internal(format!("picture not converted: {e}")))?;
    Ok(out)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn png(width: u32, height: u32) -> Vec<u8> {
        let mut out = Cursor::new(vec![]);
        RgbaImage::from_pixel(width, height, Rgba([10, 20, 30, 0])).write_to(&mut out, ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn icons_become_square_pngs() {
        let out = icon(&png(300, 100)).unwrap();
        let read = image::load_from_memory(&out).unwrap();
        assert_eq!((read.width(), read.height(), image::guess_format(&out).unwrap()), (512, 512, ImageFormat::Png));
        assert!(icon(&png(2048, 1)).is_ok());
        for bad in [png(2049, 1), b"GIF89a".to_vec(), vec![], vec![0; ICON_MAX_BYTES + 1]] {
            assert_eq!(icon(&bad).unwrap_err().code, "invalid_icon");
        }
    }

    #[test]
    fn transparent_parts_turn_white() {
        let out = jpeg(&png(8, 8)).unwrap();
        assert_eq!(image::guess_format(&out).unwrap(), ImageFormat::Jpeg);
        let pixel = *image::load_from_memory(&out).unwrap().into_rgb8().get_pixel(4, 4);
        assert!(pixel.0.iter().all(|c| *c > 250), "{pixel:?}");
    }
}
