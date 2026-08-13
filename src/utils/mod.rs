//! Shared utility helpers.

use crate::config::ImageRecognitionConfig;
use base64::prelude::*;
use fast_image_resize::images::Image as ResizeImage;
use fast_image_resize::Resizer;
use image::codecs::jpeg::JpegEncoder;
use image::{
    DynamicImage, GenericImageView, ImageBuffer, ImageDecoder, ImageReader, Limits, Rgb, RgbaImage,
};
use std::io::Cursor;

/// A decoded inline image plus the MIME type supplied by its input wrapper.
struct InlineImage {
    bytes: Vec<u8>,
    mime: String,
}

/// Resolve an image input into a value usable in an OpenAI-compatible
/// `image_url` content part.
///
/// If `image` is an `http(s)://` URL it is returned unchanged. If it is a path
/// to a local file, the file is read and encoded as a `data:` URI with the
/// guessed MIME type. If it already looks like a `data:` URI it is returned
/// unchanged. Otherwise the input is validated as raw base64 data, normalized,
/// and wrapped in a `data:image/png;base64,` URI.
///
/// # Errors
///
/// Returns an error if a local file path is given but cannot be read.
pub fn resolve_image_input(image: &str) -> crate::error::Result<String> {
    let trimmed = image.trim();
    if trimmed.is_empty() {
        return Err(crate::error::Error::config("image input cannot be empty"));
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Ok(trimmed.to_string());
    }
    if trimmed.starts_with("data:") {
        return Ok(trimmed.to_string());
    }
    // Treat as a local file path if it exists on disk.
    let path = std::path::Path::new(trimmed);
    if path.is_file() {
        let bytes = std::fs::read(path)?;
        let mime = mime_from_ext(path);
        let b64 = BASE64_STANDARD.encode(&bytes);
        return Ok(format!("data:{mime};base64,{b64}"));
    }
    // If the input looks like a file path (contains a path separator or has a
    // file extension) but the file does not exist, return an error rather than
    // silently treating the path as raw base64 data.
    if looks_like_path(trimmed) {
        return Err(crate::error::Error::config(format!(
            "image file not found: {trimmed}"
        )));
    }
    // Fall back to validated raw base64, accepting either padded or unpadded
    // standard encoding. Re-encoding guarantees upstream receives canonical
    // padding instead of surfacing a remote "incorrect padding" error.
    let bytes = BASE64_STANDARD
        .decode(trimmed)
        .or_else(|_| BASE64_STANDARD_NO_PAD.decode(trimmed))
        .map_err(|error| {
            crate::error::Error::config(format!(
                "image input is neither an existing file nor valid base64: {error}"
            ))
        })?;
    Ok(format!(
        "data:image/png;base64,{}",
        BASE64_STANDARD.encode(bytes)
    ))
}

/// Resolve an image for vision inference and adaptively compress large inline
/// images according to `config`.
///
/// HTTP(S) URLs are passed through unchanged. Local files, data URIs, and raw
/// base64 are decoded to bytes; inputs at or below the configured threshold
/// are returned byte-for-byte, while larger decodable JPEG/PNG/WebP images are
/// resized if needed and encoded as high-quality JPEG. The compressed output
/// replaces the original only when it is strictly smaller.
///
/// # Errors
///
/// Returns an error for malformed data URIs, invalid base64, or missing files.
/// Decode/compression failures fall back to the original image bytes.
pub fn resolve_image_input_for_recognition(
    image: &str,
    config: &ImageRecognitionConfig,
) -> crate::error::Result<String> {
    let trimmed = image.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Ok(trimmed.to_string());
    }

    let inline = decode_inline_image(trimmed)?;
    if !config.compression_enabled
        || inline.bytes.len() as u64 <= config.compression_threshold_bytes
    {
        return Ok(encode_data_uri(&inline.mime, &inline.bytes));
    }

    match compress_image_for_recognition(&inline.bytes, config) {
        Ok(compressed) if compressed.len() < inline.bytes.len() => {
            tracing::info!(
                original_bytes = inline.bytes.len(),
                compressed_bytes = compressed.len(),
                saved_percent = 100usize
                    .saturating_sub(compressed.len().saturating_mul(100) / inline.bytes.len()),
                max_long_edge = config.compression_max_long_edge,
                jpeg_quality = config.compression_jpeg_quality,
                "compressed image recognition input"
            );
            Ok(encode_data_uri("image/jpeg", &compressed))
        }
        Ok(_) => {
            tracing::debug!(
                original_bytes = inline.bytes.len(),
                "image compression did not reduce input size; keeping original bytes"
            );
            Ok(encode_data_uri(&inline.mime, &inline.bytes))
        }
        Err(error) => {
            tracing::warn!(
                original_bytes = inline.bytes.len(),
                %error,
                "image compression failed; keeping original bytes"
            );
            Ok(encode_data_uri(&inline.mime, &inline.bytes))
        }
    }
}

