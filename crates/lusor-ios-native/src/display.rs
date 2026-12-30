//! Multi-display discovery, PNG black-frame detection, unfolded bounds
//! reconciliation, live orientation transforms, and active-display HID touch
//! routing for iOS 27+ devices (including dual-display foldables).

use std::io::Read;

use flate2::read::ZlibDecoder;
use idevice::services::core_device::{
    DIGITIZER_SURFACE_MAIN_TOUCHSCREEN, DigitizerTarget, HidSurface, Orientation,
};
use idevice::services::springboardservices::InterfaceOrientation;

use crate::stream::{CANDIDATE_DISPLAY_IDS, DEFAULT_DISPLAY_ID};
use crate::{Error, Result};

/// Single-screen iPhones report 5 HID surfaces; dual-display foldables report 6 or more.
pub(crate) const MULTI_DISPLAY_MIN_SURFACES: usize = 6;

/// HID Digitizer usage page (`0x0D`) and Touch Screen usage (`0x04`).
const HID_USAGE_PAGE_DIGITIZER: u64 = 0x0D;
const HID_USAGE_TOUCH_SCREEN: u64 = 0x04;

/// Maximum PNG dimension inspected by [`is_solid_black_png`].
const MAX_PNG_DIM: u32 = 16_384;
/// Maximum uncompressed scanline buffer decoded by [`is_solid_black_png`] (64 MiB).
const MAX_PNG_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;
/// Tolerance in points when reconciling AX child frames against root bounds.
const AX_BOUNDS_TOLERANCE_PT: f64 = 8.0;
/// Tolerance in points when comparing two display sizes (ignoring orientation).
const DISPLAY_MATCH_TOLERANCE_PT: f64 = 16.0;

/// Live display orientation of the active iOS screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScreenOrientation {
    /// Upright portrait (native digitizer origin at top-left).
    #[default]
    Portrait,
    /// Upside-down portrait (rotated 180 degrees).
    PortraitUpsideDown,
    /// Landscape rotated 90 degrees counter-clockwise (hardware top on the left,
    /// home indicator on the right; corresponds to `UIDeviceOrientationLandscapeLeft`
    /// and `UIInterfaceOrientationLandscapeRight`).
    LandscapeLeft,
    /// Landscape rotated 90 degrees clockwise (hardware top on the right,
    /// home indicator on the left; corresponds to `UIDeviceOrientationLandscapeRight`
    /// and `UIInterfaceOrientationLandscapeLeft`).
    LandscapeRight,
}

impl ScreenOrientation {
    /// Returns `true` when the active screen is rotated into landscape.
    #[must_use]
    pub const fn is_landscape(self) -> bool {
        matches!(self, Self::LandscapeLeft | Self::LandscapeRight)
    }

    /// Maps CoreDevice `OrientationService` device orientations (`orientation` and
    /// `non_flat_orientation`) into a [`ScreenOrientation`].
    ///
    /// When `orientation` is flat (`FaceUp` or `FaceDown`) or unknown, falls back
    /// to `non_flat_orientation`.
    #[must_use]
    pub fn from_device_orientation(
        orientation: &Orientation,
        non_flat: &Orientation,
    ) -> Option<Self> {
        Self::from_single_device_orientation(orientation)
            .or_else(|| Self::from_single_device_orientation(non_flat))
    }

    fn from_single_device_orientation(orientation: &Orientation) -> Option<Self> {
        match orientation {
            Orientation::Portrait => Some(Self::Portrait),
            Orientation::PortraitUpsideDown => Some(Self::PortraitUpsideDown),
            Orientation::LandscapeLeft => Some(Self::LandscapeLeft),
            Orientation::LandscapeRight => Some(Self::LandscapeRight),
            Orientation::FaceUp | Orientation::FaceDown | Orientation::Unknown(_) => None,
        }
    }

    /// Maps `InterfaceOrientation` into a [`ScreenOrientation`].
    ///
    /// `InterfaceOrientation::LandscapeRight` places the home bar on the right
    /// (top edge on the left), which matches device `LandscapeLeft`, and vice
    /// versa.
    #[must_use]
    pub const fn from_interface_orientation(orientation: InterfaceOrientation) -> Option<Self> {
        match orientation {
            InterfaceOrientation::Portrait => Some(Self::Portrait),
            InterfaceOrientation::PortraitUpsideDown => Some(Self::PortraitUpsideDown),
            InterfaceOrientation::LandscapeRight => Some(Self::LandscapeLeft),
            InterfaceOrientation::LandscapeLeft => Some(Self::LandscapeRight),
            InterfaceOrientation::Unknown => None,
        }
    }

    /// Parses a wire orientation string (such as `"landscapeLeft"`) or SpringBoard
    /// integer code (`1..=4`).
    #[must_use]
    pub fn from_wire_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "portrait" | "1" => Some(Self::Portrait),
            "portraitupsidedown" | "portrait_upside_down" | "2" => Some(Self::PortraitUpsideDown),
            "landscapeleft" | "landscape_left" | "3" => Some(Self::LandscapeLeft),
            "landscaperight" | "landscape_right" | "4" => Some(Self::LandscapeRight),
            _ => None,
        }
    }
}

/// Returns `true` for known foldable dual-display iPhone hardware identifiers.
#[must_use]
pub(crate) fn is_foldable_model(model: &str) -> bool {
    let trimmed = model.trim();
    trimmed.eq_ignore_ascii_case("iPhone19,4")
}

/// Display metadata discovered from CoreDevice `displayservice` plist replies.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct DisplayDescriptor {
    pub(crate) display_id: Option<i64>,
    pub(crate) unique_id: Option<String>,
    pub(crate) width_px: Option<f64>,
    pub(crate) height_px: Option<f64>,
    pub(crate) width_pt: Option<f64>,
    pub(crate) height_pt: Option<f64>,
    pub(crate) scale: Option<f64>,
    pub(crate) active: Option<bool>,
    pub(crate) primary: Option<bool>,
    pub(crate) orientation: Option<ScreenOrientation>,
}

impl DisplayDescriptor {
    /// Returns this display's logical size in points when dimensions are present.
    #[must_use]
    pub(crate) fn logical_points(&self, fallback_scale: f64) -> Option<(f64, f64)> {
        if let (Some(w), Some(h)) = (self.width_pt, self.height_pt)
            && w.is_finite()
            && h.is_finite()
            && w > 0.0
            && h > 0.0
        {
            return Some((w, h));
        }
        let (Some(w), Some(h)) = (self.width_px, self.height_px) else {
            return None;
        };
        let scale = self
            .scale
            .filter(|s| s.is_finite() && *s > 0.0)
            .unwrap_or(fallback_scale);
        if !w.is_finite()
            || !h.is_finite()
            || !scale.is_finite()
            || w <= 0.0
            || h <= 0.0
            || scale <= 0.0
        {
            return None;
        }
        Some((w / scale, h / scale))
    }

    /// Returns `true` when this descriptor refers to the primary (outer)
    /// display rather than a secondary (inner) display.
    #[must_use]
    pub(crate) fn is_primary(&self, primary_points: (f64, f64), fallback_scale: f64) -> bool {
        if let Some(primary) = self.primary {
            return primary;
        }
        if let Some(id) = self.display_id {
            return id == DEFAULT_DISPLAY_ID;
        }
        self.logical_points(fallback_scale)
            .is_some_and(|pts| bounds_match_display(pts, primary_points))
    }

    fn merge_from(&mut self, other: DisplayDescriptor) {
        if self.display_id.is_none() {
            self.display_id = other.display_id;
        }
        if self.unique_id.is_none() {
            self.unique_id = other.unique_id;
        }
        if self.width_px.is_none() {
            self.width_px = other.width_px;
        }
        if self.height_px.is_none() {
            self.height_px = other.height_px;
        }
        if self.width_pt.is_none() {
            self.width_pt = other.width_pt;
        }
        if self.height_pt.is_none() {
            self.height_pt = other.height_pt;
        }
        if self.scale.is_none() {
            self.scale = other.scale;
        }
        if self.active.is_none() {
            self.active = other.active;
        }
        if self.primary.is_none() {
            self.primary = other.primary;
        }
        if self.orientation.is_none() {
            self.orientation = other.orientation;
        }
    }
}

fn unwrap_codable(mut value: &plist::Value) -> &plist::Value {
    for _ in 0..4 {
        let Some(dict) = value.as_dictionary() else {
            break;
        };
        if dict.len() != 1 {
            break;
        }
        let Some((key, inner)) = dict.iter().next() else {
            break;
        };
        if matches!(
            key.as_str(),
            "int" | "uint" | "string" | "bool" | "double" | "rawValue" | "dictionary" | "array"
        ) {
            value = inner;
        } else {
            break;
        }
    }
    value
}

fn dict_i64(dict: &plist::Dictionary, keys: &[&str]) -> Option<i64> {
    for &key in keys {
        let Some(raw) = dict.get(key).map(unwrap_codable) else {
            continue;
        };
        if let Some(v) = raw.as_signed_integer() {
            return Some(v);
        }
        if let Some(v) = raw
            .as_unsigned_integer()
            .and_then(|u| i64::try_from(u).ok())
        {
            return Some(v);
        }
        if let Some(s) = raw.as_string()
            && let Ok(v) = s.trim().parse::<i64>()
        {
            return Some(v);
        }
    }
    None
}

fn dict_f64(dict: &plist::Dictionary, keys: &[&str]) -> Option<f64> {
    for &key in keys {
        let Some(raw) = dict.get(key).map(unwrap_codable) else {
            continue;
        };
        if let Some(v) = raw.as_real()
            && v.is_finite()
        {
            return Some(v);
        }
        if let Some(v) = raw.as_signed_integer() {
            return Some(v as f64);
        }
        if let Some(v) = raw.as_unsigned_integer() {
            return Some(v as f64);
        }
    }
    None
}

