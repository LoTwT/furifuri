//! Desktop coordinate geometry, screen capture metadata, multimodal tool blob attachments,
//! and minimal pure-Rust observation source abstractions shared by M3/M4.

use serde::{Deserialize, Serialize};

use crate::foreground::ForegroundContext;

/// Screen or window rectangle in macOS CoreGraphics / NSH `Display.bounds` global
/// logical Point coordinates:
/// - Primary display top-left origin is `(0.0, 0.0)`;
/// - `+y` points downward;
/// - Secondary displays arranged left or above the primary display may have negative `x`/`y`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct ScreenRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl ScreenRect {
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

/// Capture geometry and provenance metadata attached to a screenshot [`BlobAttachment`].
///
/// Records both the logical `capture_rect` (global Point space) and the exact encoded pixel
/// dimensions (`image_width_px`, `image_height_px`) persisted in `BlobStore` so downstream
/// pixel-to-Point coordinate transforms avoid rounding drift across HiDPI/mixed-DPI displays.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScreenCaptureMeta {
    pub display_id: u32,
    pub capture_rect: ScreenRect,
    pub image_width_px: u32,
    pub image_height_px: u32,
    pub scale_factor: f64,
    #[serde(default)]
    pub target_window_id: Option<u32>,
    pub captured_at_ms: u64,
}

/// Content-addressed binary attachment carried by multimodal tool responses (`FunctionResponse`)
/// or desktop observations, keeping large bytes in `BlobStore` and out of QuickJS/SQLite blobs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BlobAttachment {
    pub blob_id: String,
    pub mime: String,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    pub byte_len: u64,
    #[serde(default)]
    pub screen_capture: Option<ScreenCaptureMeta>,
}

impl BlobAttachment {
    /// Returns `true` when the normalized MIME type is an `image/*` media type.
    pub fn is_image(&self) -> bool {
        self.mime
            .split(';')
            .next()
            .map(|base| base.trim().to_ascii_lowercase().starts_with("image/"))
            .unwrap_or(false)
    }
}

/// Single-frame screen observation produced by an [`ObservationSource`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScreenObservation {
    pub attachment: BlobAttachment,
    #[serde(default)]
    pub foreground: Option<ForegroundContext>,
}

/// Minimal pure-Rust synchronous observation source contract reused by M3 single-frame
/// capture and future M4 task-mode sampling.
pub trait ObservationSource: Send + Sync {
    fn source_id(&self) -> &str;

    fn capture_frame(&self) -> Result<ScreenObservation, String>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_capture_meta_and_blob_attachment_roundtrip_including_negative_secondary_display() {
        let attachment = BlobAttachment {
            blob_id: "a".repeat(64),
            mime: "image/png; charset=binary".into(),
            width: Some(1920),
            height: Some(1080),
            byte_len: 123_456,
            screen_capture: Some(ScreenCaptureMeta {
                display_id: 2,
                capture_rect: ScreenRect::new(-1440.0, -200.0, 1440.0, 900.0),
                image_width_px: 1920,
                image_height_px: 1080,
                scale_factor: 2.0,
                target_window_id: Some(8842),
                captured_at_ms: 1_700_000_000_000,
            }),
        };
        assert!(attachment.is_image());

        let json = serde_json::to_string(&attachment).unwrap();
        let parsed: BlobAttachment = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, attachment);

        let non_image = BlobAttachment {
            blob_id: "b".repeat(64),
            mime: "application/pdf".into(),
            width: None,
            height: None,
            byte_len: 512,
            screen_capture: None,
        };
        assert!(!non_image.is_image());
    }

    #[test]
    fn screen_capture_meta_and_blob_attachment_default_optional_fields() {
        let minimal_json = r#"{"blob_id":"deadbeef","mime":"image/webp","byte_len":42}"#;
        let parsed: BlobAttachment = serde_json::from_str(minimal_json).unwrap();
        assert_eq!(parsed.blob_id, "deadbeef");
        assert_eq!(parsed.width, None);
        assert_eq!(parsed.height, None);
        assert_eq!(parsed.screen_capture, None);
        assert!(parsed.is_image());

        let meta_json = r#"{
            "display_id": 1,
            "capture_rect": {"x": 0.0, "y": 0.0, "width": 1512.0, "height": 982.0},
            "image_width_px": 1512,
            "image_height_px": 982,
            "scale_factor": 2.0,
            "captured_at_ms": 999
        }"#;
        let meta: ScreenCaptureMeta = serde_json::from_str(meta_json).unwrap();
        assert_eq!(meta.target_window_id, None);
    }
}
