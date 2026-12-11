//! 在附件进入 session 前把图片归一化为 provider 友好的尺寸与体积。
//!
//! 策略对齐 Codex 的 prompt image policy：最长边 2048、32px patch 预算 2500；
//! 尺寸和体积都合格时跳过像素解码与重编码，直接保留原始字节，只有超预算或格式不合规才缩放并重编码。

use std::io::Cursor;

use astrcode_core::message_attachment::MessageAttachment;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use image::{
    DynamicImage, GenericImageView, ImageDecoder, ImageEncoder, ImageFormat, ImageReader, Limits,
    codecs::{jpeg::JpegEncoder, png::PngEncoder},
    imageops::FilterType,
};
use tracing::warn;

const PROMPT_IMAGE_PATCH_SIZE: u32 = 32;
const MAX_PROMPT_IMAGE_DIMENSION: u32 = 2048;
const MAX_PROMPT_IMAGE_PATCHES: u64 = 2_500;

/// provider 友好目标：3 MiB 原始字节，Base64 后约 4 MiB。
const TARGET_IMAGE_BYTES: usize = 3 * 1024 * 1024;
const MIN_IMAGE_DIMENSION: u32 = 320;
const SHRINK_FACTOR: f64 = 0.85;
const MAX_DECODE_DIMENSION: u32 = 12_000;
const MAX_DECODE_ALLOC_BYTES: u64 = 256 * 1024 * 1024;

/// 批量归一化图片附件；非图片附件与已合规的小图片原样保留。
pub(crate) async fn normalize_image_attachments(attachments: &mut [MessageAttachment]) {
    let jobs: Vec<_> = attachments
        .iter()
        .enumerate()
        .filter_map(|(index, attachment)| {
            if !attachment.is_image() {
                return None;
            }
            let content = attachment.inline_content()?;
            Some((index, content.to_owned(), attachment.media_type.clone()))
        })
        .collect();
    if jobs.is_empty() {
        return;
    }

    let normalized = tokio::task::spawn_blocking(move || {
        jobs.into_iter()
            .filter_map(
                |(index, content, media_type)| match normalize_one(&content, &media_type) {
                    NormalizationOutcome::Unchanged => None,
                    NormalizationOutcome::Replaced(image) => Some((index, image)),
                },
            )
            .collect::<Vec<_>>()
    })
    .await;
    match normalized {
        Ok(images) => {
            for (index, image) in images {
                attachments[index].data = astrcode_core::blob::InlineOrBlob::Inline(image.content);
                attachments[index].media_type = image.media_type;
            }
        },
        Err(error) => {
            warn!(%error, "image normalization task failed; keeping original attachments");
        },
    }
}

#[derive(Debug, PartialEq, Eq)]
struct NormalizedImage {
    content: String,
    media_type: String,
}

#[derive(Debug, PartialEq, Eq)]
enum NormalizationOutcome {
    Unchanged,
    Replaced(NormalizedImage),
}

fn normalize_one(content: &str, media_type: &str) -> NormalizationOutcome {
    match try_normalize(content, media_type) {
        Ok(outcome) => outcome,
        Err(error) => {
            warn!(%error, "failed to normalize prompt image; keeping original");
            NormalizationOutcome::Unchanged
        },
    }
}

fn format_matches_compliant_mime(format: Option<ImageFormat>, media_type: &str) -> bool {
    match format {
        Some(ImageFormat::Png) => media_type.eq_ignore_ascii_case("image/png"),
        Some(ImageFormat::Jpeg) => media_type.eq_ignore_ascii_case("image/jpeg"),
        Some(ImageFormat::WebP) => media_type.eq_ignore_ascii_case("image/webp"),
        Some(ImageFormat::Gif) => media_type.eq_ignore_ascii_case("image/gif"),
        _ => false,
    }
}