fn dict_str(dict: &plist::Dictionary, keys: &[&str]) -> Option<String> {
    for &key in keys {
        let Some(raw) = dict.get(key).map(unwrap_codable) else {
            continue;
        };
        if let Some(s) = raw.as_string() {
            let trimmed = s.trim();
            if !trimmed.is_empty() && !trimmed.chars().any(char::is_control) {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn dict_bool(dict: &plist::Dictionary, keys: &[&str]) -> Option<bool> {
    for &key in keys {
        let Some(raw) = dict.get(key).map(unwrap_codable) else {
            continue;
        };
        if let Some(b) = raw.as_boolean() {
            return Some(b);
        }
        if let Some(i) = raw.as_signed_integer() {
            return Some(i != 0);
        }
        if let Some(s) = raw.as_string() {
            match s.trim().to_ascii_lowercase().as_str() {
                "true" | "active" | "on" | "enabled" => return Some(true),
                "false" | "inactive" | "off" | "disabled" => return Some(false),
                _ => {}
            }
        }
    }
    None
}

fn extract_display_from_dict(dict: &plist::Dictionary) -> Option<DisplayDescriptor> {
    let display_id = dict_i64(
        dict,
        &[
            "displayID",
            "DisplayID",
            "VideoStreamForDisplayID",
            "displayId",
        ],
    );
    let unique_id = dict_str(
        dict,
        &[
            "displayUniqueID",
            "DisplayUniqueID",
            "uniqueID",
            "uniqueIdentifier",
            "displayUUID",
        ],
    );
    let width_px = dict_f64(dict, &["pixelWidth", "CustomWidth", "nativeWidth"]);
    let height_px = dict_f64(dict, &["pixelHeight", "CustomHeight", "nativeHeight"]);
    let width_pt = dict_f64(dict, &["pointWidth", "logicalWidth"]);
    let height_pt = dict_f64(dict, &["pointHeight", "logicalHeight"]);

    let generic_w = dict_f64(dict, &["width", "Width"]);
    let generic_h = dict_f64(dict, &["height", "Height"]);
    let (width_px, height_px) = match (width_px, height_px, generic_w, generic_h) {
        (Some(w), Some(h), _, _) => (Some(w), Some(h)),
        (None, None, Some(w), Some(h)) if width_pt.is_none() && height_pt.is_none() => {
            (Some(w), Some(h))
        }
        (w, h, _, _) => (w, h),
    };

    let scale = dict_f64(dict, &["scale", "scaleFactor", "backingScaleFactor"]);
    let active = dict_bool(
        dict,
        &[
            "isActive",
            "active",
            "isPoweredOn",
            "poweredOn",
            "isOn",
            "enabled",
            "current",
            "state",
        ],
    );
    let primary = dict_bool(dict, &["isPrimary", "primary", "isMain", "main"]);
    let orientation = dict_str(
        dict,
        &["orientation", "interfaceOrientation", "currentOrientation"],
    )
    .and_then(|s| ScreenOrientation::from_wire_str(&s))
    .or_else(|| {
        dict_i64(
            dict,
            &["orientation", "interfaceOrientation", "currentOrientation"],
        )
        .and_then(|code| ScreenOrientation::from_wire_str(&code.to_string()))
    });

    if display_id.is_none() && unique_id.is_none() {
        return None;
    }

    Some(DisplayDescriptor {
        display_id,
        unique_id,
        width_px,
        height_px,
        width_pt,
        height_pt,
        scale,
        active,
        primary,
        orientation,
    })
}

/// Extracts advertised display descriptors from a CoreDevice `displayservice`
/// plist response (`get_media_support_info` or `get_media_stream_server_status`).
#[must_use]
pub(crate) fn parse_media_support_displays(value: &plist::Value) -> Vec<DisplayDescriptor> {
    fn walk(value: &plist::Value, depth: usize, out: &mut Vec<DisplayDescriptor>) {
        if depth > 8 {
            return;
        }
        let value = unwrap_codable(value);
        match value {
            plist::Value::Dictionary(dict) => {
                if let Some(desc) = extract_display_from_dict(dict) {
                    if let Some(existing) = out.iter_mut().find(|d| {
                        (desc.unique_id.is_some() && d.unique_id == desc.unique_id)
                            || (desc.display_id.is_some()
                                && d.display_id == desc.display_id
                                && (d.unique_id.is_none() || desc.unique_id.is_none()))
                    }) {
                        existing.merge_from(desc);
                    } else {
                        out.push(desc);
                    }
                }
                for child in dict.values() {
                    walk(child, depth + 1, out);
                }
            }
            plist::Value::Array(items) => {
                for item in items {
                    walk(item, depth + 1, out);
                }
            }
            _ => {}
        }
    }

    let mut out = Vec::new();
    walk(value, 0, &mut out);
    out
}

/// Returns `true` when two logical `(width, height)` sizes describe the same
/// physical display regardless of portrait/landscape orientation.
#[must_use]
pub(crate) fn bounds_match_display(a: (f64, f64), b: (f64, f64)) -> bool {
    if !a.0.is_finite()
        || !a.1.is_finite()
        || !b.0.is_finite()
        || !b.1.is_finite()
        || a.0 <= 0.0
        || a.1 <= 0.0
        || b.0 <= 0.0
        || b.1 <= 0.0
    {
        return false;
    }
    let (a_short, a_long) = if a.0 <= a.1 { (a.0, a.1) } else { (a.1, a.0) };
    let (b_short, b_long) = if b.0 <= b.1 { (b.0, b.1) } else { (b.1, b.0) };
    (a_short - b_short).abs() <= DISPLAY_MATCH_TOLERANCE_PT
        && (a_long - b_long).abs() <= DISPLAY_MATCH_TOLERANCE_PT
}

/// Selects the best active [`DisplayDescriptor`] given known runtime signals.
#[must_use]
pub(crate) fn select_active_display(
    displays: &[DisplayDescriptor],
    stream_display_id: Option<i64>,
    ax_bounds: Option<(f64, f64)>,
    fallback_scale: f64,
) -> Option<&DisplayDescriptor> {
    if displays.is_empty() {
        return None;
    }
    if let Some(ax) = ax_bounds
        && let Some(matched) = displays.iter().find(|d| {
            d.active == Some(true)
                && d.logical_points(fallback_scale)
                    .is_some_and(|pts| bounds_match_display(pts, ax))
        })
    {
        return Some(matched);
    }
    if let Some(active) = displays.iter().find(|d| d.active == Some(true)) {
        return Some(active);
    }
    if let Some(ax) = ax_bounds
        && let Some(matched) = displays.iter().find(|d| {
            d.active != Some(false)
                && d.logical_points(fallback_scale)
                    .is_some_and(|pts| bounds_match_display(pts, ax))
        })
    {
        return Some(matched);
    }
    if let Some(id) = stream_display_id
        && let Some(matched) = displays.iter().find(|d| d.display_id == Some(id))
    {
        return Some(matched);
    }
    displays
        .iter()
        .find(|d| d.primary == Some(true) || d.display_id == Some(DEFAULT_DISPLAY_ID))
        .or_else(|| displays.first())
}

/// Resolved active display classification from fresh metadata, AX bounds,
/// and cached stream state.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ActiveDisplayState {
    pub(crate) secondary_active: bool,
    pub(crate) target_display_id: Option<i64>,
    pub(crate) unique_id: Option<String>,
    pub(crate) logical_points: Option<(f64, f64)>,
}

/// Classifies whether the primary or a secondary display is currently active,
/// honoring confirmed transitions back to the primary display while preventing
/// stale cached metadata from overriding conflicting AX or stream evidence.
#[must_use]
pub(crate) fn resolve_active_display_state(
    allow_alternate_displays: bool,
    displays: &[DisplayDescriptor],
    displays_fresh: bool,
    stream_display_id: i64,
    ax_bounds: Option<(f64, f64)>,
    primary_points: (f64, f64),
    fallback_scale: f64,
) -> ActiveDisplayState {
    if !allow_alternate_displays {
        return ActiveDisplayState {
            secondary_active: false,
            target_display_id: Some(DEFAULT_DISPLAY_ID),
            unique_id: None,
            logical_points: Some(primary_points),
        };
    }

    let explicit_active = ax_bounds
        .and_then(|ax| {
            displays.iter().find(|d| {
                d.active == Some(true)
                    && d.logical_points(fallback_scale)
                        .is_some_and(|pts| bounds_match_display(pts, ax))
            })
        })
        .or_else(|| {
            displays_fresh
                .then(|| displays.iter().find(|d| d.active == Some(true)))
                .flatten()
        });

    if let Some(desc) = explicit_active {
        let is_primary = desc.is_primary(primary_points, fallback_scale);
        return ActiveDisplayState {
            secondary_active: !is_primary,
            target_display_id: desc
                .display_id
                .or_else(|| is_primary.then_some(DEFAULT_DISPLAY_ID)),
            unique_id: desc.unique_id.clone(),
            logical_points: desc.logical_points(fallback_scale),
        };
    }

    if let Some(ax) = ax_bounds {
        if let Some(desc) = displays.iter().find(|d| {
            d.active != Some(false)
                && d.logical_points(fallback_scale)
                    .is_some_and(|pts| bounds_match_display(pts, ax))
        }) {
            let is_primary = desc.is_primary(primary_points, fallback_scale);
            return ActiveDisplayState {
                secondary_active: !is_primary,
                target_display_id: desc
                    .display_id
                    .or_else(|| is_primary.then_some(DEFAULT_DISPLAY_ID)),
                unique_id: desc.unique_id.clone(),
                logical_points: desc.logical_points(fallback_scale).or(Some(ax)),
            };
        }

        if bounds_match_display(ax, primary_points) {
            let primary_desc = displays
                .iter()
                .find(|d| d.is_primary(primary_points, fallback_scale));
            return ActiveDisplayState {
                secondary_active: false,
                target_display_id: primary_desc
                    .and_then(|d| d.display_id)
                    .or(Some(DEFAULT_DISPLAY_ID)),
                unique_id: primary_desc.and_then(|d| d.unique_id.clone()),
                logical_points: Some(ax),
            };
        }

        let secondary_desc = displays
            .iter()
            .find(|d| d.active != Some(false) && !d.is_primary(primary_points, fallback_scale));
        let target_display_id = secondary_desc
            .and_then(|d| d.display_id)
            .or_else(|| (stream_display_id != DEFAULT_DISPLAY_ID).then_some(stream_display_id));
        return ActiveDisplayState {
            secondary_active: true,
            target_display_id,
            unique_id: secondary_desc.and_then(|d| d.unique_id.clone()),
            logical_points: Some(ax),
        };
    }

    if stream_display_id != DEFAULT_DISPLAY_ID {
        let desc = displays
            .iter()
            .find(|d| d.display_id == Some(stream_display_id));
        let is_primary = desc.is_some_and(|d| d.is_primary(primary_points, fallback_scale));
        return ActiveDisplayState {
            secondary_active: !is_primary,
            target_display_id: Some(stream_display_id),
            unique_id: desc.and_then(|d| d.unique_id.clone()),
            logical_points: desc.and_then(|d| d.logical_points(fallback_scale)),
        };
    }

    let primary_desc = displays
        .iter()
        .find(|d| d.is_primary(primary_points, fallback_scale));
    ActiveDisplayState {
        secondary_active: false,
        target_display_id: primary_desc
            .and_then(|d| d.display_id)
            .or(Some(DEFAULT_DISPLAY_ID)),
        unique_id: primary_desc.and_then(|d| d.unique_id.clone()),
        logical_points: primary_desc
            .and_then(|d| d.logical_points(fallback_scale))
            .or(Some(primary_points)),
    }
}

/// Returns `true` when `png` came from an explicitly targeted (`Some(uid)`)
/// capture whose `displayUniqueID` and decoded pixel dimensions match the
/// confirmed active display.
///
/// Solid-black detection is only used to probe unconfirmed/default (`None`)
/// or mismatched captures; it must never reject or override an intentionally
/// black frame from a confirmed active display.
#[must_use]
pub(crate) fn is_confirmed_active_display_capture(
    candidate: Option<&str>,
    png: &[u8],
    displays: &[DisplayDescriptor],
    stream_display_id: i64,
    ax_bounds: Option<(f64, f64)>,
    fallback_scale: f64,
) -> bool {
    let Some(uid) = candidate.filter(|s| !s.is_empty()) else {
        return false;
    };
    let Some(active) =
        select_active_display(displays, Some(stream_display_id), ax_bounds, fallback_scale)
    else {
        return false;
    };
    if active.active == Some(false) {
        return false;
    }
    if active.unique_id.as_deref() != Some(uid) {
        return false;
    }
    let Some((pw, ph)) = png_dimensions(png) else {
        return false;
    };
    let scale = active
        .scale
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(fallback_scale);
    if !scale.is_finite() || scale <= 0.0 {
        return false;
    }
    let png_pts = (f64::from(pw) / scale, f64::from(ph) / scale);
    let matches_desc = active
        .logical_points(fallback_scale)
        .map(|pts| bounds_match_display(png_pts, pts));
    let matches_ax = ax_bounds.map(|ax| bounds_match_display(png_pts, ax));
    match (matches_desc, matches_ax) {
        (Some(d), Some(a)) => d && a,
        (Some(d), None) => d,
        (None, Some(a)) => a,
        (None, None) => false,
    }
}

/// Result of a multi-display screenshot capture attempt.
#[derive(Debug, Clone)]
pub(crate) struct MultiDisplayCaptureOutcome {
    pub(crate) png: Vec<u8>,
    pub(crate) unique_id: Option<String>,
}

/// Runtime backend operations required by [`capture_multi_display_screenshot`].
pub(crate) trait ScreenshotCaptureBackend {
    fn displays(&self) -> &[DisplayDescriptor];
    async fn take_screenshot(&mut self, display_unique_id: Option<&str>) -> Result<Vec<u8>>;
    async fn refresh_display_metadata(&mut self) -> bool;
    fn is_poisoned(&self) -> bool;
}

/// Parameters for [`capture_multi_display_screenshot`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct CaptureContext<'a> {
    pub(crate) cached_unique_id: Option<&'a str>,
    pub(crate) stream_display_id: i64,
    pub(crate) ax_bounds: Option<(f64, f64)>,
    pub(crate) primary_points: (f64, f64),
    pub(crate) fallback_scale: f64,
    pub(crate) allow_alternate_displays: bool,
    pub(crate) stream_primary_dark: bool,
}

/// Captures a screenshot across multi-display candidates, accepting confirmed
/// active display captures immediately even when intentionally solid black,
/// and using solid-black probing only on unconfirmed or default captures.
pub(crate) async fn capture_multi_display_screenshot(
    backend: &mut impl ScreenshotCaptureBackend,
    ctx: CaptureContext<'_>,
) -> Result<MultiDisplayCaptureOutcome> {
    let CaptureContext {
        cached_unique_id,
        stream_display_id,
        ax_bounds,
        primary_points,
        fallback_scale,
        allow_alternate_displays,
        stream_primary_dark,
    } = ctx;
    let mut candidates = screenshot_display_candidates(
        backend.displays(),
        cached_unique_id,
        stream_display_id,
        ax_bounds,
        fallback_scale,
        allow_alternate_displays,
    );
    let mut tried: Vec<Option<String>> = Vec::new();
    let mut refreshed_metadata = false;
    let mut refreshed_displays_fresh = false;
    let mut unconfirmed_black_png: Option<Vec<u8>> = None;
    let mut last_err: Option<Error> = None;

    let mut idx = 0;
    while idx < candidates.len() {
        let candidate = candidates[idx].clone();
        idx += 1;
        if tried.contains(&candidate) {
            continue;
        }
        tried.push(candidate.clone());

        match backend.take_screenshot(candidate.as_deref()).await {
            Ok(png) => {
                if is_solid_black_png(&png) != Some(true) {
                    return Ok(MultiDisplayCaptureOutcome {
                        png,
                        unique_id: candidate,
                    });
                }
                if !refreshed_metadata {
                    refreshed_metadata = true;
                    refreshed_displays_fresh = backend.refresh_display_metadata().await;
                    let mut insert_at = idx;
                    for next in screenshot_display_candidates(
                        backend.displays(),
                        None,
                        stream_display_id,
                        ax_bounds,
                        fallback_scale,
                        allow_alternate_displays,
                    ) {
                        if !candidates.contains(&next) {
                            candidates.insert(insert_at, next);
                            insert_at += 1;
                        }
                    }
                }
                if is_confirmed_active_display_capture(
                    candidate.as_deref(),
                    &png,
                    backend.displays(),
                    stream_display_id,
                    ax_bounds,
                    fallback_scale,
                ) {
                    return Ok(MultiDisplayCaptureOutcome {
                        png,
                        unique_id: candidate,
                    });
                }
                if unconfirmed_black_png.is_none() {
                    unconfirmed_black_png = Some(png);
                }
            }
            Err(err) => {
                if backend.is_poisoned() {
                    return Err(err);
                }
                last_err = Some(err);
            }
        }
    }

    if let Some(black_png) = unconfirmed_black_png {
        let outer_black_mismatch = png_dimensions(&black_png).is_some_and(|(pw, ph)| {
            let png_pts = (
                f64::from(pw) / fallback_scale,
                f64::from(ph) / fallback_scale,
            );
            ax_bounds.is_some_and(|ax| {
                bounds_match_display(png_pts, primary_points) && !bounds_match_display(png_pts, ax)
            })
        });
        let secondary_active = resolve_active_display_state(
            allow_alternate_displays,
            backend.displays(),
            refreshed_displays_fresh,
            stream_display_id,
            ax_bounds,
            primary_points,
            fallback_scale,
        )
        .secondary_active;
        if secondary_active || outer_black_mismatch || stream_primary_dark {
            let dim_note = png_dimensions(&black_png)
                .map(|(w, h)| format!(" ({w}x{h})"))
                .unwrap_or_default();
            return Err(Error::new(
                "display_unavailable",
                format!(
                    "screenshot captured only a solid-black inactive outer display frame{dim_note} and no alternate display produced a frame; reconnect after unfolding or fold the device"
                ),
            ));
        }
        return Ok(MultiDisplayCaptureOutcome {
            png: black_png,
            unique_id: None,
        });
    }

    Err(last_err.unwrap_or_else(|| {
        Error::new(
            "display_unavailable",
            "screenshot failed across all candidate displays",
        )
    }))
}

fn cached_uid_is_consistent(
    cached: &str,
    displays: &[DisplayDescriptor],
    active_display_id: i64,
    ax_bounds: Option<(f64, f64)>,
    fallback_scale: f64,
) -> bool {
    let Some(desc) = displays
        .iter()
        .find(|d| d.unique_id.as_deref() == Some(cached))
    else {
        return displays.iter().all(|d| d.active != Some(true));
    };
    if desc.active == Some(false) {
        return false;
    }
    if let Some(ax) = ax_bounds
        && let Some(pts) = desc.logical_points(fallback_scale)
        && !bounds_match_display(pts, ax)
    {
        return false;
    }
    if active_display_id != DEFAULT_DISPLAY_ID
        && desc.display_id.is_some_and(|id| id != active_display_id)
    {
        return false;
    }
    true
}

/// Builds the ordered, deduplicated list of `displayUniqueID` arguments to try
/// with `ScreenCaptureServiceClient::take_screenshot`.
///
/// Single-display devices return `[None]` only so no extra probes occur.
#[must_use]
pub(crate) fn screenshot_display_candidates(
    displays: &[DisplayDescriptor],
    cached_unique_id: Option<&str>,
    active_display_id: i64,
    ax_bounds: Option<(f64, f64)>,
    fallback_scale: f64,
    is_multi_display: bool,
) -> Vec<Option<String>> {
    if !is_multi_display && displays.len() <= 1 {
        return vec![None];
    }

    let mut out: Vec<Option<String>> = Vec::new();
    let mut push = |cand: Option<String>| {
        if !out.contains(&cand) {
            out.push(cand);
        }
    };

    if let Some(active) =
        select_active_display(displays, Some(active_display_id), ax_bounds, fallback_scale)
        && let Some(uid) = active.unique_id.as_deref().filter(|s| !s.is_empty())
    {
        push(Some(uid.to_string()));
    }

    for desc in displays {
        if desc.active == Some(true)
            && let Some(uid) = desc.unique_id.as_deref().filter(|s| !s.is_empty())
        {
            push(Some(uid.to_string()));
        }
    }

    if let Some(cached) = cached_unique_id.filter(|s| !s.is_empty())
        && cached_uid_is_consistent(
            cached,
            displays,
            active_display_id,
            ax_bounds,
            fallback_scale,
        )
    {
        push(Some(cached.to_string()));
    }

    push(None);

    let mut saw_named_unique_id = false;
    for desc in displays {
        if let Some(uid) = desc.unique_id.as_deref().filter(|s| !s.is_empty()) {
            saw_named_unique_id = true;
            push(Some(uid.to_string()));
        }
    }

    if !saw_named_unique_id {
        if active_display_id != DEFAULT_DISPLAY_ID {
            push(Some(active_display_id.to_string()));
        }
        for id in CANDIDATE_DISPLAY_IDS {
            if id != DEFAULT_DISPLAY_ID {
                push(Some(id.to_string()));
            }
        }
    }

    out
}

/// Builds the ordered list of numeric display IDs to probe on `displayservice`.
#[must_use]
pub(crate) fn candidate_stream_display_ids(displays: &[DisplayDescriptor]) -> Vec<i64> {
    let mut ids = Vec::new();
    let mut push = |id: i64| {
        if !ids.contains(&id) {
            ids.push(id);
        }
    };
    for desc in displays {
        if desc.active == Some(true)
            && let Some(id) = desc.display_id
        {
            push(id);
        }
    }
    for desc in displays {
        if let Some(id) = desc.display_id {
            push(id);
        }
    }
    for id in CANDIDATE_DISPLAY_IDS {
        push(id);
    }
    ids
}

/// Parses `(width, height)` in pixels from a PNG `IHDR` header.
#[must_use]
pub(crate) fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    const PNG_SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
    if bytes.len() < 24 || bytes[..8] != PNG_SIG {
        return None;
    }
    let chunk_len = u32::from_be_bytes(bytes[8..12].try_into().ok()?);
    if chunk_len < 13 || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    (width > 0 && height > 0).then_some((width, height))
}

fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let a_i = i32::from(a);
    let b_i = i32::from(b);
    let c_i = i32::from(c);
    let p = a_i + b_i - c_i;
    let pa = (p - a_i).abs();
    let pb = (p - b_i).abs();
    let pc = (p - c_i).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn unfilter_scanline(filter: u8, bpp: usize, prev: &[u8], cur: &mut [u8]) -> bool {
    match filter {
        0 => true,
        1 => {
            for i in bpp..cur.len() {
                cur[i] = cur[i].wrapping_add(cur[i - bpp]);
            }
            true
        }
        2 => {
            for i in 0..cur.len() {
                cur[i] = cur[i].wrapping_add(prev[i]);
            }
            true
        }
        3 => {
            for i in 0..cur.len() {
                let left = if i >= bpp { u16::from(cur[i - bpp]) } else { 0 };
                let up = u16::from(prev[i]);
                cur[i] = cur[i].wrapping_add(((left + up) >> 1) as u8);
            }
            true
        }
        4 => {
            for i in 0..cur.len() {
                let left = if i >= bpp { cur[i - bpp] } else { 0 };
                let up = prev[i];
                let up_left = if i >= bpp { prev[i - bpp] } else { 0 };
                cur[i] = cur[i].wrapping_add(paeth_predictor(left, up, up_left));
            }
            true
        }
        _ => false,
    }
}

fn scanline_has_non_black_pixel(
    row: &[u8],
    color_type: u8,
    bit_depth: u8,
    palette: Option<&[u8]>,
) -> Option<bool> {
    match (color_type, bit_depth) {
        (0, 8) => Some(row.iter().any(|&v| v != 0)),
        (0, 16) => Some(row.iter().any(|&v| v != 0)),
        (2, 8) => Some(row.iter().any(|&v| v != 0)),
        (2, 16) => Some(row.iter().any(|&v| v != 0)),
        (4, 8) => Some(row.chunks_exact(2).any(|px| px[0] != 0)),
        (4, 16) => Some(row.chunks_exact(4).any(|px| px[0] != 0 || px[1] != 0)),
        (6, 8) => Some(
            row.chunks_exact(4)
                .any(|px| px[0] != 0 || px[1] != 0 || px[2] != 0),
        ),
        (6, 16) => Some(
            row.chunks_exact(8)
                .any(|px| px[..6].iter().any(|&v| v != 0)),
        ),
        (3, 8) => {
            let pal = palette?;
            for &idx in row {
                let base = usize::from(idx) * 3;
                let rgb = pal.get(base..base + 3)?;
                if rgb[0] != 0 || rgb[1] != 0 || rgb[2] != 0 {
                    return Some(true);
                }
            }
            Some(false)
        }
        _ => None,
    }
}

/// Checks whether a PNG image is completely solid black (all RGB/grayscale
/// samples equal to zero, ignoring alpha).
///
/// Streams one scanline at a time and exits on the first non-black pixel.
/// Returns `None` for invalid, interlaced, or unsupported PNG encodings so
/// callers fail open rather than falsely discarding valid screenshots.
#[must_use]
pub(crate) fn is_solid_black_png(bytes: &[u8]) -> Option<bool> {
    const PNG_SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
    if bytes.len() < 33 || bytes[..8] != PNG_SIG {
        return None;
    }

    let mut pos = 8usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut bit_depth = 0u8;
    let mut color_type = 0u8;
    let mut seen_ihdr = false;
    let mut palette: Option<&[u8]> = None;
    let mut idat = Vec::new();

    while pos + 12 <= bytes.len() {
        let len = u32::from_be_bytes(bytes[pos..pos + 4].try_into().ok()?) as usize;
        let kind = &bytes[pos + 4..pos + 8];
        let data_start = pos + 8;
        let data_end = data_start.checked_add(len)?;
        let next_pos = data_end.checked_add(4)?;
        if next_pos > bytes.len() {
            return None;
        }
        let data = &bytes[data_start..data_end];
        match kind {
            b"IHDR" => {
                if len != 13 {
                    return None;
                }
                width = u32::from_be_bytes(data[0..4].try_into().ok()?);
                height = u32::from_be_bytes(data[4..8].try_into().ok()?);
                bit_depth = data[8];
                color_type = data[9];
                let compression = data[10];
                let filter = data[11];
                let interlace = data[12];
                if width == 0
                    || height == 0
                    || width > MAX_PNG_DIM
                    || height > MAX_PNG_DIM
                    || compression != 0
                    || filter != 0
                    || interlace != 0
                {
                    return None;
                }
                seen_ihdr = true;
            }
            b"PLTE" => {
                if !len.is_multiple_of(3) {
                    return None;
                }
                palette = Some(data);
            }
            b"IDAT" => {
                idat.extend_from_slice(data);
            }
            b"IEND" => break,
            _ => {}
        }
        pos = next_pos;
    }

    if !seen_ihdr || idat.is_empty() {
        return None;
    }

    let bpp: usize = match (color_type, bit_depth) {
        (0, 8) | (3, 8) => 1,
        (0, 16) | (4, 8) => 2,
        (2, 8) => 3,
        (4, 16) | (6, 8) => 4,
        (2, 16) => 6,
        (6, 16) => 8,
        _ => return None,
    };

    let row_bytes = (width as usize).checked_mul(bpp)?;
    let total_bytes = (row_bytes.checked_add(1)?).checked_mul(height as usize)?;
    if total_bytes > MAX_PNG_DECOMPRESSED_BYTES {
        return None;
    }

    let mut decoder = ZlibDecoder::new(idat.as_slice());
    let mut prev_row = vec![0u8; row_bytes];
    let mut cur_row = vec![0u8; row_bytes];
    let mut filter_byte = [0u8; 1];

    for _ in 0..height {
        decoder.read_exact(&mut filter_byte).ok()?;
        decoder.read_exact(&mut cur_row).ok()?;
        if !unfilter_scanline(filter_byte[0], bpp, &prev_row, &mut cur_row) {
            return None;
        }
        if scanline_has_non_black_pixel(&cur_row, color_type, bit_depth, palette)? {
            return Some(false);
        }
        std::mem::swap(&mut prev_row, &mut cur_row);
    }

    Some(true)
}

/// Returns `true` when any visible child frame extends past the short edge of
/// `root` within the long edge, signaling that a live orientation query should
/// verify whether the display is rotated.
#[must_use]
pub(crate) fn frames_extend_past_short_edge(
    root: (f64, f64),
    frames: &[(f64, f64, f64, f64)],
) -> bool {
    let (rw, rh) = root;
    if !rw.is_finite() || !rh.is_finite() || rw <= 0.0 || rh <= 0.0 || (rw - rh).abs() < 1.0 {
        return false;
    }
    let (short, long) = if rw < rh { (rw, rh) } else { (rh, rw) };
    frames.iter().any(|&(x, y, w, h)| {
        x.is_finite()
            && y.is_finite()
            && w.is_finite()
            && h.is_finite()
            && w > 0.0
            && h > 0.0
            && x >= -AX_BOUNDS_TOLERANCE_PT
            && y >= -AX_BOUNDS_TOLERANCE_PT
            && w <= long + AX_BOUNDS_TOLERANCE_PT
            && h <= long + AX_BOUNDS_TOLERANCE_PT
            && (x + w) > short + AX_BOUNDS_TOLERANCE_PT
            && (x + w) <= long + AX_BOUNDS_TOLERANCE_PT
    })
}

/// Reconciles reported AX root screen bounds `(rw, rh)` against visible child
/// frames and an optional verified [`ScreenOrientation`].
///
/// Verified orientation always takes precedence over any AX child aspect
/// heuristic in both directions (portrait stays portrait even if a horizontal
/// carousel extends past width; landscape stays landscape). When orientation
/// is unknown, the frame heuristic runs only when `allow_aspect_heuristic` is
/// enabled (for unfolded dual-display inner screens), preventing standard
/// portrait views with off-screen horizontal carousels from swapping to
/// landscape.
#[must_use]
pub(crate) fn reconcile_ax_bounds(
    root: (f64, f64),
    frames: &[(f64, f64, f64, f64)],
    orientation: Option<ScreenOrientation>,
    allow_aspect_heuristic: bool,
) -> (f64, f64) {
    let (rw, rh) = root;
    if !rw.is_finite() || !rh.is_finite() || rw <= 0.0 || rh <= 0.0 || (rw - rh).abs() < 1.0 {
        return root;
    }

    if let Some(orient) = orientation {
        return if orient.is_landscape() {
            if rw < rh { (rh, rw) } else { root }
        } else if rw > rh {
            (rh, rw)
        } else {
            root
        };
    }

    if !allow_aspect_heuristic {
        return root;
    }

    let (short, long) = if rw < rh { (rw, rh) } else { (rh, rw) };
    let mut in_landscape_only = false;
    let mut in_portrait_only = false;

    for &(x, y, w, h) in frames {
        if !x.is_finite()
            || !y.is_finite()
            || !w.is_finite()
            || !h.is_finite()
            || w <= 0.0
            || h <= 0.0
            || x < -AX_BOUNDS_TOLERANCE_PT
            || y < -AX_BOUNDS_TOLERANCE_PT
        {
            continue;
        }
        // Ignore oversized virtual scroll containers that exceed the long edge.
        if w > long + AX_BOUNDS_TOLERANCE_PT || h > long + AX_BOUNDS_TOLERANCE_PT {
            continue;
        }
        let right = x + w;
        let bottom = y + h;
        let mid_x = x + w * 0.5;
        let mid_y = y + h * 0.5;

        if right > short + AX_BOUNDS_TOLERANCE_PT
            && right <= long + AX_BOUNDS_TOLERANCE_PT
            && mid_y <= short + AX_BOUNDS_TOLERANCE_PT
        {
            in_landscape_only = true;
        }
        if mid_y > short + AX_BOUNDS_TOLERANCE_PT
            && bottom <= long + AX_BOUNDS_TOLERANCE_PT
            && mid_x <= short + AX_BOUNDS_TOLERANCE_PT
        {
            in_portrait_only = true;
        }
    }

    if rw < rh && in_landscape_only && !in_portrait_only {
        return (rh, rw);
    }
    if rw > rh && in_portrait_only && !in_landscape_only {
        return (rh, rw);
    }
    root
}

/// Reconciled AX logical screen bounds and tracked orientation after one AX read.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ReconciledAxLayout {
    pub(crate) screen: (f64, f64),
    pub(crate) orientation: ScreenOrientation,
}

