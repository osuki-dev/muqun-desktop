//! Custom avatar validation, non-destructive square cropping, and metadata for
//! Named Bots (`agent_orchestration_bot_avatars_v1`).
//!
//! Original static image bytes (PNG, JPEG, or WebP) are stored alongside the
//! normalized square crop and a 256×256 rendered PNG derivative so clients can
//! re-adjust the crop without generational loss while lists load small square
//! avatars quickly.

use std::io::Cursor;

use image::{imageops::FilterType, ImageFormat, ImageReader, Limits};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Maximum raw uploaded avatar file size (4 MiB).
pub const MAX_AVATAR_UPLOAD_BYTES: usize = 4 * 1024 * 1024;
/// Maximum HTTP request body size on avatar upload (allows base64 JSON / multipart overhead).
pub const MAX_AVATAR_BODY_BYTES: usize = 6 * 1024 * 1024;
/// Maximum decoded pixel count (16 megapixels).
pub const MAX_AVATAR_PIXELS: u64 = 16_000_000;
/// Maximum single dimension in pixels.
const MAX_DIMENSION: u32 = 4096;
/// Maximum decoder memory allocation (64 MiB).
const MAX_DECODER_ALLOC: u64 = 64 * 1024 * 1024;
/// Rendered square avatar side cap in pixels.
pub const RENDERED_AVATAR_MAX_SIDE: u32 = 256;
/// Minimum normalized crop square size relative to `min(width, height)`.
pub const MIN_CROP_SIZE: f32 = 0.05;

/// Normalized square crop region on the original image:
/// - `x`: top-left X in `[0.0, 1.0]` relative to `original_width`
/// - `y`: top-left Y in `[0.0, 1.0]` relative to `original_height`
/// - `size`: square side length in `[0.05, 1.0]` relative to `min(original_width, original_height)`
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct AvatarCrop {
    pub x: f32,
    pub y: f32,
    pub size: f32,
}

// Validated `AvatarCrop` values are guaranteed finite (never NaN).
impl Eq for AvatarCrop {}

impl AvatarCrop {
    /// Centered maximum inscribed square for `(width, height)`.
    pub fn centered(width: u32, height: u32) -> Self {
        let w = width.max(1) as f32;
        let h = height.max(1) as f32;
        let short = width.min(height).max(1) as f32;
        Self {
            x: ((w - short) * 0.5 / w).clamp(0.0, 1.0),
            y: ((h - short) * 0.5 / h).clamp(0.0, 1.0),
            size: 1.0,
        }
    }

    /// Validate user-supplied crop values before clamping to integer pixel bounds.
    pub fn validate(self) -> Result<Self, AvatarError> {
        if !self.x.is_finite() || !self.y.is_finite() || !self.size.is_finite() {
            return Err(AvatarError::InvalidCrop);
        }
        if self.size < MIN_CROP_SIZE - 0.001 || self.size > 1.001 {
            return Err(AvatarError::InvalidCrop);
        }
        if self.x < -0.001 || self.x > 1.001 || self.y < -0.001 || self.y > 1.001 {
            return Err(AvatarError::InvalidCrop);
        }
        Ok(Self {
            x: self.x.clamp(0.0, 1.0),
            y: self.y.clamp(0.0, 1.0),
            size: self.size.clamp(MIN_CROP_SIZE, 1.0),
        })
    }

    /// Resolve this crop against `(width, height)` into `(px_x, px_y, side_px)`
    /// and the canonical normalized crop matching those exact integer bounds.
    pub fn resolve_pixels(self, width: u32, height: u32) -> ((u32, u32, u32), Self) {
        let w = width.max(1);
        let h = height.max(1);
        let short = w.min(h);
        let clamped_size = self.size.clamp(MIN_CROP_SIZE, 1.0);
        let side_px = ((clamped_size * short as f32).round() as u32).clamp(1, short);
        let max_x = w.saturating_sub(side_px);
        let max_y = h.saturating_sub(side_px);
        let px_x = ((self.x.clamp(0.0, 1.0) * w as f32).round() as u32).min(max_x);
        let px_y = ((self.y.clamp(0.0, 1.0) * h as f32).round() as u32).min(max_y);
        let canonical = Self {
            x: round4(px_x as f32 / w as f32),
            y: round4(px_y as f32 / h as f32),
            size: round4(side_px as f32 / short as f32),
        };
        ((px_x, px_y, side_px), canonical)
    }
}