fn try_normalize(
    content: &str,
    media_type: &str,
) -> Result<NormalizationOutcome, ImageNormalizationError> {
    let raw = BASE64.decode(content)?;
    let mut reader = ImageReader::new(Cursor::new(&raw))
        .with_guessed_format()
        .map_err(image::ImageError::IoError)?;
    let guessed_format = reader.format();
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODE_DIMENSION);
    limits.max_image_height = Some(MAX_DECODE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder()?;
    let (header_width, header_height) = decoder.dimensions();

    // Header-only pass-through: `dimensions_fit` is symmetric in width/height, so EXIF
    // 90-degree rotations cannot change fit; skip pixel decoding and base64 re-encoding.
    if raw.len() <= TARGET_IMAGE_BYTES
        && format_matches_compliant_mime(guessed_format, media_type)
        && header_width > 0
        && header_height > 0
        && dimensions_fit(header_width, header_height)
    {
        return Ok(NormalizationOutcome::Unchanged);
    }

    // ImageReader::decode 在分配像素缓冲前先做同样的预留检查。
    limits.reserve(decoder.total_bytes())?;
    decoder.set_limits(limits)?;
    let orientation = decoder.orientation().ok();
    let mut source = DynamicImage::from_decoder(decoder)?;
    if let Some(orientation) = orientation {
        source.apply_orientation(orientation);
    }

    let (source_width, source_height) = source.dimensions();
    let (target_width, target_height) = prompt_image_dimensions(source_width, source_height);

    let mut image = if (target_width, target_height) == (source_width, source_height) {
        source
    } else {
        source.resize_exact(target_width, target_height, FilterType::Triangle)
    };
    let mut format = OutputFormat::preferred_for(media_type);
    let mut attempt = 0;

    loop {
        let bytes = match format {
            OutputFormat::Png => encode_png(&image)?,
            OutputFormat::Jpeg => encode_jpeg(&image)?,
        };
        if bytes.len() <= TARGET_IMAGE_BYTES || attempt >= 5 {
            return Ok(NormalizationOutcome::Replaced(NormalizedImage {
                content: BASE64.encode(bytes),
                media_type: format.mime().to_string(),
            }));
        }
        // 不透明图片优先尝试 JPEG：同尺寸下通常比 PNG 小得多。
        if format == OutputFormat::Png && !image.color().has_alpha() {
            format = OutputFormat::Jpeg;
            continue;
        }
        let (width, height) = image.dimensions();
        if width <= MIN_IMAGE_DIMENSION && height <= MIN_IMAGE_DIMENSION {
            return Ok(NormalizationOutcome::Replaced(NormalizedImage {
                content: BASE64.encode(bytes),
                media_type: format.mime().to_string(),
            }));
        }
        image = image.resize_exact(
            (f64::from(width) * SHRINK_FACTOR).max(1.0) as u32,
            (f64::from(height) * SHRINK_FACTOR).max(1.0) as u32,
            FilterType::Triangle,
        );
        attempt += 1;
    }
}

/// 返回满足最长边与 patch 预算的目标尺寸；无需缩放时返回原尺寸。
fn prompt_image_dimensions(width: u32, height: u32) -> (u32, u32) {
    let width = width.max(1);
    let height = height.max(1);
    if dimensions_fit(width, height) {
        return (width, height);
    }

    let scale = (f64::from(MAX_PROMPT_IMAGE_DIMENSION) / f64::from(width.max(height))).min(1.0);
    let scaled_width = ((f64::from(width) * scale).round() as u32).max(1);
    let scaled_height = ((f64::from(height) * scale).round() as u32).max(1);
    if dimensions_fit(scaled_width, scaled_height) {
        return (scaled_width, scaled_height);
    }

    let patch = f64::from(PROMPT_IMAGE_PATCH_SIZE);
    let mut patch_scale = (patch * patch * MAX_PROMPT_IMAGE_PATCHES as f64
        / f64::from(scaled_width)
        / f64::from(scaled_height))
    .sqrt();
    let patches_wide = f64::from(scaled_width) * patch_scale / patch;
    let patches_high = f64::from(scaled_height) * patch_scale / patch;
    patch_scale *= (patches_wide.floor() / patches_wide).min(patches_high.floor() / patches_high);

    (
        ((f64::from(scaled_width) * patch_scale).floor() as u32).max(1),
        ((f64::from(scaled_height) * patch_scale).floor() as u32).max(1),
    )
}

fn dimensions_fit(width: u32, height: u32) -> bool {
    let patches_wide = width.div_ceil(PROMPT_IMAGE_PATCH_SIZE);
    let patches_high = height.div_ceil(PROMPT_IMAGE_PATCH_SIZE);
    u64::from(patches_wide) * u64::from(patches_high) <= MAX_PROMPT_IMAGE_PATCHES
        && width <= MAX_PROMPT_IMAGE_DIMENSION
        && height <= MAX_PROMPT_IMAGE_DIMENSION
}