/// Reconciles AX root bounds and tracked orientation after an AX snapshot read.
///
/// Prefers `live_orientation`, then verified `metadata_orientation`, over any
/// AX child aspect heuristic in both directions. When no orientation query
/// succeeds, never fabricates `LandscapeLeft` from aspect alone because
/// guessing the wrong landscape side reverses both HID axes.
#[must_use]
pub(crate) fn reconcile_ax_layout(
    raw_screen: (f64, f64),
    frames: &[(f64, f64, f64, f64)],
    live_orientation: Option<ScreenOrientation>,
    metadata_orientation: Option<ScreenOrientation>,
    previous_orientation: ScreenOrientation,
    allow_aspect_heuristic: bool,
) -> ReconciledAxLayout {
    let verified_orientation = live_orientation.or(metadata_orientation);
    let screen = reconcile_ax_bounds(
        raw_screen,
        frames,
        verified_orientation,
        allow_aspect_heuristic,
    );
    let orientation = match verified_orientation {
        Some(orient) => orient,
        None => {
            if screen.0 < screen.1 && previous_orientation.is_landscape() {
                ScreenOrientation::Portrait
            } else {
                previous_orientation
            }
        }
    };
    ReconciledAxLayout {
        screen,
        orientation,
    }
}

/// Applies the active [`ScreenOrientation`] rotation from logical `(x, y)` in
/// `[0..logical_w, 0..logical_h]` into normalized physical sensor coordinates
/// `(u_phys, v_phys)` in `[0.0, 1.0]`.
#[must_use]
pub(crate) fn logical_to_physical_unit(
    x: f64,
    y: f64,
    logical_w: f64,
    logical_h: f64,
    orientation: ScreenOrientation,
) -> (f64, f64) {
    let norm = |coord: f64, extent: f64| -> f64 {
        if !coord.is_finite() || !extent.is_finite() || extent <= 0.0 {
            return 0.0;
        }
        (coord / extent).clamp(0.0, 1.0)
    };
    let u = norm(x, logical_w);
    let v = norm(y, logical_h);
    match orientation {
        ScreenOrientation::Portrait => (u, v),
        ScreenOrientation::PortraitUpsideDown => (1.0 - u, 1.0 - v),
        ScreenOrientation::LandscapeLeft => (1.0 - v, u),
        ScreenOrientation::LandscapeRight => (v, 1.0 - u),
    }
}