fn decode_inline_image(image: &str) -> crate::error::Result<InlineImage> {
    if image.is_empty() {
        return Err(crate::error::Error::config("image input cannot be empty"));
    }
    if let Some(data) = image.strip_prefix("data:") {
        let (metadata, payload) = data.split_once(',').ok_or_else(|| {
            crate::error::Error::config("image data URI is missing the comma separator")
        })?;
        if !metadata
            .split(';')
            .skip(1)
            .any(|parameter| parameter.eq_ignore_ascii_case("base64"))
        {
            return Err(crate::error::Error::config(
                "image data URI must use base64 encoding",
            ));
        }
        let mime = metadata.split(';').next().unwrap_or("image/png").trim();
        let bytes = decode_base64_image(payload)?;
        return Ok(InlineImage {
            bytes,
            mime: mime.to_string(),
        });
    }

    let path = std::path::Path::new(image);
    if path.is_file() {
        return Ok(InlineImage {
            bytes: std::fs::read(path)?,
            mime: mime_from_ext(path).to_string(),
        });
    }
    if looks_like_path(image) {
        return Err(crate::error::Error::config(format!(
            "image file not found: {image}"
        )));
    }

    Ok(InlineImage {
        bytes: decode_base64_image(image)?,
        mime: "image/png".to_string(),
    })
}

fn decode_base64_image(encoded: &str) -> crate::error::Result<Vec<u8>> {
    BASE64_STANDARD
        .decode(encoded.trim())
        .or_else(|_| BASE64_STANDARD_NO_PAD.decode(encoded.trim()))
        .map_err(|error| {
            crate::error::Error::config(format!(
                "image input is neither an existing file nor valid base64: {error}"
            ))
        })
}

fn encode_data_uri(mime: &str, bytes: &[u8]) -> String {
    format!("data:{mime};base64,{}", BASE64_STANDARD.encode(bytes))
}

fn compress_image_for_recognition(
    bytes: &[u8],
    config: &ImageRecognitionConfig,
) -> crate::error::Result<Vec<u8>> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| crate::error::Error::config(format!("invalid image data: {error}")))?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(32_768);
    limits.max_image_height = Some(32_768);
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    let mut decoder = reader
        .into_decoder()
        .map_err(|error| crate::error::Error::config(format!("unsupported image data: {error}")))?;
    let (decoded_width, decoded_height) = decoder.dimensions();
    let decoded_bytes = u64::from(decoded_width)
        .saturating_mul(u64::from(decoded_height))
        .saturating_mul(u64::from(decoder.color_type().bytes_per_pixel()));
    if decoded_width > 32_768 || decoded_height > 32_768 || decoded_bytes > 256 * 1024 * 1024 {
        return Err(crate::error::Error::config(format!(
            "decoded image exceeds preprocessing limits: {decoded_width}x{decoded_height}, approximately {decoded_bytes} bytes"
        )));
    }
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder)
        .map_err(|error| crate::error::Error::config(format!("could not decode image: {error}")))?;
    image.apply_orientation(orientation);

    let (width, height) = image.dimensions();
    let long_edge = width.max(height);
    let rgb_source = DynamicImage::ImageRgb8(flatten_alpha_on_white(&image));
    let resized = if long_edge > config.compression_max_long_edge {
        let (new_width, new_height) =
            scaled_dimensions(width, height, config.compression_max_long_edge);
        resize_image(&rgb_source, new_width, new_height)?
    } else {
        rgb_source
    };

    let rgb = resized.to_rgb8();
    let mut compressed = Vec::new();
    JpegEncoder::new_with_quality(&mut compressed, config.compression_jpeg_quality)
        .encode_image(&rgb)
        .map_err(|error| {
            crate::error::Error::config(format!("could not encode compressed image: {error}"))
        })?;
    Ok(compressed)
}