fn round4(v: f32) -> f32 {
    (v * 10_000.0).round() / 10_000.0
}

/// Public avatar metadata carried on a `Bot` record when an avatar is set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotAvatar {
    pub sha256: String,
    pub original_sha256: String,
    pub mime: String,
    pub original_mime: String,
    pub original_width: u32,
    pub original_height: u32,
    pub crop: AvatarCrop,
    pub url: String,
}

impl BotAvatar {
    pub fn avatar_url(bot_id: &str, rendered_sha256: &str) -> String {
        let ver = &rendered_sha256[..rendered_sha256.len().min(16)];
        format!("/api/orchestrations/bots/{bot_id}/avatar?v={ver}")
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PreparedAvatar {
    pub original_mime: String,
    pub original_bytes: Vec<u8>,
    pub original_sha256: String,
    pub original_width: u32,
    pub original_height: u32,
    pub crop: AvatarCrop,
    pub rendered_mime: String,
    pub rendered_bytes: Vec<u8>,
    pub rendered_sha256: String,
}

#[derive(Clone, Debug)]
pub(crate) struct StoredAvatarBytes {
    pub sha256: String,
    pub mime: String,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvatarError {
    Empty,
    TooLarge,
    UnsupportedFormat,
    InvalidDimensions,
    DecodeFailed,
    InvalidCrop,
}

impl AvatarError {
    pub fn code(self) -> &'static str {
        match self {
            AvatarError::Empty | AvatarError::UnsupportedFormat | AvatarError::DecodeFailed => {
                "invalid_avatar_image"
            }
            AvatarError::TooLarge => "avatar_too_large",
            AvatarError::InvalidDimensions => "avatar_dimensions_exceeded",
            AvatarError::InvalidCrop => "invalid_avatar_crop",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            AvatarError::Empty => "Avatar image must not be empty",
            AvatarError::TooLarge => "Avatar image exceeds the 4 MiB upload limit",
            AvatarError::UnsupportedFormat => "Avatar must be a static PNG, JPEG, or WebP image",
            AvatarError::InvalidDimensions => {
                "Avatar dimensions must be within 4096x4096 and 16 megapixels"
            }
            AvatarError::DecodeFailed => "Avatar image could not be decoded",
            AvatarError::InvalidCrop => {
                "Avatar crop x and y must be in 0..=1 and size must be in 0.05..=1"
            }
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn detect_static_format(bytes: &[u8]) -> Result<(ImageFormat, &'static str), AvatarError> {
    match image::guess_format(bytes) {
        Ok(ImageFormat::Jpeg) => Ok((ImageFormat::Jpeg, "image/jpeg")),
        Ok(ImageFormat::Png) => {
            // Reject animated APNG (`acTL` chunk) so avatars remain deterministic static images.
            let mut offset = 8usize;
            while let Some(header) = bytes.get(offset..offset.saturating_add(8)) {
                if &header[4..8] == b"acTL" {
                    return Err(AvatarError::UnsupportedFormat);
                }
                let length =
                    u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
                let Some(next) = offset.checked_add(12).and_then(|o| o.checked_add(length)) else {
                    return Err(AvatarError::DecodeFailed);
                };
                offset = next;
            }
            Ok((ImageFormat::Png, "image/png"))
        }
        Ok(ImageFormat::WebP) => {
            if !is_static_bounded_webp(bytes) {
                return Err(AvatarError::UnsupportedFormat);
            }
            Ok((ImageFormat::WebP, "image/webp"))
        }
        _ => Err(AvatarError::UnsupportedFormat),
    }
}

fn is_static_bounded_webp(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return false;
    }
    let mut offset = 12usize;
    let mut saw_frame = false;
    while let Some(header) = bytes.get(offset..offset.saturating_add(8)) {
        let length = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
        let Some(end) = offset.checked_add(8).and_then(|s| s.checked_add(length)) else {
            return false;
        };
        let Some(data) = bytes.get(offset + 8..end) else {
            return false;
        };
        let dims = match &header[..4] {
            b"ANIM" | b"ANMF" => return false,
            b"VP8X" if data.first().is_none_or(|flags| flags & 2 != 0) => return false,
            b"VP8 " => {
                let Some(d) = data.get(..10) else {
                    return false;
                };
                Some((
                    u32::from(u16::from_le_bytes([d[6], d[7]]) & 0x3fff),
                    u32::from(u16::from_le_bytes([d[8], d[9]]) & 0x3fff),
                ))
            }
            b"VP8L" => {
                let Some(b) = data.get(1..5) else {
                    return false;
                };
                let bits = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
            }
            _ => None,
        };
        if let Some((w, h)) = dims {
            if w == 0
                || h == 0
                || w > MAX_DIMENSION
                || h > MAX_DIMENSION
                || u64::from(w) * u64::from(h) > MAX_AVATAR_PIXELS
            {
                return false;
            }
            saw_frame = true;
        }
        let Some(next) = end.checked_add(length % 2) else {
            return false;
        };
        offset = next;
    }
    saw_frame
}

/// Validate raw uploaded bytes, preserve the exact original, and render a
/// square PNG derivative for `requested_crop` (or centered full square when `None`).
pub fn prepare_avatar(
    original_bytes: Vec<u8>,
    requested_crop: Option<AvatarCrop>,
) -> Result<PreparedAvatar, AvatarError> {
    if original_bytes.is_empty() {
        return Err(AvatarError::Empty);
    }
    if original_bytes.len() > MAX_AVATAR_UPLOAD_BYTES {
        return Err(AvatarError::TooLarge);
    }
    let validated_crop = requested_crop.map(AvatarCrop::validate).transpose()?;
    let (format, original_mime) = detect_static_format(&original_bytes)?;

    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(MAX_DECODER_ALLOC);

    let mut reader = ImageReader::with_format(Cursor::new(&original_bytes), format);
    reader.limits(limits);
    let (width, height) = reader
        .into_dimensions()
        .map_err(|_| AvatarError::DecodeFailed)?;
    if width == 0
        || height == 0
        || width > MAX_DIMENSION
        || height > MAX_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_AVATAR_PIXELS
    {
        return Err(AvatarError::InvalidDimensions);
    }

    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(MAX_DECODER_ALLOC);
    let mut decoder_reader = ImageReader::with_format(Cursor::new(&original_bytes), format);
    decoder_reader.limits(limits);
    let decoded = decoder_reader
        .decode()
        .map_err(|_| AvatarError::DecodeFailed)?;

    let base_crop = validated_crop.unwrap_or_else(|| AvatarCrop::centered(width, height));
    let ((px_x, px_y, side_px), canonical_crop) = base_crop.resolve_pixels(width, height);
    let cropped = decoded.crop_imm(px_x, px_y, side_px, side_px);
    let rendered = if side_px > RENDERED_AVATAR_MAX_SIDE {
        cropped.resize_exact(
            RENDERED_AVATAR_MAX_SIDE,
            RENDERED_AVATAR_MAX_SIDE,
            FilterType::Lanczos3,
        )
    } else {
        cropped
    };

    let mut png_buf = Vec::new();
    rendered
        .write_to(&mut Cursor::new(&mut png_buf), ImageFormat::Png)
        .map_err(|_| AvatarError::DecodeFailed)?;

    let original_sha256 = sha256_hex(&original_bytes);
    let rendered_sha256 = sha256_hex(&png_buf);

    Ok(PreparedAvatar {
        original_mime: original_mime.to_owned(),
        original_bytes,
        original_sha256,
        original_width: width,
        original_height: height,
        crop: canonical_crop,
        rendered_mime: "image/png".to_owned(),
        rendered_bytes: png_buf,
        rendered_sha256,
    })
}

/// Compute the deterministic initial fallback grapheme/character for a Bot's
/// display name when no custom avatar is present or loading failed.
pub fn bot_name_initial(name: &str) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    let trimmed = name.trim();
    let Some(first) = trimmed.graphemes(true).find(|g| !g.trim().is_empty()) else {
        return "?".to_owned();
    };
    if first.chars().all(|c| c.is_ascii_alphabetic()) {
        first.to_ascii_uppercase()
    } else {
        first.to_owned()
    }
}