/// Converts logical top-left screen points `(x, y)` into 0..=65535 hardware HID
/// touchscreen coordinates, applying `orientation` rotation and boundary clamping.
#[must_use]
pub(crate) fn point_to_hid(
    x: f64,
    y: f64,
    logical_w: f64,
    logical_h: f64,
    orientation: ScreenOrientation,
) -> (u16, u16) {
    let (pu, pv) = logical_to_physical_unit(x, y, logical_w, logical_h, orientation);
    let clamp_u16 = |v: f64| (v * 65535.0).round().clamp(0.0, 65535.0) as u16;
    (clamp_u16(pu), clamp_u16(pv))
}

/// Converts logical top-left screen points `(x, y)` into physical display pixel
/// coordinates for `IndigoHidClient::send_digitizer`.
#[must_use]
pub(crate) fn point_to_digitizer_px(
    x: f64,
    y: f64,
    logical_w: f64,
    logical_h: f64,
    scale: f64,
    orientation: ScreenOrientation,
) -> (f64, f64) {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let (pu, pv) = logical_to_physical_unit(x, y, logical_w, logical_h, orientation);
    let (native_w, native_h) = if orientation.is_landscape() {
        (logical_w.min(logical_h), logical_w.max(logical_h))
    } else {
        (logical_w, logical_h)
    };
    let px_w = if native_w.is_finite() && native_w > 0.0 {
        native_w * scale
    } else {
        0.0
    };
    let px_h = if native_h.is_finite() && native_h > 0.0 {
        native_h * scale
    } else {
        0.0
    };
    ((pu * px_w).clamp(0.0, px_w), (pv * px_h).clamp(0.0, px_h))
}

/// Finds a registered secondary touchscreen surface distinct from
/// [`DIGITIZER_SURFACE_MAIN_TOUCHSCREEN`], if the device advertises one.
#[must_use]
pub(crate) fn secondary_touchscreen_service_id(surfaces: &[HidSurface]) -> Option<u64> {
    surfaces.iter().find_map(|s| {
        if s.service_id == DIGITIZER_SURFACE_MAIN_TOUCHSCREEN {
            return None;
        }
        let is_digitizer_touch = s.primary_usage_page == Some(HID_USAGE_PAGE_DIGITIZER)
            && s.primary_usage == Some(HID_USAGE_TOUCH_SCREEN);
        let is_touch_product = s.product.as_deref().is_some_and(|p| {
            let low = p.to_ascii_lowercase();
            low.contains("touchscreen") && !low.contains("gesture")
        });
        (is_digitizer_touch || is_touch_product).then_some(s.service_id)
    })
}

/// Resolved HID touch route for the currently active display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TouchRoute {
    /// Raw 16-bit normalized touchscreen report on `UniversalHidServiceClient`.
    UniversalTouchscreen { service_id: u64 },
    /// CoreDevice `IndigoHidClient::send_digitizer` routed to a specific display target.
    IndigoDigitizer { target: DigitizerTarget },
}