fn encode_png(image: &DynamicImage) -> Result<Vec<u8>, image::ImageError> {
    let rgba = image.to_rgba8();
    let mut buffer = Vec::new();
    PngEncoder::new(&mut buffer).write_image(
        rgba.as_raw(),
        image.width(),
        image.height(),
        image::ExtendedColorType::Rgba8,
    )?;
    Ok(buffer)
}

fn encode_jpeg(image: &DynamicImage) -> Result<Vec<u8>, image::ImageError> {
    let mut buffer = Vec::new();
    JpegEncoder::new_with_quality(&mut buffer, 86).encode_image(image)?;
    Ok(buffer)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputFormat {
    Png,
    Jpeg,
}

impl OutputFormat {
    fn preferred_for(media_type: &str) -> Self {
        if media_type.eq_ignore_ascii_case("image/jpeg")
            || media_type.eq_ignore_ascii_case("image/jpg")
        {
            Self::Jpeg
        } else {
            Self::Png
        }
    }

    fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum ImageNormalizationError {
    #[error("invalid base64 image content: {0}")]
    Base64(#[from] base64::DecodeError),
    #[error("image decode/encode failed: {0}")]
    Image(#[from] image::ImageError),
}

#[cfg(test)]
mod tests {
    use image::{Rgba, RgbaImage};

    use super::*;

    fn png_base64(width: u32, height: u32) -> String {
        let image = RgbaImage::from_pixel(width, height, Rgba([12, 34, 56, 255]));
        let mut bytes = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
            .unwrap();
        BASE64.encode(bytes)
    }

    fn decode_attachment(content: &str) -> DynamicImage {
        image::load_from_memory(&BASE64.decode(content).unwrap()).unwrap()
    }

    #[test]
    fn keeps_small_image_bytes_unchanged() {
        let content = png_base64(640, 480);
        let outcome = try_normalize(&content, "image/png").unwrap();

        assert_eq!(outcome, NormalizationOutcome::Unchanged);
    }

    #[test]
    fn small_compliant_image_skips_full_pixel_decode() {
        // Start from a valid 64x64 PNG and corrupt bytes after the IHDR chunk so full pixel
        // decoding would fail, while header-only dimension inspection succeeds.
        let valid_png = BASE64.decode(png_base64(64, 64)).unwrap();
        assert!(valid_png.len() > 33);
        let mut header_only_png = valid_png[..33].to_vec();
        // Append an `IDAT` chunk with invalid zlib payload + bogus CRC followed by `IEND`.
        header_only_png.extend_from_slice(&[
            0, 0, 0, 4, b'I', b'D', b'A', b'T', 0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0, 0, 0, 0, 0,
            b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
        ]);
        assert!(image::load_from_memory(&header_only_png).is_err());

        let encoded = BASE64.encode(&header_only_png);
        assert_eq!(
            try_normalize(&encoded, "image/png").unwrap(),
            NormalizationOutcome::Unchanged
        );
    }

    #[test]
    fn mismatched_mime_reencodes_instead_of_passing_through() {
        let content = png_base64(64, 64);
        let outcome = try_normalize(&content, "image/jpeg").unwrap();
        let NormalizationOutcome::Replaced(normalized) = outcome else {
            panic!("mismatched MIME must not skip normalization");
        };
        assert_eq!(normalized.media_type, "image/jpeg");
        assert_eq!(
            decode_attachment(&normalized.content).dimensions(),
            (64, 64)
        );
    }

    #[test]
    fn resizes_large_image_to_prompt_budget() {
        let NormalizationOutcome::Replaced(normalized) =
            normalize_one(&png_base64(4_000, 3_000), "image/png")
        else {
            panic!("oversized image must be resized and re-encoded");
        };
        let image = decode_attachment(&normalized.content);

        assert!(dimensions_fit(image.width(), image.height()));
        assert!(BASE64.decode(&normalized.content).unwrap().len() <= TARGET_IMAGE_BYTES);
    }

    #[test]
    fn patch_budget_shrinks_square_images_below_dimension_limit() {
        let (width, height) = prompt_image_dimensions(2_048, 2_048);

        assert!(dimensions_fit(width, height));
        assert!(width < MAX_PROMPT_IMAGE_DIMENSION);
        assert!(height < MAX_PROMPT_IMAGE_DIMENSION);
    }

    #[test]
    fn undecodable_image_keeps_original_attachment() {
        let content = BASE64.encode(b"not an image");
        let outcome = normalize_one(&content, "image/png");

        assert_eq!(outcome, NormalizationOutcome::Unchanged);
    }
}