fn flatten_alpha_on_white(image: &DynamicImage) -> image::RgbImage {
    if !image.has_alpha() {
        return image.to_rgb8();
    }
    let (width, height) = image.dimensions();
    let mut white = RgbaImage::from_pixel(width, height, image::Rgba([255, 255, 255, 255]));
    image::imageops::overlay(&mut white, &image.to_rgba8(), 0, 0);
    DynamicImage::ImageRgba8(white).to_rgb8()
}

fn scaled_dimensions(width: u32, height: u32, max_long_edge: u32) -> (u32, u32) {
    if width >= height {
        let scaled_height = u64::from(height) * u64::from(max_long_edge) / u64::from(width.max(1));
        (
            max_long_edge,
            u32::try_from(scaled_height).unwrap_or(1).max(1),
        )
    } else {
        let scaled_width = u64::from(width) * u64::from(max_long_edge) / u64::from(height.max(1));
        (
            u32::try_from(scaled_width).unwrap_or(1).max(1),
            max_long_edge,
        )
    }
}

fn resize_image(
    image: &DynamicImage,
    width: u32,
    height: u32,
) -> crate::error::Result<DynamicImage> {
    let mut destination = ResizeImage::new(width, height, fast_image_resize::PixelType::U8x3);
    Resizer::new()
        .resize(image, &mut destination, None)
        .map_err(|error| crate::error::Error::config(format!("could not resize image: {error}")))?;

    let resized = ImageBuffer::<Rgb<u8>, Vec<u8>>::from_raw(
        destination.width(),
        destination.height(),
        destination.into_vec(),
    )
    .ok_or_else(|| crate::error::Error::config("resized image buffer has an invalid length"))?;
    Ok(DynamicImage::ImageRgb8(resized))
}

/// Guess a MIME type from a file extension.
fn mime_from_ext(path: &std::path::Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("bmp") => "image/bmp",
        _ => "image/png",
    }
}

/// Validate that a size string looks like `WxH` (e.g. `1024x768`).
///
/// # Errors
///
/// Returns an error if the format is invalid.
pub fn validate_size(size: &str) -> crate::error::Result<()> {
    let re = regex_lite::Regex::new(r"^[1-9][0-9]{1,4}x[1-9][0-9]{1,4}$")
        .expect("static regex is valid");
    if re.is_match(size) {
        Ok(())
    } else {
        Err(crate::error::Error::config(format!(
            "invalid size '{size}'. Use a pixel size such as 1024x768."
        )))
    }
}

/// Validate that `num_frames` satisfies the Agnes constraint `<= 441` and
/// `(n - 1) % 8 == 0`.
///
/// # Errors
///
/// Returns an error if the constraint is violated.
pub fn validate_num_frames(num_frames: i64) -> crate::error::Result<()> {
    if !(1..=441).contains(&num_frames) || (num_frames - 1) % 8 != 0 {
        Err(crate::error::Error::config(format!(
            "num_frames must be <= 441 and satisfy 8n + 1 (e.g. 81, 121, 161, 241, 441). Got {num_frames}."
        )))
    } else {
        Ok(())
    }
}

/// Derive a safe filename for a downloaded asset.
///
/// Strategy:
/// 1. Try to extract a basename from the URL path with a recognized image or
///    video extension.
/// 2. If none, use `prefix-{index}` (e.g. `image-1`, `video-0`).
/// 3. The extension comes from `content_type` (e.g. `image/png`) if provided,
///    otherwise from the URL suffix, otherwise falls back to `default_ext`.
///
/// The returned string is a pure filename with no path separators.
#[must_use]
pub fn derive_filename(
    url: &str,
    index: usize,
    content_type: Option<&str>,
    prefix: &str,
    default_ext: &str,
) -> String {
    // 1. Try URL basename with a recognized extension.
    //    Strip query string and fragment first, then take the path basename.
    let url_path = url.split(['?', '#']).next().unwrap_or(url);
    let url_basename = url_path
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .map(std::string::ToString::to_string);

    let has_recognized_ext = |name: &str| -> bool {
        let lower = name.to_ascii_lowercase();
        [
            ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".mp4", ".webm", ".mov",
        ]
        .iter()
        .any(|e| lower.ends_with(e))
    };

    if let Some(name) = &url_basename {
        if has_recognized_ext(name) {
            return name.clone();
        }
    }

    // 2. Fall back to prefix-index with a derived extension.
    let ext = content_type
        .and_then(ext_from_content_type)
        .or_else(|| url_basename.as_deref().and_then(ext_from_url_suffix))
        .unwrap_or_else(|| default_ext.trim_start_matches('.').to_string());

    format!("{prefix}-{index}.{ext}")
}

