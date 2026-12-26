//! Clipboard image extraction, preferring the compositor's encoded bytes.

use std::borrow::Cow;

#[derive(Clone, Debug)]
pub struct ClipboardImage {
    pub media_type: String,
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

impl ClipboardImage {
    pub fn label(&self) -> String {
        format!("{}×{}", self.width, self.height)
    }
}

const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];

/// Upper bounds accepted from the clipboard. Beyond these the RGBA buffer
/// and the PNG re-encode would allocate hundreds of megabytes for what is
/// almost certainly a paste mistake, so they are refused up front.
const MAX_IMAGE_PIXELS: u64 = 50_000_000;
const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;

fn validate_image_size(width: u32, height: u32, bytes_len: usize) -> Result<(), String> {
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    if pixels > MAX_IMAGE_PIXELS || bytes_len > MAX_IMAGE_BYTES {
        return Err(format!(
            "clipboard image is too large: {width}x{height} ({pixels} pixels, {bytes_len} bytes; limits are {MAX_IMAGE_PIXELS} pixels and {MAX_IMAGE_BYTES} bytes)"
        ));
    }
    Ok(())
}

/// Read an image without accidentally choosing the text/URI flavour commonly
/// published alongside copied images.
pub fn read() -> Result<Option<ClipboardImage>, String> {
    // Tests must be deterministic and must not touch the host clipboard: a
    // screenshot the user just took would otherwise hijack text-paste tests
    // that drive the in-process GPUI clipboard mock. Image paste itself is
    // covered by tests calling `attach_image` directly.
    #[cfg(test)]
    return Ok(None);
    if let Some((media_type, bytes)) = read_wayland() {
        return decode_metadata(media_type, bytes).map(Some);
    }

    let mut clipboard = match arboard::Clipboard::new() {
        Ok(clipboard) => clipboard,
        Err(error) => return Err(error.to_string()),
    };
    match clipboard.get_image() {
        Ok(image) => {
            let width = image.width as u32;
            let height = image.height as u32;
            // Refuse oversized images before `into_owned()` copies the
            // RGBA buffer and PNG encoding multiplies it again.
            validate_image_size(width, height, image.bytes.len())?;
            let rgba: Cow<'_, [u8]> = image.bytes;
            let mut cursor = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgba8(
                image::RgbaImage::from_raw(width, height, rgba.into_owned())
                    .ok_or_else(|| "clipboard returned malformed RGBA data".to_string())?,
            )
            .write_to(&mut cursor, image::ImageFormat::Png)
            .map_err(|error| error.to_string())?;
            Ok(Some(ClipboardImage {
                media_type: "image/png".into(),
                bytes: cursor.into_inner(),
                width,
                height,
            }))
        }
        Err(arboard::Error::ContentNotAvailable) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn read_wayland() -> Option<(String, Vec<u8>)> {
    std::env::var_os("WAYLAND_DISPLAY")?;
    let listed = std::process::Command::new("wl-paste")
        .arg("--list-types")
        .output()
        .ok()?;
    if !listed.status.success() {
        return None;
    }
    let offered = String::from_utf8_lossy(&listed.stdout);
    let media_type = preferred_type(offered.lines())?;
    let read = std::process::Command::new("wl-paste")
        .args(["--no-newline", "--type", media_type])
        .output()
        .ok()?;
    (read.status.success() && !read.stdout.is_empty())
        .then(|| (media_type.to_string(), read.stdout))
}

fn decode_metadata(media_type: String, bytes: Vec<u8>) -> Result<ClipboardImage, String> {
    let reader = image::ImageReader::new(std::io::Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(|error| format!("could not identify clipboard image: {error}"))?;
    let (width, height) = reader
        .into_dimensions()
        .map_err(|error| format!("could not read clipboard image: {error}"))?;
    validate_image_size(width, height, bytes.len())?;
    Ok(ClipboardImage {
        media_type,
        bytes,
        width,
        height,
    })
}

/// Image bytes from another source, such as a file dropped on the window.
pub fn from_bytes(media_type: String, bytes: Vec<u8>) -> Result<ClipboardImage, String> {
    decode_metadata(media_type, bytes)
}

/// Decode encoded image bytes (PNG/JPEG/WebP/GIF) and write RGBA data to the
/// system clipboard. Tests validate decoding without touching the host clipboard.
pub fn write_encoded_image(bytes: &[u8]) -> Result<(), String> {
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| format!("could not identify image: {error}"))?;
    let (width, height) = reader
        .into_dimensions()
        .map_err(|error| format!("could not read image dimensions: {error}"))?;
    validate_image_size(width, height, bytes.len())?;
    let decoded = image::load_from_memory(bytes)
        .map_err(|error| format!("could not decode image: {error}"))?
        .to_rgba8();
    let (w, h) = (decoded.width() as usize, decoded.height() as usize);
    #[cfg(test)]
    {
        let _ = (w, h, decoded);
        return Ok(());
    }
    #[cfg(not(test))]
    {
        let mut clipboard = arboard::Clipboard::new().map_err(|error| error.to_string())?;
        clipboard
            .set_image(arboard::ImageData {
                width: w,
                height: h,
                bytes: Cow::Owned(decoded.into_raw()),
            })
            .map_err(|error| error.to_string())
    }
}

fn preferred_type<'a>(offered: impl IntoIterator<Item = &'a str>) -> Option<&'static str> {
    let offered: Vec<_> = offered.into_iter().collect();
    IMAGE_TYPES.into_iter().find(|wanted| {
        offered
            .iter()
            .any(|kind| kind.trim().eq_ignore_ascii_case(wanted))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_is_preferred_and_text_is_ignored() {
        assert_eq!(
            preferred_type(["image/jpeg", "image/png"]),
            Some("image/png")
        );
        assert_eq!(preferred_type(["text/plain", "text/uri-list"]), None);
    }

    #[test]
    fn oversized_images_are_rejected_before_decoding() {
        // Exactly at both limits is accepted.
        assert!(validate_image_size(10_000, 5_000, MAX_IMAGE_BYTES).is_ok());
        assert!(validate_image_size(1920, 1080, 1024).is_ok());
        // Pixel count over the cap.
        let error = validate_image_size(8000, 8000, 1024).unwrap_err();
        assert!(error.contains("too large"), "{error}");
        assert!(error.contains("8000x8000"), "{error}");
        // Raw byte count over the cap, even for modest dimensions.
        let error = validate_image_size(100, 100, MAX_IMAGE_BYTES + 1).unwrap_err();
        assert!(error.contains("too large"), "{error}");
        // Extreme dimensions saturate instead of overflowing the check.
        assert!(validate_image_size(u32::MAX, u32::MAX, 0).is_err());
    }
}