/// Selects the active HID touch route for the current display state.
///
/// Primary/single-display sessions always use [`DIGITIZER_SURFACE_MAIN_TOUCHSCREEN`]
/// on `UniversalHidServiceClient`. When a secondary/inner display is active on a
/// dual-display device, routes touch events to [`DigitizerTarget::Display`] (or a
/// dedicated secondary touchscreen HID surface) once an active secondary display
/// target is confirmed, and returns an explicit `display_unavailable` error if the
/// active inner display cannot be targeted rather than silently dropping touches.
pub(crate) fn resolve_touch_route(
    secondary_display_active: bool,
    active_display_id: i64,
    surfaces: &[HidSurface],
) -> Result<TouchRoute> {
    if !secondary_display_active {
        return Ok(TouchRoute::UniversalTouchscreen {
            service_id: DIGITIZER_SURFACE_MAIN_TOUCHSCREEN,
        });
    }

    if active_display_id != DEFAULT_DISPLAY_ID
        && let Ok(display_u64) = u64::try_from(active_display_id)
        && display_u64 > 0
    {
        return Ok(TouchRoute::IndigoDigitizer {
            target: DigitizerTarget::Display(display_u64),
        });
    }

    if let Some(service_id) = secondary_touchscreen_service_id(surfaces) {
        return Ok(TouchRoute::UniversalTouchscreen { service_id });
    }

    Err(Error::new(
        "display_unavailable",
        "the active inner display could not be targeted for HID touch input; reconnect after unfolding or fold the device to use the primary display",
    ))
}

/// Planned display-stream transition and metadata update before resolving the
/// HID touch route for an input action.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TouchRoutePlan {
    pub(crate) secondary_active: bool,
    pub(crate) switch_to_display_id: Option<i64>,
    pub(crate) needs_secondary_probe: bool,
    pub(crate) unique_id: Option<String>,
    pub(crate) logical_points: Option<(f64, f64)>,
}

