//! Desktop coordinate geometry, screen capture metadata, multimodal tool blob attachments,
//! and minimal pure-Rust observation source abstractions shared by M3/M4.

use serde::{Deserialize, Serialize};

use crate::foreground::ForegroundContext;

/// Magic `kCGEventSourceUserData` tag (ASCII `"FURISYNT"`) stamped on every
/// synthesized macOS `CGEvent` emitted by `furifuri-desktop` so `furifuri-ptt`
/// drops synthetic modifier events immediately and never self-triggers PTT.
pub const FURIFURI_SYNTH_EVENT_MAGIC: i64 = 0x4655_5249_5359_4E54;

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

/// Maximum absolute logical Point coordinate accepted by [`OverlayRect::from_screen_rect`].
pub const MAX_OVERLAY_COORD_ABS: f64 = 100_000.0;

/// Maximum logical Point width or height accepted by [`OverlayRect::from_screen_rect`].
pub const MAX_OVERLAY_DIMENSION: f64 = 100_000.0;

/// Integer screen rectangle in macOS CoreGraphics / NSH global logical Point coordinates.
///
/// Unlike [`ScreenRect`] (which uses `f64`), `OverlayRect` derives `Eq` and `Hash` so it can be
/// carried directly inside [`crate::ActionRiskAssessment`], [`crate::BlockMeta`], and
/// [`crate::AgentEvent`]. Negative `x` / `y` coordinates are supported for secondary displays
/// positioned left of or above the primary display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OverlayRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl OverlayRect {
    /// Constructs a validated [`OverlayRect`], rejecting zero dimensions or extreme out-of-bounds
    /// coordinates (using `unsigned_abs()` so `i32::MIN` never overflows or wraps).
    pub fn new(x: i32, y: i32, width: u32, height: u32) -> Option<Self> {
        let max_coord = MAX_OVERLAY_COORD_ABS as u32;
        let max_dim = MAX_OVERLAY_DIMENSION as u32;
        if width == 0 || height == 0 || width > max_dim || height > max_dim {
            return None;
        }
        if x.unsigned_abs() > max_coord || y.unsigned_abs() > max_coord {
            return None;
        }
        Some(Self {
            x,
            y,
            width,
            height,
        })
    }

    /// Converts a floating-point [`ScreenRect`] into an [`OverlayRect`], rejecting NaN, infinity,
    /// non-positive width/height, or extreme out-of-bounds coordinates while rounding to logical
    /// Points and guaranteeing `width >= 1` and `height >= 1`.
    pub fn from_screen_rect(rect: &ScreenRect) -> Option<Self> {
        if !rect.x.is_finite()
            || !rect.y.is_finite()
            || !rect.width.is_finite()
            || !rect.height.is_finite()
        {
            return None;
        }
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return None;
        }
        if rect.x.abs() > MAX_OVERLAY_COORD_ABS
            || rect.y.abs() > MAX_OVERLAY_COORD_ABS
            || rect.width > MAX_OVERLAY_DIMENSION
            || rect.height > MAX_OVERLAY_DIMENSION
        {
            return None;
        }
        let x = rect.x.round() as i32;
        let y = rect.y.round() as i32;
        let width = (rect.width.round() as u32).max(1);
        let height = (rect.height.round() as u32).max(1);
        Self::new(x, y, width, height)
    }
}

/// Visual classification for a non-interactive click-through highlight rendered by the
/// NSH `kind="overlay"` window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayHighlightKind {
    /// Previews the exact screen target of an awaiting approval action (amber gold).
    ApprovalPreview,
    /// Read-only visual pointer triggered by `highlight_element` (sky cyan).
    Pointer,
}

impl OverlayHighlightKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ApprovalPreview => "approval_preview",
            Self::Pointer => "pointer",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "approval_preview" => Some(Self::ApprovalPreview),
            "pointer" => Some(Self::Pointer),
            _ => None,
        }
    }
}

/// Shared overlay highlight state synchronized from Rust (`OverlayHighlightManager`) to the
/// NSH `kind="overlay"` window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayHighlightState {
    pub token: u64,
    pub kind: OverlayHighlightKind,
    pub rect: OverlayRect,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub expires_at_ms: Option<u64>,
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

    #[test]
    fn overlay_rect_from_screen_rect_validates_rounding_negative_coords_and_bounds() {
        // Supports negative coordinates for left/top secondary displays and rounds cleanly.
        let secondary = ScreenRect::new(-1200.4, -80.6, 200.4, 32.6);
        let parsed = OverlayRect::from_screen_rect(&secondary).unwrap();
        assert_eq!(
            parsed,
            OverlayRect {
                x: -1200,
                y: -81,
                width: 200,
                height: 33,
            }
        );

        // Sub-pixel positive width/height clamps up to >= 1.
        let tiny = OverlayRect::from_screen_rect(&ScreenRect::new(10.0, 20.0, 0.2, 0.4)).unwrap();
        assert_eq!(tiny.width, 1);
        assert_eq!(tiny.height, 1);

        // Rejects NaN, Inf, non-positive size, and extreme out-of-bounds coordinates.
        assert_eq!(
            OverlayRect::from_screen_rect(&ScreenRect::new(f64::NAN, 0.0, 100.0, 40.0)),
            None
        );
        assert_eq!(
            OverlayRect::from_screen_rect(&ScreenRect::new(0.0, f64::INFINITY, 100.0, 40.0)),
            None
        );
        assert_eq!(
            OverlayRect::from_screen_rect(&ScreenRect::new(0.0, 0.0, 0.0, 40.0)),
            None
        );
        assert_eq!(
            OverlayRect::from_screen_rect(&ScreenRect::new(0.0, 0.0, 100.0, -5.0)),
            None
        );
        assert_eq!(
            OverlayRect::from_screen_rect(&ScreenRect::new(200_000.0, 0.0, 100.0, 40.0)),
            None
        );
        assert_eq!(
            OverlayRect::from_screen_rect(&ScreenRect::new(0.0, 0.0, 150_000.0, 40.0)),
            None
        );
        assert_eq!(OverlayRect::new(0, 0, 0, 10), None);
        assert_eq!(OverlayRect::new(0, 0, 10, 0), None);
        // Regression [M4-PR3 Follow-up-2]: i32::MIN must never panic or wrap around via abs().
        assert_eq!(OverlayRect::new(i32::MIN, 0, 10, 10), None);
        assert_eq!(OverlayRect::new(0, i32::MIN, 10, 10), None);
        assert_eq!(OverlayRect::new(i32::MAX, 0, 10, 10), None);

        // OverlayHighlightState roundtrips cleanly with Eq + serde.
        let state = OverlayHighlightState {
            token: 7,
            kind: OverlayHighlightKind::ApprovalPreview,
            rect: parsed,
            label: Some("Send button".into()),
            request_id: Some("req-7".into()),
            expires_at_ms: Some(1_700_000_065_000),
        };
        let encoded = serde_json::to_string(&state).unwrap();
        let decoded: OverlayHighlightState = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, state);
        assert_eq!(
            OverlayHighlightKind::parse("approval_preview"),
            Some(OverlayHighlightKind::ApprovalPreview)
        );
        assert_eq!(
            OverlayHighlightKind::parse("pointer"),
            Some(OverlayHighlightKind::Pointer)
        );
        assert_eq!(OverlayHighlightKind::parse("unknown"), None);
    }

    #[test]
    fn synth_event_magic_matches_ascii_furisynt() {
        assert_eq!(FURIFURI_SYNTH_EVENT_MAGIC.to_be_bytes(), *b"FURISYNT");
    }
}