/// Map a Content-Type header value to a file extension (without the dot).
fn ext_from_content_type(ct: &str) -> Option<String> {
    let mime = ct.split(';').next()?.trim().to_ascii_lowercase();
    Some(
        match mime.as_str() {
            "image/png" => "png",
            "image/jpeg" => "jpg",
            "image/gif" => "gif",
            "image/webp" => "webp",
            "image/bmp" => "bmp",
            "video/mp4" => "mp4",
            "video/webm" => "webm",
            "video/quicktime" => "mov",
            _ => return None,
        }
        .to_string(),
    )
}

/// Try to extract an extension from a URL suffix.
fn ext_from_url_suffix(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    let dot_idx = lower.rfind('.')?;
    let ext = &lower[dot_idx + 1..];
    if matches!(
        ext,
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "mp4" | "webm" | "mov"
    ) {
        Some(ext.to_string())
    } else {
        None
    }
}

/// Heuristic: does `s` look like a file path rather than raw base64 data?
///
/// Base64 is restricted to `A-Za-z0-9+/=` (and optionally whitespace).  If
/// the string contains a path separator or has a common image file extension,
/// it is almost certainly a path that was meant to resolve to a file.
fn looks_like_path(s: &str) -> bool {
    let path = std::path::Path::new(s);
    if path.is_absolute()
        || s.starts_with("./")
        || s.starts_with("../")
        || s.starts_with("~/")
        || s.contains('\\')
    {
        return true;
    }

    matches!(
        path.extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "svg" | "tif" | "tiff")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageEncoder, RgbImage};

    fn decode_data_uri(data_uri: &str) -> (&str, Vec<u8>) {
        let data = data_uri.strip_prefix("data:").expect("data URI");
        let (metadata, encoded) = data.split_once(',').expect("data URI comma");
        let mime = metadata.split(';').next().expect("MIME");
        (mime, BASE64_STANDARD.decode(encoded).expect("valid base64"))
    }

    fn noisy_png(width: u32, height: u32) -> Vec<u8> {
        let mut image = RgbImage::new(width, height);
        for (x, y, pixel) in image.enumerate_pixels_mut() {
            let seed = x
                .wrapping_mul(1_664_525)
                .wrapping_add(y.wrapping_mul(1_013_904_223))
                .wrapping_add(x.wrapping_mul(y));
            *pixel = image::Rgb([
                seed.to_le_bytes()[0],
                seed.rotate_left(11).to_le_bytes()[0],
                seed.rotate_left(19).to_le_bytes()[0],
            ]);
        }
        let mut encoded = Vec::new();
        image::codecs::png::PngEncoder::new(&mut encoded)
            .write_image(
                image.as_raw(),
                width,
                height,
                image::ExtendedColorType::Rgb8,
            )
            .expect("encode PNG");
        encoded
    }

    #[test]
    fn recognition_url_is_passed_through_without_download() {
        let url = "https://example.com/original.jpg";
        let resolved = resolve_image_input_for_recognition(url, &ImageRecognitionConfig::default())
            .expect("URL pass-through");
        assert_eq!(resolved, url);
    }

    #[test]
    fn recognition_image_at_threshold_is_not_recompressed() {
        let bytes = b"already compressed image";
        let input = encode_data_uri("image/jpeg", bytes);
        let config = ImageRecognitionConfig {
            compression_threshold_bytes: bytes.len() as u64,
            ..ImageRecognitionConfig::default()
        };

        let resolved =
            resolve_image_input_for_recognition(&input, &config).expect("unchanged inline image");

        assert_eq!(resolved, input);
    }

    #[test]
    fn recognition_large_inline_image_is_resized_and_compressed() {
        let original = noisy_png(2400, 1600);
        assert!(
            original.len() > 1024 * 1024,
            "fixture must exceed the default threshold"
        );
        let input = encode_data_uri("image/png", &original);
        let config = ImageRecognitionConfig::default();

        let resolved =
            resolve_image_input_for_recognition(&input, &config).expect("compressed inline image");
        let (mime, compressed) = decode_data_uri(&resolved);
        let output =
            image::load_from_memory(&compressed).expect("compressed output must remain decodable");

        assert_eq!(mime, "image/jpeg");
        assert!(compressed.len() < original.len());
        assert_eq!(output.dimensions(), (2048, 1365));
    }

    #[test]
    fn recognition_compression_can_be_disabled() {
        let original = noisy_png(1200, 900);
        let input = encode_data_uri("image/png", &original);
        let config = ImageRecognitionConfig {
            compression_enabled: false,
            compression_threshold_bytes: 1,
            ..ImageRecognitionConfig::default()
        };

        let resolved =
            resolve_image_input_for_recognition(&input, &config).expect("compression disabled");

        assert_eq!(resolved, input);
    }

    #[test]
    fn recognition_transparent_image_is_flattened_on_white() {
        let mut transparent = RgbaImage::from_pixel(64, 64, image::Rgba([0, 0, 0, 0]));
        transparent.put_pixel(32, 32, image::Rgba([255, 0, 0, 255]));
        let flattened = flatten_alpha_on_white(&DynamicImage::ImageRgba8(transparent));

        assert_eq!(flattened.get_pixel(0, 0), &image::Rgb([255, 255, 255]));
        assert_eq!(flattened.get_pixel(32, 32), &image::Rgb([255, 0, 0]));
    }

    #[test]
    fn resolve_image_input_rejects_missing_absolute_file_path() {
        let error = resolve_image_input(
            "/workspace/inbox/20260806-012223-6ca3b68720dc824fd47eac0b769a-q-0.jpg",
        )
        .expect_err("missing absolute image path should fail locally");

        assert!(error.to_string().contains("image file not found"));
    }

    #[test]
    fn resolve_image_input_rejects_missing_relative_file_path() {
        let error = resolve_image_input("./inbox/missing-image.jpg")
            .expect_err("missing relative image path should fail locally");

        assert!(error.to_string().contains("image file not found"));
    }

    #[test]
    fn resolve_image_input_normalizes_unpadded_raw_base64() {
        let raw = BASE64_STANDARD_NO_PAD.encode(b"image bytes");

        let resolved = resolve_image_input(&raw).expect("valid unpadded base64");

        assert_eq!(
            resolved,
            format!(
                "data:image/png;base64,{}",
                BASE64_STANDARD.encode(b"image bytes")
            )
        );
    }

    #[test]
    fn resolve_image_input_rejects_invalid_raw_base64() {
        let error = resolve_image_input("not valid base64!")
            .expect_err("invalid raw base64 should fail locally");

        assert!(error.to_string().contains("valid base64"));
    }

    #[test]
    fn derive_filename_from_url_with_ext() {
        let name = derive_filename(
            "https://example.com/path/image.png",
            0,
            None,
            "image",
            "png",
        );
        assert_eq!(name, "image.png");
    }

    #[test]
    fn derive_filename_uses_content_type_when_url_has_no_ext() {
        let name = derive_filename(
            "https://cdn.example.com/abc123",
            2,
            Some("image/jpeg"),
            "image",
            "png",
        );
        assert_eq!(name, "image-2.jpg");
    }

    #[test]
    fn derive_filename_falls_back_to_default_ext() {
        let name = derive_filename("https://cdn.example.com/abc123", 0, None, "video", "mp4");
        assert_eq!(name, "video-0.mp4");
    }

    #[test]
    fn derive_filename_strips_query_string() {
        let name = derive_filename(
            "https://example.com/pic.jpg?token=abc&sig=def",
            0,
            None,
            "image",
            "png",
        );
        assert_eq!(name, "pic.jpg");
    }

    #[test]
    fn derive_filename_recognizes_video_ext() {
        let name = derive_filename("https://example.com/clip.mp4", 0, None, "video", "mp4");
        assert_eq!(name, "clip.mp4");
    }

    #[test]
    fn validate_size_ok() {
        assert!(validate_size("1024x768").is_ok());
        assert!(validate_size("1152x768").is_ok());
    }

    #[test]
    fn validate_size_bad() {
        assert!(validate_size("1024").is_err());
        assert!(validate_size("0x768").is_err());
        assert!(validate_size("1024x").is_err());
    }

    #[test]
    fn validate_num_frames_ok() {
        for n in [81, 121, 161, 241, 441] {
            assert!(validate_num_frames(n).is_ok(), "{n} should be valid");
        }
    }

    #[test]
    fn validate_num_frames_bad() {
        assert!(validate_num_frames(80).is_err());
        assert!(validate_num_frames(500).is_err());
        assert!(validate_num_frames(0).is_err());
    }
}
