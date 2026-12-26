//! Decode broker-supplied inline Base64 PNG icons (RFC §2.3) off the UI thread.
use image::ImageReader;
use std::io::Cursor;

#[derive(Debug, PartialEq)]
pub struct Icon {
    pub pixels: image::RgbaImage,
    #[cfg(target_os = "macos")]
    pub png: Vec<u8>,
}

impl Icon {
    /// Validate and decode a DDP 0.1 `ApplicationInfo.icon_png` string (strict
    /// RFC 4648 Base64, <= 64 KiB decoded PNG, `IHDR` dimensions `1..=256`).
    pub fn load(icon_png: &str) -> Result<Self, String> {
        dictation_api::validate_icon_png(icon_png).map_err(|e| e.to_string())?;
        let bytes = dictation_api::decode_base64(icon_png).map_err(|e| e.to_string())?;
        let mut reader = ImageReader::with_format(Cursor::new(&bytes), image::ImageFormat::Png);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(dictation_api::MAX_ICON_DIMENSION);
        limits.max_image_height = Some(dictation_api::MAX_ICON_DIMENSION);
        limits.max_alloc = Some(4 * 1024 * 1024);
        reader.limits(limits);
        let pixels = reader
            .decode()
            .map_err(|e| e.to_string())?
            .resize(64, 64, image::imageops::FilterType::Lanczos3)
            .to_rgba8();
        Ok(Self {
            pixels,
            #[cfg(target_os = "macos")]
            png: bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageEncoder;

    fn encode_rgba_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(width, height, image::Rgba(rgba));
        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(
                img.as_raw(),
                img.width(),
                img.height(),
                image::ExtendedColorType::Rgba8,
            )
            .unwrap();
        bytes
    }

    #[test]
    fn valid_base64_png_decodes_to_bounded_rgba_bitmap() {
        let raw = encode_rgba_png(16, 16, [255, 0, 0, 255]);
        let b64 = dictation_api::encode_png_base64(&raw).unwrap();
        let icon = Icon::load(&b64).unwrap();
        assert_eq!(icon.pixels.dimensions(), (64, 64));
        assert_eq!(icon.pixels.get_pixel(32, 32).0, [255, 0, 0, 255]);
        #[cfg(target_os = "macos")]
        assert_eq!(icon.png, raw);
    }

    #[test]
    fn rejects_non_png_urls_paths_svg_and_oversized_icons() {
        let raw = encode_rgba_png(8, 8, [0, 128, 255, 255]);
        let b64 = dictation_api::encode_png_base64(&raw).unwrap();

        // Data URLs, file paths, HTTP URLs, and raw/base64 SVG are all rejected.
        assert!(Icon::load(&format!("data:image/png;base64,{b64}")).is_err());
        assert!(Icon::load("data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'/>").is_err());
        assert!(Icon::load(&dictation_api::encode_base64(
            b"<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'/>"
        ))
        .is_err());
        assert!(Icon::load("/usr/share/icons/app.png").is_err());
        assert!(Icon::load("relative.png").is_err());
        assert!(Icon::load("https://example.com/icon.png").is_err());

        // Whitespace in Base64 rejected.
        assert!(Icon::load(&format!("{b64}\n")).is_err());
        assert!(Icon::load(&format!(" {b64}")).is_err());

        // Dimensions > 256 rejected.
        let big_dim = encode_rgba_png(257, 16, [1, 2, 3, 255]);
        assert!(Icon::load(&dictation_api::encode_base64(&big_dim)).is_err());

        // Decoded payload > 64 KiB rejected.
        let mut oversized = raw.clone();
        oversized.resize(dictation_api::MAX_ICON_BYTES + 1, 0);
        assert!(Icon::load(&dictation_api::encode_base64(&oversized)).is_err());

        // Truncated/corrupt PNG body after valid IHDR fails image decode.
        let truncated = &raw[..33];
        assert!(Icon::load(&dictation_api::encode_base64(truncated)).is_err());
    }
}