/// Plans stream switching and active-display metadata updates for an input
/// action, honoring confirmed transitions back to the primary display as well
/// as transitions onto a secondary display.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub(crate) fn plan_touch_route(
    allow_alternate_displays: bool,
    displays: &[DisplayDescriptor],
    displays_fresh: bool,
    current_display_id: i64,
    ax_bounds: Option<(f64, f64)>,
    primary_points: (f64, f64),
    fallback_scale: f64,
    orientation: ScreenOrientation,
    coords: &[(f64, f64)],
    stream_stalled_on_primary: bool,
    surfaces: &[HidSurface],
) -> TouchRoutePlan {
    let state = resolve_active_display_state(
        allow_alternate_displays,
        displays,
        displays_fresh,
        current_display_id,
        ax_bounds,
        primary_points,
        fallback_scale,
    );
    let (outer_w, outer_h) = primary_points;
    let outer_max = outer_w.max(outer_h);
    let coords_exceed_outer = coords.iter().any(|&(x, y)| {
        x.is_finite()
            && y.is_finite()
            && (x > outer_max + AX_BOUNDS_TOLERANCE_PT
                || y > outer_max + AX_BOUNDS_TOLERANCE_PT
                || (!orientation.is_landscape()
                    && (x > outer_w + AX_BOUNDS_TOLERANCE_PT
                        || y > outer_h + AX_BOUNDS_TOLERANCE_PT)))
    });
    let secondary_active =
        state.secondary_active || coords_exceed_outer || stream_stalled_on_primary;

    if secondary_active {
        let has_secondary_surface = secondary_touchscreen_service_id(surfaces).is_some();
        let discovered_target = state
            .target_display_id
            .filter(|&id| id != DEFAULT_DISPLAY_ID && (id > 0 || has_secondary_surface));
        let switch_to_display_id = discovered_target.filter(|&id| id != current_display_id);
        let needs_secondary_probe = discovered_target.is_none()
            && (current_display_id == DEFAULT_DISPLAY_ID
                || (current_display_id <= 0 && !has_secondary_surface));
        return TouchRoutePlan {
            secondary_active: true,
            switch_to_display_id,
            needs_secondary_probe,
            unique_id: state.unique_id,
            logical_points: state.logical_points,
        };
    }

    let primary_target_id = state.target_display_id.unwrap_or(DEFAULT_DISPLAY_ID);
    let switch_to_display_id =
        (current_display_id != primary_target_id).then_some(primary_target_id);
    TouchRoutePlan {
        secondary_active: false,
        switch_to_display_id,
        needs_secondary_probe: false,
        unique_id: state.unique_id,
        logical_points: state.logical_points,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use std::io::Write;

    fn make_png(width: u32, height: u32, color_type: u8, rows: &[Vec<u8>]) -> Vec<u8> {
        let mut out = vec![137, 80, 78, 71, 13, 10, 26, 10];
        let mut push_chunk = |kind: &[u8; 4], data: &[u8]| {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            out.extend_from_slice(&[0, 0, 0, 0]);
        };

        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.push(8);
        ihdr.push(color_type);
        ihdr.push(0);
        ihdr.push(0);
        ihdr.push(0);
        push_chunk(b"IHDR", &ihdr);

        let mut raw = Vec::new();
        for row in rows {
            raw.push(0); // filter = None
            raw.extend_from_slice(row);
        }
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(&raw).unwrap();
        let compressed = encoder.finish().unwrap();
        push_chunk(b"IDAT", &compressed);
        push_chunk(b"IEND", &[]);
        out
    }

    #[test]
    fn png_black_detection_distinguishes_solid_black_and_visible_content() {
        // 4x4 opaque black RGBA
        let black_rows = vec![[0, 0, 0, 255].repeat(4); 4];
        let black_png = make_png(4, 4, 6, &black_rows);
        assert_eq!(png_dimensions(&black_png), Some((4, 4)));
        assert_eq!(is_solid_black_png(&black_png), Some(true));

        // Single dim gray pixel in RGBA should NOT be treated as solid black.
        let mut dark_rows = black_rows.clone();
        dark_rows[3][12] = 1;
        let dark_png = make_png(4, 4, 6, &dark_rows);
        assert_eq!(is_solid_black_png(&dark_png), Some(false));

        // RGB solid black vs non-black
        let rgb_black = make_png(3, 2, 2, &vec![vec![0u8; 9]; 2]);
        assert_eq!(is_solid_black_png(&rgb_black), Some(true));
        let mut rgb_lit_rows = vec![vec![0u8; 9]; 2];
        rgb_lit_rows[1][5] = 42;
        let rgb_lit = make_png(3, 2, 2, &rgb_lit_rows);
        assert_eq!(is_solid_black_png(&rgb_lit), Some(false));

        // Corrupt bytes fail open (None).
        assert_eq!(is_solid_black_png(b"not a png"), None);
    }

    #[test]
    fn png_black_detection_handles_sub_up_average_paeth_filters() {
        // Build a 2x2 RGB PNG where row 0 uses Sub filter and row 1 uses Paeth filter.
        let mut out = vec![137, 80, 78, 71, 13, 10, 26, 10];
        let mut push_chunk = |kind: &[u8; 4], data: &[u8]| {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            out.extend_from_slice(&[0, 0, 0, 0]);
        };
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&2u32.to_be_bytes());
        ihdr.extend_from_slice(&2u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        push_chunk(b"IHDR", &ihdr);

        // Row 0 (Sub): pixel 0 = (0,0,0), pixel 1 delta = (10,0,0) -> (10,0,0)
        // Row 1 (Paeth): all zeros delta -> inherits non-black pixel from row 0
        let raw = vec![1, 0, 0, 0, 10, 0, 0, 4, 0, 0, 0, 0, 0, 0];
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(&raw).unwrap();
        push_chunk(b"IDAT", &enc.finish().unwrap());
        push_chunk(b"IEND", &[]);
        assert_eq!(is_solid_black_png(&out), Some(false));
    }

    #[test]
    fn reconcile_ax_bounds_swaps_unfolded_duo_landscape_and_preserves_portrait() {
        // Unfolded iPhone Duo Settings repro: root 669x951, Battery [20, 489, 360, 52],
        // right-hand column [420, 326, 447, 52] (right=867 > 669).
        let unfolded_frames = [(20.0, 489.0, 360.0, 52.0), (420.0, 326.0, 447.0, 52.0)];
        assert_eq!(
            reconcile_ax_bounds((669.0, 951.0), &unfolded_frames, None, true),
            (951.0, 669.0)
        );

        // Normal portrait iPhone with a wide horizontal carousel extending past 393
        // PLUS a bottom tab bar at y=770..852 must NOT be swapped.
        let portrait_with_carousel = [
            (20.0, 200.0, 300.0, 120.0),
            (340.0, 200.0, 300.0, 120.0), // right = 640 > 393
            (0.0, 770.0, 393.0, 82.0),    // bottom tab bar in portrait-only region
        ];
        assert_eq!(
            reconcile_ax_bounds((393.0, 852.0), &portrait_with_carousel, None, false),
            (393.0, 852.0)
        );

        // Unfolded Duo in portrait orientation stays 669x951.
        let unfolded_portrait = [(20.0, 120.0, 629.0, 52.0), (20.0, 860.0, 629.0, 52.0)];
        assert_eq!(
            reconcile_ax_bounds((669.0, 951.0), &unfolded_portrait, None, true),
            (669.0, 951.0)
        );

        // Explicit landscape orientation swaps portrait root even when portrait-only items exist.
        assert_eq!(
            reconcile_ax_bounds(
                (669.0, 951.0),
                &[(20.0, 100.0, 300.0, 50.0)],
                Some(ScreenOrientation::LandscapeLeft),
                false,
            ),
            (951.0, 669.0)
        );
    }

    #[test]
    fn portrait_carousel_never_corrupts_standard_iphone_and_query_failure_never_invents_landscape_left()
     {
        // Standard 393x852 portrait iPhone with an off-screen horizontal carousel
        // child and NO low-screen element must stay 393x852.
        let carousel_only = [(340.0, 200.0, 300.0, 120.0)];

        // Live Portrait wins over any AX aspect heuristic (even with heuristic enabled).
        let live_portrait = reconcile_ax_layout(
            (393.0, 852.0),
            &carousel_only,
            Some(ScreenOrientation::Portrait),
            None,
            ScreenOrientation::Portrait,
            true,
        );
        assert_eq!(live_portrait.screen, (393.0, 852.0));
        assert_eq!(live_portrait.orientation, ScreenOrientation::Portrait);

        // Live Portrait also corrects an already-swapped root frame back to portrait.
        let restored_portrait = reconcile_ax_layout(
            (852.0, 393.0),
            &carousel_only,
            Some(ScreenOrientation::Portrait),
            None,
            ScreenOrientation::LandscapeRight,
            true,
        );
        assert_eq!(restored_portrait.screen, (393.0, 852.0));
        assert_eq!(restored_portrait.orientation, ScreenOrientation::Portrait);

        // Live PortraitUpsideDown also prevents landscape swap.
        let upside_down = reconcile_ax_layout(
            (393.0, 852.0),
            &carousel_only,
            Some(ScreenOrientation::PortraitUpsideDown),
            None,
            ScreenOrientation::Portrait,
            true,
        );
        assert_eq!(upside_down.screen, (393.0, 852.0));
        assert_eq!(
            upside_down.orientation,
            ScreenOrientation::PortraitUpsideDown
        );

        // On a standard single-display iPhone (allow_aspect_heuristic=false),
        // even a failed orientation query preserves 393x852 portrait bounds.
        let standard_no_orient = reconcile_ax_layout(
            (393.0, 852.0),
            &carousel_only,
            None,
            None,
            ScreenOrientation::Portrait,
            false,
        );
        assert_eq!(standard_no_orient.screen, (393.0, 852.0));
        assert_eq!(standard_no_orient.orientation, ScreenOrientation::Portrait);

        // When orientation queries fail on landscape bounds, never invent LandscapeLeft
        // from aspect alone (which reverses both HID axes on LandscapeRight).
        let failed_landscape_query = reconcile_ax_layout(
            (852.0, 393.0),
            &[],
            None,
            None,
            ScreenOrientation::Portrait,
            false,
        );
        assert_eq!(failed_landscape_query.screen, (852.0, 393.0));
        assert_eq!(
            failed_landscape_query.orientation,
            ScreenOrientation::Portrait
        );
        assert_ne!(
            failed_landscape_query.orientation,
            ScreenOrientation::LandscapeLeft
        );

        // Verified display metadata orientation is honored when live query fails.
        let metadata_landscape_right = reconcile_ax_layout(
            (669.0, 951.0),
            &[(20.0, 489.0, 360.0, 52.0), (420.0, 326.0, 447.0, 52.0)],
            None,
            Some(ScreenOrientation::LandscapeRight),
            ScreenOrientation::Portrait,
            true,
        );
        assert_eq!(metadata_landscape_right.screen, (951.0, 669.0));
        assert_eq!(
            metadata_landscape_right.orientation,
            ScreenOrientation::LandscapeRight
        );
    }

    #[test]
    fn point_to_hid_transforms_all_four_orientations_and_clamps_boundaries() {
        // Portrait: identical to direct linear scaling.
        assert_eq!(
            point_to_hid(0.0, 0.0, 393.0, 852.0, ScreenOrientation::Portrait),
            (0, 0)
        );
        assert_eq!(
            point_to_hid(393.0, 852.0, 393.0, 852.0, ScreenOrientation::Portrait),
            (65535, 65535)
        );
        assert_eq!(
            point_to_hid(196.5, 426.0, 393.0, 852.0, ScreenOrientation::Portrait),
            (32768, 32768)
        );

        // PortraitUpsideDown: 180-degree rotation.
        assert_eq!(
            point_to_hid(
                0.0,
                0.0,
                393.0,
                852.0,
                ScreenOrientation::PortraitUpsideDown
            ),
            (65535, 65535)
        );
        assert_eq!(
            point_to_hid(
                393.0,
                852.0,
                393.0,
                852.0,
                ScreenOrientation::PortraitUpsideDown
            ),
            (0, 0)
        );

        // LandscapeLeft (90 deg CCW): logical (0,0) -> physical top-right (65535, 0),
        // logical (w, 0) -> physical bottom-right (65535, 65535),
        // logical (0, h) -> physical top-left (0, 0).
        assert_eq!(
            point_to_hid(0.0, 0.0, 951.0, 669.0, ScreenOrientation::LandscapeLeft),
            (65535, 0)
        );
        assert_eq!(
            point_to_hid(951.0, 0.0, 951.0, 669.0, ScreenOrientation::LandscapeLeft),
            (65535, 65535)
        );
        assert_eq!(
            point_to_hid(0.0, 669.0, 951.0, 669.0, ScreenOrientation::LandscapeLeft),
            (0, 0)
        );
        assert_eq!(
            point_to_hid(951.0, 669.0, 951.0, 669.0, ScreenOrientation::LandscapeLeft),
            (0, 65535)
        );

        // LandscapeRight (90 deg CW): logical (0,0) -> physical bottom-left (0, 65535),
        // logical (w, 0) -> physical top-left (0, 0),
        // logical (0, h) -> physical bottom-right (65535, 65535).
        assert_eq!(
            point_to_hid(0.0, 0.0, 951.0, 669.0, ScreenOrientation::LandscapeRight),
            (0, 65535)
        );
        assert_eq!(
            point_to_hid(951.0, 0.0, 951.0, 669.0, ScreenOrientation::LandscapeRight),
            (0, 0)
        );
        assert_eq!(
            point_to_hid(0.0, 669.0, 951.0, 669.0, ScreenOrientation::LandscapeRight),
            (65535, 65535)
        );
        assert_eq!(
            point_to_hid(
                951.0,
                669.0,
                951.0,
                669.0,
                ScreenOrientation::LandscapeRight
            ),
            (65535, 0)
        );

        // Out-of-bounds and non-finite coordinates clamp safely.
        assert_eq!(
            point_to_hid(-50.0, 9999.0, 951.0, 669.0, ScreenOrientation::Portrait),
            (0, 65535)
        );
        assert_eq!(
            point_to_hid(
                f64::NAN,
                f64::INFINITY,
                951.0,
                669.0,
                ScreenOrientation::Portrait
            ),
            (0, 0)
        );
    }

    #[test]
    fn orientation_conversions_resolve_flat_fallback_and_interface_flip() {
        assert_eq!(
            ScreenOrientation::from_device_orientation(
                &Orientation::FaceUp,
                &Orientation::LandscapeLeft
            ),
            Some(ScreenOrientation::LandscapeLeft)
        );
        assert_eq!(
            ScreenOrientation::from_device_orientation(
                &Orientation::LandscapeRight,
                &Orientation::Portrait
            ),
            Some(ScreenOrientation::LandscapeRight)
        );
        assert_eq!(
            ScreenOrientation::from_interface_orientation(InterfaceOrientation::LandscapeRight),
            Some(ScreenOrientation::LandscapeLeft)
        );
        assert_eq!(
            ScreenOrientation::from_interface_orientation(InterfaceOrientation::LandscapeLeft),
            Some(ScreenOrientation::LandscapeRight)
        );
        assert_eq!(
            ScreenOrientation::from_interface_orientation(InterfaceOrientation::Unknown),
            None
        );
    }

    #[test]
    fn media_support_display_parsing_and_candidate_selection() {
        let mut outer = plist::Dictionary::new();
        outer.insert("displayID".into(), plist::Value::Integer(1.into()));
        outer.insert(
            "displayUniqueID".into(),
            plist::Value::String("OUTER-UUID".into()),
        );
        outer.insert("pixelWidth".into(), plist::Value::Integer(1398.into()));
        outer.insert("pixelHeight".into(), plist::Value::Integer(2034.into()));
        outer.insert("scale".into(), plist::Value::Real(3.0));
        outer.insert("isPrimary".into(), plist::Value::Boolean(true));
        outer.insert("isActive".into(), plist::Value::Boolean(false));

        let mut inner = plist::Dictionary::new();
        inner.insert("displayID".into(), plist::Value::Integer(2.into()));
        inner.insert(
            "displayUniqueID".into(),
            plist::Value::String("INNER-UUID".into()),
        );
        inner.insert("pixelWidth".into(), plist::Value::Integer(2007.into()));
        inner.insert("pixelHeight".into(), plist::Value::Integer(2853.into()));
        inner.insert("scale".into(), plist::Value::Real(3.0));
        inner.insert("isPrimary".into(), plist::Value::Boolean(false));
        inner.insert("isActive".into(), plist::Value::Boolean(true));

        let mut root = plist::Dictionary::new();
        root.insert(
            "displays".into(),
            plist::Value::Array(vec![
                plist::Value::Dictionary(outer),
                plist::Value::Dictionary(inner),
            ]),
        );

        let displays = parse_media_support_displays(&plist::Value::Dictionary(root));
        assert_eq!(displays.len(), 2);

        let active = select_active_display(&displays, Some(1), Some((951.0, 669.0)), 3.0)
            .expect("should pick unfolded inner display");
        assert_eq!(active.display_id, Some(2));
        assert_eq!(active.unique_id.as_deref(), Some("INNER-UUID"));

        let cands =
            screenshot_display_candidates(&displays, None, 2, Some((951.0, 669.0)), 3.0, true);
        assert_eq!(cands.first().unwrap().as_deref(), Some("INNER-UUID"));
        assert!(cands.contains(&None));
        assert!(cands.contains(&Some("OUTER-UUID".to_string())));

        // Single-display device never probes alternates.
        let single_cands = screenshot_display_candidates(&displays[..1], None, 1, None, 3.0, false);
        assert_eq!(single_cands, vec![None]);
    }

    #[test]
    fn touch_route_targets_secondary_display_or_errors_explicitly() {
        let primary_only = vec![HidSurface {
            service_id: DIGITIZER_SURFACE_MAIN_TOUCHSCREEN,
            product: Some("CoreDevice touchscreen(nil)".into()),
            primary_usage: Some(HID_USAGE_TOUCH_SCREEN),
            primary_usage_page: Some(HID_USAGE_PAGE_DIGITIZER),
        }];

        // Primary display uses UniversalTouchscreen on 257.
        assert_eq!(
            resolve_touch_route(false, DEFAULT_DISPLAY_ID, &primary_only).unwrap(),
            TouchRoute::UniversalTouchscreen {
                service_id: DIGITIZER_SURFACE_MAIN_TOUCHSCREEN,
            }
        );

        // Active secondary display ID 2 routes through Indigo DigitizerTarget::Display(2).
        assert_eq!(
            resolve_touch_route(true, 2, &primary_only).unwrap(),
            TouchRoute::IndigoDigitizer {
                target: DigitizerTarget::Display(2),
            }
        );

        // Secondary UHID touchscreen surface works when numeric display ID is unavailable.
        let with_secondary_surface = vec![
            primary_only[0].clone(),
            HidSurface {
                service_id: 513,
                product: Some("CoreDevice touchscreen(inner)".into()),
                primary_usage: Some(HID_USAGE_TOUCH_SCREEN),
                primary_usage_page: Some(HID_USAGE_PAGE_DIGITIZER),
            },
        ];
        assert_eq!(
            resolve_touch_route(true, DEFAULT_DISPLAY_ID, &with_secondary_surface).unwrap(),
            TouchRoute::UniversalTouchscreen { service_id: 513 }
        );

        // Secondary display stream on display ID 0 must NOT silently fall back to
        // DigitizerTarget::Display(0) (which serializes identically to MainScreen = 0)
        // when no secondary UHID touchscreen surface exists.
        let zero_err = resolve_touch_route(true, 0, &primary_only).unwrap_err();
        assert_eq!(zero_err.code, "display_unavailable");

        // When a dedicated secondary UHID touchscreen surface exists, display ID 0
        // still routes through that verified secondary surface.
        assert_eq!(
            resolve_touch_route(true, 0, &with_secondary_surface).unwrap(),
            TouchRoute::UniversalTouchscreen { service_id: 513 }
        );

        // Active inner display with no targetable display ID or surface fails loudly.
        let err = resolve_touch_route(true, DEFAULT_DISPLAY_ID, &primary_only).unwrap_err();
        assert_eq!(err.code, "display_unavailable");
    }

    #[test]
    fn fold_back_to_primary_display_updates_stream_and_touch_route_to_main_screen() {
        let primary_only = vec![HidSurface {
            service_id: DIGITIZER_SURFACE_MAIN_TOUCHSCREEN,
            product: Some("CoreDevice touchscreen(nil)".into()),
            primary_usage: Some(HID_USAGE_TOUCH_SCREEN),
            primary_usage_page: Some(HID_USAGE_PAGE_DIGITIZER),
        }];
        let folded_displays = vec![
            DisplayDescriptor {
                display_id: Some(DEFAULT_DISPLAY_ID),
                unique_id: Some("OUTER-UUID".into()),
                width_px: Some(1398.0),
                height_px: Some(2034.0),
                scale: Some(3.0),
                active: Some(true),
                primary: Some(true),
                ..Default::default()
            },
            DisplayDescriptor {
                display_id: Some(2),
                unique_id: Some("INNER-UUID".into()),
                width_px: Some(2007.0),
                height_px: Some(2853.0),
                scale: Some(3.0),
                active: Some(false),
                primary: Some(false),
                ..Default::default()
            },
        ];

        // Cached stream_display_id is still 2 (inner), while fresh metadata and AX
        // point back to the outer primary display (466x678).
        let plan = plan_touch_route(
            true,
            &folded_displays,
            true,
            2,
            Some((466.0, 678.0)),
            (466.0, 678.0),
            3.0,
            ScreenOrientation::Portrait,
            &[(200.0, 300.0)],
            false,
            &primary_only,
        );
        assert!(!plan.secondary_active);
        assert_eq!(plan.switch_to_display_id, Some(DEFAULT_DISPLAY_ID));
        assert_eq!(plan.unique_id.as_deref(), Some("OUTER-UUID"));
        let route =
            resolve_touch_route(plan.secondary_active, DEFAULT_DISPLAY_ID, &primary_only).unwrap();
        assert_eq!(
            route,
            TouchRoute::UniversalTouchscreen {
                service_id: DIGITIZER_SURFACE_MAIN_TOUCHSCREEN,
            }
        );

        // Even when metadata lacks an explicit active flag (or is empty), fresh AX
        // matching the primary display overrides a stale secondary stream ID.
        let ax_only_plan = plan_touch_route(
            true,
            &[],
            false,
            2,
            Some((466.0, 678.0)),
            (466.0, 678.0),
            3.0,
            ScreenOrientation::Portrait,
            &[(200.0, 300.0)],
            false,
            &primary_only,
        );
        assert!(!ax_only_plan.secondary_active);
        assert_eq!(ax_only_plan.switch_to_display_id, Some(DEFAULT_DISPLAY_ID));

        // Fresh metadata marking primary active overrides stale inner AX bounds too.
        let stale_ax_plan = plan_touch_route(
            true,
            &folded_displays,
            true,
            2,
            Some((951.0, 669.0)),
            (466.0, 678.0),
            3.0,
            ScreenOrientation::Portrait,
            &[(200.0, 300.0)],
            false,
            &primary_only,
        );
        assert!(!stale_ax_plan.secondary_active);
        assert_eq!(stale_ax_plan.switch_to_display_id, Some(DEFAULT_DISPLAY_ID));
        assert_eq!(stale_ax_plan.logical_points, Some((466.0, 678.0)));
    }

    #[test]
    fn stale_primary_metadata_does_not_override_unfolded_ax_or_secondary_stream() {
        let primary_only = vec![HidSurface {
            service_id: DIGITIZER_SURFACE_MAIN_TOUCHSCREEN,
            product: Some("CoreDevice touchscreen(nil)".into()),
            primary_usage: Some(HID_USAGE_TOUCH_SCREEN),
            primary_usage_page: Some(HID_USAGE_PAGE_DIGITIZER),
        }];
        let stale_folded_displays = vec![
            DisplayDescriptor {
                display_id: Some(DEFAULT_DISPLAY_ID),
                unique_id: Some("OUTER-UUID".into()),
                width_px: Some(1398.0),
                height_px: Some(2034.0),
                scale: Some(3.0),
                active: Some(true),
                primary: Some(true),
                ..Default::default()
            },
            DisplayDescriptor {
                display_id: Some(2),
                unique_id: Some("INNER-UUID".into()),
                width_px: Some(2007.0),
                height_px: Some(2853.0),
                scale: Some(3.0),
                active: Some(false),
                primary: Some(false),
                ..Default::default()
            },
        ];

        // Rediscovery returned empty (displays_fresh = false), stream is on inner
        // display 2, fresh AX reports unfolded inner bounds (951x669), and tap
        // coordinates (200, 300) fall inside outer limits -> must stay on inner
        // display 2 and never switch back to MainScreen.
        let active_inner_plan = plan_touch_route(
            true,
            &stale_folded_displays,
            false,
            2,
            Some((951.0, 669.0)),
            (466.0, 678.0),
            3.0,
            ScreenOrientation::Portrait,
            &[(200.0, 300.0)],
            false,
            &primary_only,
        );
        assert!(active_inner_plan.secondary_active);
        assert_eq!(active_inner_plan.switch_to_display_id, None);
        assert_eq!(
            resolve_touch_route(active_inner_plan.secondary_active, 2, &primary_only).unwrap(),
            TouchRoute::IndigoDigitizer {
                target: DigitizerTarget::Display(2),
            }
        );

        // When no verified secondary stream is active yet (still on primary stream 1)
        // and rediscovery failed, conflicting fresh inner AX bounds must NOT fall back
        // to MainScreen: keep secondary_active = true so unresolved targets fail closed.
        let unverified_inner_plan = plan_touch_route(
            true,
            &stale_folded_displays,
            false,
            DEFAULT_DISPLAY_ID,
            Some((951.0, 669.0)),
            (466.0, 678.0),
            3.0,
            ScreenOrientation::Portrait,
            &[(200.0, 300.0)],
            false,
            &primary_only,
        );
        assert!(unverified_inner_plan.secondary_active);
        assert!(unverified_inner_plan.needs_secondary_probe);
        let err = resolve_touch_route(
            unverified_inner_plan.secondary_active,
            DEFAULT_DISPLAY_ID,
            &primary_only,
        )
        .unwrap_err();
        assert_eq!(err.code, "display_unavailable");
    }

    #[tokio::test]
    async fn confirmed_active_inner_display_black_screenshot_succeeds_without_switching() {
        struct MockBackend {
            displays: Vec<DisplayDescriptor>,
            refreshed_displays: Option<Vec<DisplayDescriptor>>,
            responses: std::collections::HashMap<Option<String>, Result<Vec<u8>>>,
            calls: Vec<Option<String>>,
        }

        impl ScreenshotCaptureBackend for MockBackend {
            fn displays(&self) -> &[DisplayDescriptor] {
                &self.displays
            }

            async fn take_screenshot(
                &mut self,
                display_unique_id: Option<&str>,
            ) -> Result<Vec<u8>> {
                let key = display_unique_id.map(ToString::to_string);
                self.calls.push(key.clone());
                match self.responses.get(&key) {
                    Some(Ok(bytes)) => Ok(bytes.clone()),
                    Some(Err(err)) => Err(Error::new(err.code, err.message.clone())),
                    None => Err(Error::new("display_unavailable", "no mock frame")),
                }
            }

            async fn refresh_display_metadata(&mut self) -> bool {
                if let Some(fresh) = self.refreshed_displays.take() {
                    let ok = !fresh.is_empty();
                    self.displays = fresh;
                    ok
                } else {
                    false
                }
            }

            fn is_poisoned(&self) -> bool {
                false
            }
        }

        // 1x-scaled dimensions keep test PNGs tiny while matching real logical points
        // (outer 466x678, inner 669x951).
        let inner_black_png = make_png(669, 951, 0, &vec![vec![0u8; 669]; 951]);
        let outer_lit_rows = {
            let mut rows = vec![vec![0u8; 466]; 678];
            rows[0][0] = 255;
            rows
        };
        let outer_lit_png = make_png(466, 678, 0, &outer_lit_rows);
        let outer_black_png = make_png(466, 678, 0, &vec![vec![0u8; 466]; 678]);

        let displays = vec![
            DisplayDescriptor {
                display_id: Some(DEFAULT_DISPLAY_ID),
                unique_id: Some("OUTER-UUID".into()),
                width_px: Some(466.0),
                height_px: Some(678.0),
                scale: Some(1.0),
                active: Some(false),
                primary: Some(true),
                ..Default::default()
            },
            DisplayDescriptor {
                display_id: Some(2),
                unique_id: Some("INNER-UUID".into()),
                width_px: Some(669.0),
                height_px: Some(951.0),
                scale: Some(1.0),
                active: Some(true),
                primary: Some(false),
                ..Default::default()
            },
        ];

        // Case 1: Confirmed active inner display returns an intentionally all-black PNG.
        // Must succeed immediately with the inner PNG and NEVER probe or return the lit outer screen.
        let mut responses = std::collections::HashMap::new();
        responses.insert(Some("INNER-UUID".into()), Ok(inner_black_png.clone()));
        responses.insert(Some("OUTER-UUID".into()), Ok(outer_lit_png.clone()));
        responses.insert(None, Ok(outer_lit_png.clone()));

        let mut backend = MockBackend {
            displays: displays.clone(),
            refreshed_displays: None,
            responses,
            calls: Vec::new(),
        };
        let outcome = capture_multi_display_screenshot(
            &mut backend,
            CaptureContext {
                cached_unique_id: None,
                stream_display_id: 2,
                ax_bounds: Some((951.0, 669.0)),
                primary_points: (466.0, 678.0),
                fallback_scale: 1.0,
                allow_alternate_displays: true,
                stream_primary_dark: false,
            },
        )
        .await
        .expect("intentionally black confirmed inner display must succeed");
        assert_eq!(outcome.unique_id.as_deref(), Some("INNER-UUID"));
        assert_eq!(outcome.png, inner_black_png);
        assert_eq!(backend.calls, vec![Some("INNER-UUID".into())]);

        // Case 2: Unconfirmed default `None` capture returns solid-black outer frame ->
        // refreshes metadata, probes confirmed INNER-UUID, and accepts its intentionally black frame.
        let mut responses2 = std::collections::HashMap::new();
        responses2.insert(None, Ok(outer_black_png.clone()));
        responses2.insert(Some("INNER-UUID".into()), Ok(inner_black_png.clone()));
        responses2.insert(Some("OUTER-UUID".into()), Ok(outer_lit_png));
        let mut backend2 = MockBackend {
            displays: Vec::new(),
            refreshed_displays: Some(displays),
            responses: responses2,
            calls: Vec::new(),
        };
        let outcome2 = capture_multi_display_screenshot(
            &mut backend2,
            CaptureContext {
                cached_unique_id: None,
                stream_display_id: 2,
                ax_bounds: Some((951.0, 669.0)),
                primary_points: (466.0, 678.0),
                fallback_scale: 1.0,
                allow_alternate_displays: true,
                stream_primary_dark: false,
            },
        )
        .await
        .expect("probing after unconfirmed black default should accept confirmed black inner");
        assert_eq!(outcome2.unique_id.as_deref(), Some("INNER-UUID"));
        assert_eq!(outcome2.png, inner_black_png);
        assert_eq!(backend2.calls, vec![None, Some("INNER-UUID".into())]);

        // Case 3: Unconfirmed default `None` returns solid-black outer frame while secondary
        // is active and no alternate display produces a frame -> returns display_unavailable.
        let mut responses3 = std::collections::HashMap::new();
        responses3.insert(None, Ok(outer_black_png));
        let mut backend3 = MockBackend {
            displays: Vec::new(),
            refreshed_displays: None,
            responses: responses3,
            calls: Vec::new(),
        };
        let err3 = capture_multi_display_screenshot(
            &mut backend3,
            CaptureContext {
                cached_unique_id: None,
                stream_display_id: 2,
                ax_bounds: Some((951.0, 669.0)),
                primary_points: (466.0, 678.0),
                fallback_scale: 1.0,
                allow_alternate_displays: true,
                stream_primary_dark: false,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err3.code, "display_unavailable");
    }

    #[tokio::test]
    async fn posture_change_screenshot_tries_metadata_active_inner_uid_before_cached_outer_uid() {
        struct MockBackend {
            displays: Vec<DisplayDescriptor>,
            responses: std::collections::HashMap<Option<String>, Result<Vec<u8>>>,
            calls: Vec<Option<String>>,
        }

        impl ScreenshotCaptureBackend for MockBackend {
            fn displays(&self) -> &[DisplayDescriptor] {
                &self.displays
            }

            async fn take_screenshot(
                &mut self,
                display_unique_id: Option<&str>,
            ) -> Result<Vec<u8>> {
                let key = display_unique_id.map(ToString::to_string);
                self.calls.push(key.clone());
                match self.responses.get(&key) {
                    Some(Ok(bytes)) => Ok(bytes.clone()),
                    Some(Err(err)) => Err(Error::new(err.code, err.message.clone())),
                    None => Err(Error::new("display_unavailable", "no mock frame")),
                }
            }

            async fn refresh_display_metadata(&mut self) -> bool {
                !self.displays.is_empty()
            }

            fn is_poisoned(&self) -> bool {
                false
            }
        }

        let inner_black_png = make_png(669, 951, 0, &vec![vec![0u8; 669]; 951]);
        let outer_lit_rows = {
            let mut rows = vec![vec![0u8; 466]; 678];
            rows[0][0] = 255;
            rows
        };
        let outer_lit_png = make_png(466, 678, 0, &outer_lit_rows);

        let displays = vec![
            DisplayDescriptor {
                display_id: Some(DEFAULT_DISPLAY_ID),
                unique_id: Some("OUTER-UUID".into()),
                width_px: Some(466.0),
                height_px: Some(678.0),
                scale: Some(1.0),
                active: Some(false),
                primary: Some(true),
                ..Default::default()
            },
            DisplayDescriptor {
                display_id: Some(2),
                unique_id: Some("INNER-UUID".into()),
                width_px: Some(669.0),
                height_px: Some(951.0),
                scale: Some(1.0),
                active: Some(true),
                primary: Some(false),
                ..Default::default()
            },
        ];

        let mut responses = std::collections::HashMap::new();
        responses.insert(Some("OUTER-UUID".into()), Ok(outer_lit_png));
        responses.insert(Some("INNER-UUID".into()), Ok(inner_black_png.clone()));

        let mut backend = MockBackend {
            displays,
            responses,
            calls: Vec::new(),
        };

        // Cached UID still points at OUTER-UUID (which returns nonblack pixels) after a
        // posture change without an intervening AX read, while metadata identifies
        // INNER-UUID as active and INNER-UUID returns an intentionally all-black PNG.
        let outcome = capture_multi_display_screenshot(
            &mut backend,
            CaptureContext {
                cached_unique_id: Some("OUTER-UUID"),
                stream_display_id: DEFAULT_DISPLAY_ID,
                ax_bounds: None,
                primary_points: (466.0, 678.0),
                fallback_scale: 1.0,
                allow_alternate_displays: true,
                stream_primary_dark: false,
            },
        )
        .await
        .expect("confirmed active inner UID must win over stale cached outer UID");
        assert_eq!(outcome.unique_id.as_deref(), Some("INNER-UUID"));
        assert_eq!(outcome.png, inner_black_png);
        assert_eq!(backend.calls, vec![Some("INNER-UUID".into())]);
    }

    #[test]
    fn png_black_detection_handles_grayscale_indexed_and_interlaced_fail_open() {
        // Grayscale 8-bit solid black vs lit
        let gray_black = make_png(4, 3, 0, &vec![vec![0u8; 4]; 3]);
        assert_eq!(is_solid_black_png(&gray_black), Some(true));
        let mut gray_lit_rows = vec![vec![0u8; 4]; 3];
        gray_lit_rows[2][1] = 7;
        let gray_lit = make_png(4, 3, 0, &gray_lit_rows);
        assert_eq!(is_solid_black_png(&gray_lit), Some(false));

        // Gray+Alpha 8-bit opaque black vs lit
        let ga_black = make_png(2, 2, 4, &vec![vec![0, 255, 0, 255]; 2]);
        assert_eq!(is_solid_black_png(&ga_black), Some(true));
        let ga_lit = make_png(2, 2, 4, &[vec![0, 255, 0, 255], vec![0, 255, 3, 255]]);
        assert_eq!(is_solid_black_png(&ga_lit), Some(false));

        // Indexed (PLTE) black vs lit
        let mut indexed = vec![137, 80, 78, 71, 13, 10, 26, 10];
        let push = |buf: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]| {
            buf.extend_from_slice(&(data.len() as u32).to_be_bytes());
            buf.extend_from_slice(kind);
            buf.extend_from_slice(data);
            buf.extend_from_slice(&[0, 0, 0, 0]);
        };
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&2u32.to_be_bytes());
        ihdr.extend_from_slice(&1u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 3, 0, 0, 0]);
        push(&mut indexed, b"IHDR", &ihdr);
        push(&mut indexed, b"PLTE", &[0, 0, 0, 255, 128, 0]);
        let mut enc_black = ZlibEncoder::new(Vec::new(), Compression::fast());
        enc_black.write_all(&[0, 0, 0]).unwrap();
        let mut indexed_black = indexed.clone();
        push(&mut indexed_black, b"IDAT", &enc_black.finish().unwrap());
        push(&mut indexed_black, b"IEND", &[]);
        assert_eq!(is_solid_black_png(&indexed_black), Some(true));

        let mut enc_lit = ZlibEncoder::new(Vec::new(), Compression::fast());
        enc_lit.write_all(&[0, 0, 1]).unwrap();
        push(&mut indexed, b"IDAT", &enc_lit.finish().unwrap());
        push(&mut indexed, b"IEND", &[]);
        assert_eq!(is_solid_black_png(&indexed), Some(false));

        // Interlaced PNG fails open (None) rather than falsely flagging solid black.
        let mut interlaced = vec![137, 80, 78, 71, 13, 10, 26, 10];
        let mut ihdr_interlaced = Vec::new();
        ihdr_interlaced.extend_from_slice(&2u32.to_be_bytes());
        ihdr_interlaced.extend_from_slice(&2u32.to_be_bytes());
        ihdr_interlaced.extend_from_slice(&[8, 2, 0, 0, 1]);
        push(&mut interlaced, b"IHDR", &ihdr_interlaced);
        push(&mut interlaced, b"IDAT", &[0u8; 4]);
        push(&mut interlaced, b"IEND", &[]);
        assert_eq!(is_solid_black_png(&interlaced), None);
    }

    #[test]
    fn codable_wrapped_display_discovery_and_numeric_fallback_candidates() {
        // CoreDevice often wraps values in single-key codable dictionaries.
        let mut disp_id = plist::Dictionary::new();
        disp_id.insert("int".into(), plist::Value::Integer(2.into()));
        let mut width = plist::Dictionary::new();
        width.insert("int".into(), plist::Value::Integer(2007.into()));
        let mut height = plist::Dictionary::new();
        height.insert("int".into(), plist::Value::Integer(2853.into()));
        let mut active = plist::Dictionary::new();
        active.insert("bool".into(), plist::Value::Boolean(true));

        let mut inner = plist::Dictionary::new();
        inner.insert("DisplayID".into(), plist::Value::Dictionary(disp_id));
        inner.insert("CustomWidth".into(), plist::Value::Dictionary(width));
        inner.insert("CustomHeight".into(), plist::Value::Dictionary(height));
        inner.insert("active".into(), plist::Value::Dictionary(active));

        let parsed = parse_media_support_displays(&plist::Value::Dictionary(inner));
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].display_id, Some(2));
        assert_eq!(parsed[0].logical_points(3.0), Some((669.0, 951.0)));

        // When no displayUniqueID is advertised on a multi-display device, numeric IDs are
        // appended as fallback probes after None.
        let fallback_cands =
            screenshot_display_candidates(&parsed, None, 2, Some((951.0, 669.0)), 3.0, true);
        assert_eq!(fallback_cands[0], None);
        assert!(fallback_cands.contains(&Some("2".to_string())));
        assert!(fallback_cands.contains(&Some("0".to_string())));

        let stream_ids = candidate_stream_display_ids(&parsed);
        assert_eq!(stream_ids[0], 2);
        assert!(stream_ids.contains(&DEFAULT_DISPLAY_ID));
        assert!(stream_ids.contains(&0));
    }

    #[test]
    fn digitizer_px_transform_and_single_display_portrait_backwards_compat() {
        // Single-display portrait point_to_hid matches legacy (x / w * 65535).round() exactly.
        let samples: [(f64, f64); 5] = [
            (0.0, 0.0),
            (196.5, 426.0),
            (44.0, 120.0),
            (372.25, 799.75),
            (393.0, 852.0),
        ];
        for (x, y) in samples {
            let legacy = (
                (x / 393.0 * 65535.0).round().clamp(0.0, 65535.0) as u16,
                (y / 852.0 * 65535.0).round().clamp(0.0, 65535.0) as u16,
            );
            assert_eq!(
                point_to_hid(x, y, 393.0, 852.0, ScreenOrientation::Portrait),
                legacy
            );
        }

        // Unfolded inner display pixel transform across orientations (951x669 @ 3x = 2007x2853 native).
        let (px, py) = point_to_digitizer_px(
            0.0,
            0.0,
            951.0,
            669.0,
            3.0,
            ScreenOrientation::LandscapeLeft,
        );
        assert!((px - 2007.0).abs() < 1e-6);
        assert!(py.abs() < 1e-6);

        let (px, py) = point_to_digitizer_px(
            951.0,
            669.0,
            951.0,
            669.0,
            3.0,
            ScreenOrientation::LandscapeRight,
        );
        assert!((px - 2007.0).abs() < 1e-6);
        assert!(py.abs() < 1e-6);

        let (px, py) =
            point_to_digitizer_px(200.0, 515.0, 669.0, 951.0, 3.0, ScreenOrientation::Portrait);
        assert!((px - 600.0).abs() < 1e-6);
        assert!((py - 1545.0).abs() < 1e-6);

        // Bounds matcher distinguishes folded outer (466x678) from unfolded inner (951x669).
        assert!(bounds_match_display((461.0, 678.0), (466.0, 678.0)));
        assert!(bounds_match_display((951.0, 669.0), (669.0, 951.0)));
        assert!(!bounds_match_display((951.0, 669.0), (466.0, 678.0)));
        assert!(is_foldable_model("iPhone19,4"));
        assert!(!is_foldable_model("iPhone16,2"));
    }

    #[test]
    fn axstate_render_reconciles_unfolded_duo_bounds_end_to_end() {
        use crate::axstate::{AxElem, AxV, render, state_json};
        use std::collections::BTreeMap;

        let mut root_attrs = BTreeMap::new();
        root_attrs.insert("3".into(), AxV::S("Settings".into()));
        root_attrs.insert("48".into(), AxV::S("{{0, 0}, {669, 951}}".into()));
        root_attrs.insert("9".into(), AxV::L(vec![AxV::E(2, 100), AxV::E(3, 100)]));

        let mut battery_attrs = BTreeMap::new();
        battery_attrs.insert("3".into(), AxV::S("Battery".into()));
        battery_attrs.insert("48".into(), AxV::S("{{20, 489}, {360, 52}}".into()));
        battery_attrs.insert("78".into(), AxV::S("Button".into()));

        let mut right_attrs = BTreeMap::new();
        right_attrs.insert("3".into(), AxV::S("Battery Health".into()));
        right_attrs.insert("48".into(), AxV::S("{{420, 326}, {447, 52}}".into()));
        right_attrs.insert("78".into(), AxV::S("Button".into()));

        let els = vec![
            AxElem {
                oid: 1,
                pid: 100,
                attrs: root_attrs,
            },
            AxElem {
                oid: 2,
                pid: 100,
                attrs: battery_attrs,
            },
            AxElem {
                oid: 3,
                pid: 100,
                attrs: right_attrs,
            },
        ];

        let rendered = render(&els);
        assert_eq!(rendered.screen, (669.0, 951.0));
        let reconciled = reconcile_ax_layout(
            rendered.screen,
            &rendered.frames,
            None,
            None,
            ScreenOrientation::Portrait,
            true,
        );
        assert_eq!(reconciled.screen, (951.0, 669.0));
        assert_eq!(reconciled.orientation, ScreenOrientation::Portrait);
        let mut rendered_unfolded = rendered;
        rendered_unfolded.screen = reconciled.screen;
        let payload = state_json(
            &rendered_unfolded,
            "com.apple.Preferences",
            serde_json::json!({}),
        );
        assert_eq!(payload["device_context"]["screen_bounds"]["width"], 951);
        assert_eq!(payload["device_context"]["screen_bounds"]["height"], 669);

        // Standard 393x852 portrait iPhone with horizontal carousel child (340, 200, 300, 120)
        // and no low-screen element must stay 393x852 through axstate::render + reconcile.
        let mut phone_root = BTreeMap::new();
        phone_root.insert("3".into(), AxV::S("Photos".into()));
        phone_root.insert("48".into(), AxV::S("{{0, 0}, {393, 852}}".into()));
        phone_root.insert("9".into(), AxV::L(vec![AxV::E(2, 200)]));

        let mut carousel_child = BTreeMap::new();
        carousel_child.insert("3".into(), AxV::S("Carousel Card".into()));
        carousel_child.insert("48".into(), AxV::S("{{340, 200}, {300, 120}}".into()));
        carousel_child.insert("78".into(), AxV::S("Button".into()));

        let phone_rendered = render(&[
            AxElem {
                oid: 1,
                pid: 200,
                attrs: phone_root,
            },
            AxElem {
                oid: 2,
                pid: 200,
                attrs: carousel_child,
            },
        ]);
        assert_eq!(phone_rendered.screen, (393.0, 852.0));
        let phone_reconciled = reconcile_ax_layout(
            phone_rendered.screen,
            &phone_rendered.frames,
            Some(ScreenOrientation::Portrait),
            None,
            ScreenOrientation::Portrait,
            false,
        );
        assert_eq!(phone_reconciled.screen, (393.0, 852.0));
    }

    #[test]
    fn stream_stats_video_rtp_datagrams_excludes_rtcp_packets() {
        let rtcp_only = crate::stream::StreamStatsSnapshot {
            video_rx_datagrams: 12,
            video_rtcp_packets: 12,
            video_units_emitted: 0,
            audio_rx_datagrams: 100,
        };
        assert_eq!(rtcp_only.video_rtp_datagrams(), 0);

        let mixed = crate::stream::StreamStatsSnapshot {
            video_rx_datagrams: 45,
            video_rtcp_packets: 5,
            video_units_emitted: 10,
            audio_rx_datagrams: 100,
        };
        assert_eq!(mixed.video_rtp_datagrams(), 40);
    }
}
