//! System clipboard helpers for pasting images and copying text/responses.

use arboard::Clipboard;
use astrcode_core::message_attachment::{MAX_ATTACHMENT_CONTENT_BYTES, MessageAttachment};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{ImageBuffer, Rgba};

/// Upper bound on raw RGBA clipboard bytes before PNG compression (64 MP × 4 B = 256 MiB)
/// so a malformed clipboard cannot OOM the process while Retina/4K/5K screenshots compress freely.
const MAX_CLIPBOARD_RAW_RGBA_BYTES: usize = 256 * 1024 * 1024;

/// Reads an image from the system clipboard and encodes it as a PNG prompt attachment.
pub(crate) fn read_image_attachment() -> Option<MessageAttachment> {
    let mut clipboard = Clipboard::new().ok()?;
    let data = clipboard.get_image().ok()?;
    if data.bytes.is_empty() {
        return None;
    }
    if data.bytes.len() > MAX_CLIPBOARD_RAW_RGBA_BYTES {
        tracing::warn!(
            bytes = data.bytes.len(),
            "clipboard raw RGBA image exceeds pre-encode memory guard"
        );
        return None;
    }
    let width = u32::try_from(data.width).ok()?;
    let height = u32::try_from(data.height).ok()?;
    let rgba = data.bytes.into_owned();
    let buffer = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(width, height, rgba)?;
    let mut png = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut png);
    image::DynamicImage::ImageRgba8(buffer)
        .write_to(&mut cursor, image::ImageFormat::Png)
        .ok()?;
    if png.len() > MAX_ATTACHMENT_CONTENT_BYTES {
        tracing::warn!(
            bytes = png.len(),
            max_bytes = MAX_ATTACHMENT_CONTENT_BYTES,
            "encoded clipboard PNG exceeds attachment size limit"
        );
        return None;
    }
    Some(MessageAttachment::image_png(
        "Pasted image.png",
        STANDARD.encode(png),
    ))
}

/// Reads non-empty UTF-8 text from the system clipboard.
pub(crate) fn read_text() -> Option<String> {
    let mut clipboard = Clipboard::new().ok()?;
    clipboard.get_text().ok().filter(|text| !text.is_empty())
}

/// Copies UTF-8 text into the system clipboard.
pub(crate) fn copy_text(text: &str) -> Result<(), String> {
    let mut clipboard = Clipboard::new().map_err(|err| format!("clipboard unavailable: {err}"))?;
    clipboard
        .set_text(text.to_string())
        .map_err(|err| format!("failed to write clipboard: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_or_missing_clipboard_does_not_panic() {
        // Calling read_image_attachment in headless CI must return cleanly without panicking.
        let _ = read_image_attachment();
    }
}
