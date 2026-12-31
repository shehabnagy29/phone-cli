//! Natural touch motion planning and guarded flick-catch helpers.
//!
//! Provides zero-dependency deterministic-when-seeded planners for:
//! - Jittered taps with natural hold durations (`45..=110 ms`), strictly clamped inside a
//!   resolved element frame and screen bounds.
//! - Curved quadratic Bezier swipe paths with ease-in-out timing, subtle perpendicular arc,
//!   and micro-jitter, strictly clamped inside screen bounds.
//! - Natural chunked typing cadence with randomized inter-chunk delays (never logging text).
//! - Guarded flick-catch (`swipe_catch`) parameter normalization and host-side fallback planning.

use std::f64::consts::PI;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::interact::{Frame, Point};
use crate::uiautomator::ScreenSize;

/// Environment variable that enables natural touch motion by default (`1`/`true`/`yes`/`on`).
pub const HUMANIZE_ENV_VAR: &str = "PHONE_CLI_HUMANIZE";
/// Minimum natural tap hold duration in milliseconds.
pub const MIN_TAP_HOLD_MS: u32 = 45;
/// Maximum natural tap hold duration in milliseconds.
pub const MAX_TAP_HOLD_MS: u32 = 110;
/// Maximum UTF-16 length accepted by the Android Helper DEX for humanized `type`.
pub const MAX_DEX_HUMANIZED_TYPE_CHARS: usize = 750;
/// Default flick duration in milliseconds for `swipe_catch`.
pub const SWIPE_CATCH_DEFAULT_DURATION_MS: u32 = 300;
/// Maximum flick duration in milliseconds for `swipe_catch`.
pub const SWIPE_CATCH_MAX_DURATION_MS: u32 = 5_000;
/// Default delay in milliseconds between flick lift and catch touchdown.
pub const SWIPE_CATCH_DEFAULT_AFTER_MS: u32 = 150;
/// Maximum delay in milliseconds between flick lift and catch touchdown.
pub const SWIPE_CATCH_MAX_AFTER_MS: u32 = 300;
/// Minimum catch hold duration in milliseconds.
pub const SWIPE_CATCH_MIN_HOLD_MS: u32 = 100;
/// Default catch hold duration in milliseconds.
pub const SWIPE_CATCH_DEFAULT_HOLD_MS: u32 = 150;
/// Maximum catch hold duration in milliseconds.
pub const SWIPE_CATCH_MAX_HOLD_MS: u32 = 300;
/// Minimum swipe distance in pixels/points required for `swipe_catch`.
pub const SWIPE_CATCH_MIN_DISTANCE: f64 = 8.0;

static ENTROPY_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Parses a boolean environment variable value (`1`/`true`/`yes`/`on` vs `0`/`false`/`no`/`off`).
#[must_use]
pub fn parse_humanize_env_value(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Returns `true` when `PHONE_CLI_HUMANIZE` is set to a truthy value (`1`, `true`, `yes`, `on`).
#[must_use]
pub fn humanize_env_enabled() -> bool {
    std::env::var(HUMANIZE_ENV_VAR)
        .ok()
        .as_deref()
        .and_then(parse_humanize_env_value)
        .unwrap_or(false)
}

/// Resolves effective humanize mode from an explicit CLI flag and an optional env value.
#[must_use]
pub fn resolve_humanize_flag(flag: bool, env_value: Option<&str>) -> bool {
    if flag {
        return true;
    }
    env_value
        .and_then(parse_humanize_env_value)
        .unwrap_or(false)
}

/// Resolves effective humanize mode when callers may explicitly set `Some(true)` or `Some(false)`,
/// preserving explicit `Some(false)` even when `PHONE_CLI_HUMANIZE` is truthy.
#[must_use]
pub fn resolve_humanize_option(explicit: Option<bool>, env_value: Option<&str>) -> bool {
    match explicit {
        Some(value) => value,
        None => env_value
            .and_then(parse_humanize_env_value)
            .unwrap_or(false),
    }
}

/// Lightweight `SplitMix64` PRNG supporting deterministic seeds in tests and entropy seeding live.
#[derive(Debug, Clone)]
pub struct HumanizeRng {
    state: u64,
}

impl HumanizeRng {
    /// Creates a deterministic PRNG initialized from `seed`.
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Creates a PRNG seeded from current system time, process ID, and a monotonic counter.
    #[must_use]
    pub fn from_entropy() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0_u64, |d| {
                let raw = d.as_nanos();
                #[allow(clippy::cast_possible_truncation)]
                let lo = raw as u64;
                let hi = (raw >> 64) as u64;
                lo ^ hi.rotate_left(17)
            });
        let pid = u64::from(std::process::id());
        let seq = ENTROPY_COUNTER.fetch_add(1, Ordering::Relaxed);
        let seed = nanos
            ^ pid.wrapping_mul(0x9e37_79b9_7f4a_7c15)
            ^ seq.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        Self::new(seed)
    }

    /// Advances the generator and returns the next 64-bit unsigned integer.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Returns a uniform `f64` in `[0.0, 1.0)`.
    pub fn next_f64(&mut self) -> f64 {
        let bits = self.next_u64() >> 11;
        #[allow(clippy::cast_precision_loss)]
        let value = (bits as f64) * (1.0 / ((1_u64 << 53) as f64));
        value
    }

    /// Returns a uniform `u32` in the inclusive range `min..=max`.
    pub fn range_u32(&mut self, min: u32, max: u32) -> u32 {
        if max <= min {
            return min;
        }
        let span = u64::from(max - min) + 1;
        let offset = self.next_u64() % span;
        #[allow(clippy::cast_possible_truncation)]
        let value = min + (offset as u32);
        value
    }

    /// Returns a uniform `f64` in `[min, max]`.
    pub fn range_f64(&mut self, min: f64, max: f64) -> f64 {
        if max <= min {
            return min;
        }
        min + (max - min) * self.next_f64()
    }

    /// Returns a uniform `f64` in `[-1.0, 1.0]`.
    pub fn signed_unit(&mut self) -> f64 {
        self.next_f64() * 2.0 - 1.0
    }

    /// Returns a symmetric triangular sample in `[-1.0, 1.0]` peaked near `0.0`.
    pub fn triangular_unit(&mut self) -> f64 {
        0.5 * (self.signed_unit() + self.signed_unit())
    }
}

/// Planned natural tap target point and contact hold duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanizedTap {
    /// Jittered tap point clamped inside element and screen bounds.
    pub point: Point,
    /// Contact hold duration in milliseconds (`45..=110`).
    pub hold_ms: u32,
}

/// Execution outcome for a humanized tap dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HumanizedTapOutcome {
    /// Effective dispatched point.
    pub point: Point,
    /// Effective contact hold duration in milliseconds when known, or `None` when delegated to
    /// an on-device helper that chooses its own hold timing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_ms: Option<u32>,
    /// Whether the underlying driver applied a contact hold duration.
    pub hold_applied: bool,
}

/// Execution outcome for a humanized swipe dispatch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HumanizedSwipeOutcome {
    /// Effective swipe start point.
    pub start: Point,
    /// Effective swipe end point.
    pub end: Point,
    /// Effective swipe duration in milliseconds.
    pub duration_ms: u32,
    /// Number of planned trajectory waypoints.
    pub waypoints: usize,
    /// Whether intermediate curved waypoints were dispatched continuously by the driver.
    pub curved: bool,
    /// Present when the driver collapsed intermediate waypoints to a straight 2-point swipe.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limitation: Option<String>,
}

/// One sampled waypoint along a curved swipe trajectory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwipeWaypoint {
    /// Screen coordinate clamped inside screen bounds.
    pub point: Point,
    /// Elapsed gesture time in milliseconds from touchdown (`0..=duration_ms`).
    pub at_ms: u32,
}

/// Planned quadratic Bezier swipe trajectory with ease-in-out timing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanizedSwipePlan {
    /// Start point after endpoint micro-jitter and clamping.
    pub start: Point,
    /// End point after endpoint micro-jitter and clamping.
    pub end: Point,
    /// Quadratic Bezier control point after perpendicular arc offset and clamping.
    pub control: Point,
    /// Planned total swipe duration in milliseconds.
    pub duration_ms: u32,
    /// Ordered waypoints from touchdown (`at_ms = 0`) to lift (`at_ms = duration_ms`).
    pub waypoints: Vec<SwipeWaypoint>,
}

/// One chunked typing step with a randomized inter-chunk delay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeStep {
    /// Text slice to send in this step.
    pub chunk: String,
    /// Delay to sleep before sending this chunk, in milliseconds.
    pub delay_before_ms: u32,
}

/// Normalized options for a guarded flick-catch (`swipe_catch`) gesture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwipeCatchOpts {
    /// Flick travel duration in milliseconds (`1..=5000`, default `300`).
    pub duration_ms: u32,
    /// Delay in milliseconds between flick lift and catch touch (`0..=300`, default `150`).
    pub catch_after_ms: u32,
    /// Catch hold duration in milliseconds (`100..=300`, default `150`).
    pub catch_hold_ms: u32,
    /// Pixels or points to step back along the swipe axis before catching (default `0`).
    pub catch_back_px: u32,
}

impl Default for SwipeCatchOpts {
    fn default() -> Self {
        Self {
            duration_ms: SWIPE_CATCH_DEFAULT_DURATION_MS,
            catch_after_ms: SWIPE_CATCH_DEFAULT_AFTER_MS,
            catch_hold_ms: SWIPE_CATCH_DEFAULT_HOLD_MS,
            catch_back_px: 0,
        }
    }
}

impl SwipeCatchOpts {
    /// Returns a normalized copy with every parameter clamped to the wire contract bounds.
    #[must_use]
    pub fn clamped(self) -> Self {
        let duration_ms = if self.duration_ms == 0 {
            SWIPE_CATCH_DEFAULT_DURATION_MS
        } else {
            self.duration_ms.clamp(1, SWIPE_CATCH_MAX_DURATION_MS)
        };
        Self {
            duration_ms,
            catch_after_ms: self.catch_after_ms.min(SWIPE_CATCH_MAX_AFTER_MS),
            catch_hold_ms: self
                .catch_hold_ms
                .clamp(SWIPE_CATCH_MIN_HOLD_MS, SWIPE_CATCH_MAX_HOLD_MS),
            catch_back_px: self.catch_back_px,
        }
    }
}

/// Host-side fallback plan for `swipe_catch` when an on-device catch primitive is unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostSwipeCatchPlan {
    /// Clamped flick start point.
    pub start: Point,
    /// Clamped flick end point.
    pub end: Point,
    /// Flick travel duration in milliseconds.
    pub duration_ms: u32,
    /// Delay before catch touchdown in milliseconds.
    pub catch_after_ms: u32,
    /// Catch hold duration in milliseconds.
    pub catch_hold_ms: u32,
    /// Clamped catch touchdown/hold point inside screen bounds.
    pub catch_point: Point,
}

/// Execution diagnostics returned by a `swipe_catch` dispatch across Android or iOS drivers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwipeCatchOutcome {
    /// Effective flick start point.
    pub start: Point,
    /// Effective flick end point.
    pub end: Point,
    /// Effective flick duration in milliseconds.
    pub duration_ms: u32,
    /// Catch delay in milliseconds.
    pub catch_after_ms: u32,
    /// Catch hold duration in milliseconds.
    pub catch_hold_ms: u32,
    /// Step-back distance in pixels or points.
    pub catch_back_px: u32,
    /// Measured flick lift time in milliseconds when reported by the device.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lift_ms: Option<u64>,
    /// Measured gap between flick lift and catch touch in milliseconds (`-1` when skipped).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catch_gap_ms: Option<i64>,
    /// Maximum injection schedule lateness in milliseconds when reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub late_ms: Option<u64>,
    /// Distance the catch point was nudged off an interactive control when reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catch_moved_px: Option<f64>,
    /// Non-empty reason when the catch touch was intentionally skipped (`None` when it ran).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<String>,
    /// Driver execution path (`"android-dex"`, `"ios-native-hold"`, `"wda-catch"`, `"host-fallback"`).
    pub mode: String,
}

impl SwipeCatchOutcome {
    /// Returns `true` when the catch touch was skipped due to a guard condition.
    #[must_use]
    pub const fn catch_skipped(&self) -> bool {
        self.skip_reason.is_some()
    }
}

/// Clamps an `(x, y)` point inside `screen` when positive dimensions are provided, or `>= 0`.
#[must_use]
pub fn clamp_point_to_screen(point: Point, screen: Option<ScreenSize>) -> Point {
    match screen.filter(|s| s.width > 0 && s.height > 0) {
        Some(size) => {
            let max_x = i32::try_from(size.width.saturating_sub(1)).unwrap_or(i32::MAX);
            let max_y = i32::try_from(size.height.saturating_sub(1)).unwrap_or(i32::MAX);
            Point {
                x: point.x.clamp(0, max_x),
                y: point.y.clamp(0, max_y),
            }
        }
        None => Point {
            x: point.x.max(0),
            y: point.y.max(0),
        },
    }
}

fn clamp_f64_to_i32(value: f64, min: i32, max: i32) -> i32 {
    if max <= min {
        return min;
    }
    let rounded = value.round();
    let clamped = rounded.clamp(f64::from(min), f64::from(max));
    #[allow(clippy::cast_possible_truncation)]
    let out = clamped as i32;
    out.clamp(min, max)
}

fn screen_bounds_i32(screen: Option<ScreenSize>) -> (i32, i32, i32, i32) {
    match screen.filter(|s| s.width > 0 && s.height > 0) {
        Some(size) => (
            0,
            i32::try_from(size.width.saturating_sub(1)).unwrap_or(i32::MAX),
            0,
            i32::try_from(size.height.saturating_sub(1)).unwrap_or(i32::MAX),
        ),
        None => (0, i32::MAX, 0, i32::MAX),
    }
}

/// Plans a natural tap with bounded coordinate jitter and a `45..=110 ms` hold duration.
///
/// When `frame` is `Some([x, y, w, h])` with positive dimensions, the jittered point is
/// strictly clamped inside both the element frame and `screen` (if provided) so jitter
/// never misses the resolved control. When `frame` is `None`, small clamped jitter is
/// applied around `base` within `screen`.
#[must_use]
pub fn plan_humanized_tap(
    base: Point,
    frame: Option<Frame>,
    screen: Option<ScreenSize>,
    rng: &mut HumanizeRng,
) -> HumanizedTap {
    let hold_ms = rng.range_u32(MIN_TAP_HOLD_MS, MAX_TAP_HOLD_MS);
    let (s_min_x, s_max_x, s_min_y, s_max_y) = screen_bounds_i32(screen);

    if let Some([fx, fy, fw, fh]) = frame {
        if fw > 0 && fh > 0 {
            let f_min_x = fx.max(s_min_x);
            let f_max_x = fx.saturating_add(fw).saturating_sub(1).min(s_max_x);
            let f_min_y = fy.max(s_min_y);
            let f_max_y = fy.saturating_add(fh).saturating_sub(1).min(s_max_y);

            if f_min_x <= f_max_x && f_min_y <= f_max_y {
                let span_x = f_max_x - f_min_x;
                let span_y = f_max_y - f_min_y;
                let inset_x = (span_x / 5).min(6);
                let inset_y = (span_y / 5).min(6);
                let inner_min_x = f_min_x + inset_x;
                let inner_max_x = f_max_x - inset_x;
                let inner_min_y = f_min_y + inset_y;
                let inner_max_y = f_max_y - inset_y;

                let anchor_x = base.x.clamp(inner_min_x, inner_max_x);
                let anchor_y = base.y.clamp(inner_min_y, inner_max_y);
                let radius_x = f64::from(((inner_max_x - inner_min_x) / 2).min(6));
                let radius_y = f64::from(((inner_max_y - inner_min_y) / 2).min(6));

                let jx = f64::from(anchor_x) + rng.triangular_unit() * radius_x;
                let jy = f64::from(anchor_y) + rng.triangular_unit() * radius_y;
                return HumanizedTap {
                    point: Point {
                        x: clamp_f64_to_i32(jx, f_min_x, f_max_x),
                        y: clamp_f64_to_i32(jy, f_min_y, f_max_y),
                    },
                    hold_ms,
                };
            }
        }
    }

    let clamped_base = clamp_point_to_screen(base, screen);
    let jx = f64::from(clamped_base.x) + rng.triangular_unit() * 3.0;
    let jy = f64::from(clamped_base.y) + rng.triangular_unit() * 3.0;
    HumanizedTap {
        point: Point {
            x: clamp_f64_to_i32(jx, s_min_x, s_max_x),
            y: clamp_f64_to_i32(jy, s_min_y, s_max_y),
        },
        hold_ms,
    }
}

/// Cosine ease-in-out curve mapping `[0.0, 1.0]` smoothly to `[0.0, 1.0]`.
#[must_use]
pub fn ease_in_out_cosine(u: f64) -> f64 {
    let clamped = u.clamp(0.0, 1.0);
    0.5 - 0.5 * (PI * clamped).cos()
}

/// Plans a curved quadratic Bezier swipe with ease-in-out pacing, subtle perpendicular arc,
/// and intermediate micro-jitter, strictly clamped inside `screen` bounds.
#[must_use]
pub fn plan_humanized_swipe(
    start: Point,
    end: Point,
    duration_ms: u32,
    screen: Option<ScreenSize>,
    rng: &mut HumanizeRng,
) -> HumanizedSwipePlan {
    let (min_x, max_x, min_y, max_y) = screen_bounds_i32(screen);
    let base_start = clamp_point_to_screen(start, screen);
    let base_end = clamp_point_to_screen(end, screen);
    let raw_dist = f64::from(base_end.x - base_start.x).hypot(f64::from(base_end.y - base_start.y));

    let end_jitter_radius = if raw_dist >= 16.0 { 2.0 } else { 0.0 };
    let p0 = Point {
        x: clamp_f64_to_i32(
            f64::from(base_start.x) + rng.triangular_unit() * end_jitter_radius,
            min_x,
            max_x,
        ),
        y: clamp_f64_to_i32(
            f64::from(base_start.y) + rng.triangular_unit() * end_jitter_radius,
            min_y,
            max_y,
        ),
    };
    let p1 = Point {
        x: clamp_f64_to_i32(
            f64::from(base_end.x) + rng.triangular_unit() * end_jitter_radius,
            min_x,
            max_x,
        ),
        y: clamp_f64_to_i32(
            f64::from(base_end.y) + rng.triangular_unit() * end_jitter_radius,
            min_y,
            max_y,
        ),
    };

    let dx = f64::from(p1.x - p0.x);
    let dy = f64::from(p1.y - p0.y);
    let dist = dx.hypot(dy);

    let center_x = (f64::from(p0.x) + f64::from(p1.x)) * 0.5;
    let center_y = (f64::from(p0.y) + f64::from(p1.y)) * 0.5;

    let control = if dist >= 4.0 {
        let perp_x = -dy / dist;
        let perp_y = dx / dist;
        let sign = if rng.next_u64() & 1 == 0 { 1.0 } else { -1.0 };
        let arc_mag = (dist * rng.range_f64(0.04, 0.12)).min(48.0);
        Point {
            x: clamp_f64_to_i32(center_x + perp_x * sign * arc_mag, min_x, max_x),
            y: clamp_f64_to_i32(center_y + perp_y * sign * arc_mag, min_y, max_y),
        }
    } else {
        Point {
            x: clamp_f64_to_i32(center_x, min_x, max_x),
            y: clamp_f64_to_i32(center_y, min_y, max_y),
        }
    };

    let base_dur = f64::from(duration_ms.max(1));
    let jittered_dur = (base_dur * rng.range_f64(0.90, 1.12))
        .round()
        .clamp(20.0, 60_000.0);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let planned_duration = jittered_dur as u32;

    let step_count: usize = if dist >= 300.0 {
        8
    } else if dist >= 100.0 {
        6
    } else {
        5
    };
    let mut waypoints = Vec::with_capacity(step_count + 1);
    for i in 0..=step_count {
        #[allow(clippy::cast_precision_loss)]
        let u = (i as f64) / (step_count as f64);
        let t = ease_in_out_cosine(u);
        let inv = 1.0 - t;
        let mut bx = inv * inv * f64::from(p0.x)
            + 2.0 * inv * t * f64::from(control.x)
            + t * t * f64::from(p1.x);
        let mut by = inv * inv * f64::from(p0.y)
            + 2.0 * inv * t * f64::from(control.y)
            + t * t * f64::from(p1.y);

        let pt = if i == 0 {
            p0
        } else if i == step_count {
            p1
        } else {
            if dist >= 12.0 {
                bx += rng.triangular_unit() * 1.5;
                by += rng.triangular_unit() * 1.5;
            }
            Point {
                x: clamp_f64_to_i32(bx, min_x, max_x),
                y: clamp_f64_to_i32(by, min_y, max_y),
            }
        };
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let at_ms = (f64::from(planned_duration) * u).round() as u32;
        waypoints.push(SwipeWaypoint { point: pt, at_ms });
    }

    HumanizedSwipePlan {
        start: p0,
        end: p1,
        control,
        duration_ms: planned_duration,
        waypoints,
    }
}

/// Plans natural chunked typing steps with randomized inter-chunk delays.
///
/// Preserves every Unicode scalar value in `text` without splitting UTF-8 code points.
/// Callers must never log the returned chunks when typing sensitive fields.
#[must_use]
pub fn plan_humanized_type(text: &str, rng: &mut HumanizeRng) -> Vec<TypeStep> {
    if text.is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = text.chars().collect();
    let max_chunk: u32 = if chars.len() > 200 {
        16
    } else if chars.len() > 48 {
        6
    } else {
        3
    };
    let mut steps = Vec::new();
    let mut idx = 0usize;
    let mut prev_ended_pause = false;

    while idx < chars.len() {
        let remaining = chars.len() - idx;
        let ch = chars[idx];
        let take = if ch == '\n' || ch == '\r' {
            1
        } else {
            let desired = (rng.range_u32(1, max_chunk) as usize).min(remaining);
            let mut count = 0usize;
            while count < desired {
                let c = chars[idx + count];
                if count > 0 && (c == '\n' || c == '\r') {
                    break;
                }
                count += 1;
                if matches!(c, ' ' | '.' | ',' | '!' | '?' | ';' | ':') {
                    break;
                }
            }
            count.max(1)
        };

        let chunk: String = chars[idx..idx + take].iter().collect();
        let delay_before_ms = if steps.is_empty() {
            0
        } else if prev_ended_pause {
            rng.range_u32(75, 165)
        } else {
            rng.range_u32(28, 92)
        };
        prev_ended_pause = chunk
            .chars()
            .last()
            .is_some_and(|c| matches!(c, ' ' | '.' | ',' | '!' | '?' | ';' | ':' | '\n'));
        steps.push(TypeStep {
            chunk,
            delay_before_ms,
        });
        idx += take;
    }

    steps
}

/// Plans a host-side flick + catch stop gesture clamped strictly inside `screen` bounds.
///
/// # Errors
///
/// Returns an error if the clamped start and end points are closer than
/// [`SWIPE_CATCH_MIN_DISTANCE`].
pub fn plan_host_swipe_catch(
    start: Point,
    end: Point,
    opts: SwipeCatchOpts,
    screen: Option<ScreenSize>,
) -> Result<HostSwipeCatchPlan, String> {
    let norm = opts.clamped();
    let clamped_start = clamp_point_to_screen(start, screen);
    let clamped_end = clamp_point_to_screen(end, screen);
    let dx = f64::from(clamped_end.x - clamped_start.x);
    let dy = f64::from(clamped_end.y - clamped_start.y);
    let len = dx.hypot(dy);
    if len < SWIPE_CATCH_MIN_DISTANCE {
        return Err(format!(
            "swipe-catch start and end clamp to points under {SWIPE_CATCH_MIN_DISTANCE:.0} px apart; nothing injected"
        ));
    }

    let nx = dx / len;
    let ny = dy / len;
    let back = f64::from(norm.catch_back_px).min(len);
    let (min_x, max_x, min_y, max_y) = screen_bounds_i32(screen);
    let catch_point = Point {
        x: clamp_f64_to_i32(f64::from(clamped_end.x) - nx * back, min_x, max_x),
        y: clamp_f64_to_i32(f64::from(clamped_end.y) - ny * back, min_y, max_y),
    };

    Ok(HostSwipeCatchPlan {
        start: clamped_start,
        end: clamped_end,
        duration_ms: norm.duration_ms,
        catch_after_ms: norm.catch_after_ms,
        catch_hold_ms: norm.catch_hold_ms,
        catch_point,
    })
}

fn write_motionevent_sleep(script: &mut String, delta_ms: u32, trailing_sep: bool) {
    use std::fmt::Write as _;
    let clamped = delta_ms.min(60_000);
    if clamped == 0 {
        return;
    }
    let secs = clamped / 1_000;
    let millis = clamped % 1_000;
    let _ = write!(script, "sleep {secs}.{millis:03} 2>/dev/null || true");
    if trailing_sep {
        script.push_str("; ");
    }
}

/// Builds a single Android shell command dispatching a continuous touch along `waypoints`
/// via `input motionevent DOWN / MOVE* / UP`, honoring inter-waypoint `at_ms` delays via
/// numeric-only `sleep S.MMM` intervals.
///
/// Exits with code `42` without sending `UP` when `input motionevent DOWN` itself fails
/// (for example on older Android releases without `input motionevent`), so callers can fall
/// back cleanly to `input swipe`. Once `DOWN` succeeds, `UP` is always dispatched.
#[must_use]
pub fn build_android_motionevent_script(waypoints: &[SwipeWaypoint]) -> Option<String> {
    if waypoints.len() < 2 {
        return None;
    }
    let first = waypoints.first()?;
    let last = waypoints.last()?;
    let mut prev_at_ms = first.at_ms;
    let mut script = format!(
        "input motionevent DOWN {} {} || exit 42; rc=0",
        first.point.x.max(0),
        first.point.y.max(0)
    );
    for wp in &waypoints[1..waypoints.len() - 1] {
        use std::fmt::Write as _;
        let delta_ms = wp.at_ms.saturating_sub(prev_at_ms);
        prev_at_ms = prev_at_ms.max(wp.at_ms);
        script.push_str("; if [ $rc -eq 0 ]; then ");
        write_motionevent_sleep(&mut script, delta_ms, true);
        let _ = write!(
            script,
            "input motionevent MOVE {} {} || rc=$?; fi",
            wp.point.x.max(0),
            wp.point.y.max(0)
        );
    }
    let last_delta_ms = last.at_ms.saturating_sub(prev_at_ms);
    if last_delta_ms > 0 {
        script.push_str("; if [ $rc -eq 0 ]; then ");
        write_motionevent_sleep(&mut script, last_delta_ms, false);
        script.push_str("; fi");
    }
    {
        use std::fmt::Write as _;
        let _ = write!(
            script,
            "; input motionevent UP {} {} || rc=$?; exit $rc",
            last.point.x.max(0),
            last.point.y.max(0)
        );
    }
    Some(script)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bezier_swipe_is_deterministic_curved_and_clamped_in_screen() {
        let screen = ScreenSize::new(390, 844);
        let mut rng_a = HumanizeRng::new(42);
        let mut rng_b = HumanizeRng::new(42);
        let plan_a = plan_humanized_swipe(
            Point { x: 195, y: 720 },
            Point { x: 195, y: 140 },
            320,
            Some(screen),
            &mut rng_a,
        );
        let plan_b = plan_humanized_swipe(
            Point { x: 195, y: 720 },
            Point { x: 195, y: 140 },
            320,
            Some(screen),
            &mut rng_b,
        );
        assert_eq!(plan_a, plan_b);
        assert!(plan_a.waypoints.len() >= 6);
        assert_eq!(plan_a.waypoints.first().map(|w| w.at_ms), Some(0));
        assert_eq!(
            plan_a.waypoints.last().map(|w| w.at_ms),
            Some(plan_a.duration_ms)
        );
        assert!(
            plan_a.control.x != 195,
            "vertical swipe should have a perpendicular arc"
        );
        let max_x = i32::try_from(screen.width).expect("width fits i32");
        let max_y = i32::try_from(screen.height).expect("height fits i32");
        let mut prev_t = 0;
        for wp in &plan_a.waypoints {
            assert!(wp.point.x >= 0 && wp.point.x < max_x);
            assert!(wp.point.y >= 0 && wp.point.y < max_y);
            assert!(wp.at_ms >= prev_t);
            prev_t = wp.at_ms;
        }
    }

    #[test]
    fn bezier_swipe_near_screen_edge_stays_strictly_clamped() {
        let screen = ScreenSize::new(390, 844);
        let max_x = i32::try_from(screen.width).expect("width fits i32");
        let max_y = i32::try_from(screen.height).expect("height fits i32");
        for seed in 0..50 {
            let mut rng = HumanizeRng::new(seed);
            let plan = plan_humanized_swipe(
                Point { x: 0, y: 843 },
                Point { x: 2, y: 0 },
                250,
                Some(screen),
                &mut rng,
            );
            assert!(plan.control.x >= 0 && plan.control.x < max_x);
            assert!(plan.control.y >= 0 && plan.control.y < max_y);
            for wp in &plan.waypoints {
                assert!(wp.point.x >= 0 && wp.point.x < max_x);
                assert!(wp.point.y >= 0 && wp.point.y < max_y);
            }
        }
    }

    #[test]
    fn tap_jitter_stays_inside_element_frame_and_hold_range() {
        let screen = ScreenSize::new(1080, 2400);
        let frame: Frame = [100, 200, 24, 18];
        let base = Point { x: 112, y: 209 };
        let mut seen_points = std::collections::HashSet::new();
        for seed in 0..100 {
            let mut rng = HumanizeRng::new(seed);
            let tap = plan_humanized_tap(base, Some(frame), Some(screen), &mut rng);
            assert!(
                (MIN_TAP_HOLD_MS..=MAX_TAP_HOLD_MS).contains(&tap.hold_ms),
                "hold_ms {} out of range",
                tap.hold_ms
            );
            assert!(
                (100..=123).contains(&tap.point.x),
                "x {} escaped frame",
                tap.point.x
            );
            assert!(
                (200..=217).contains(&tap.point.y),
                "y {} escaped frame",
                tap.point.y
            );
            seen_points.insert(tap.point);
        }
        assert!(seen_points.len() > 1, "expected jitter variance");
    }

    #[test]
    fn tap_jitter_handles_one_pixel_frame_and_raw_edge_coords() {
        let screen = ScreenSize::new(390, 844);
        let mut rng = HumanizeRng::new(7);
        let tiny = plan_humanized_tap(
            Point { x: 50, y: 60 },
            Some([50, 60, 1, 1]),
            Some(screen),
            &mut rng,
        );
        assert_eq!(tiny.point, Point { x: 50, y: 60 });
        assert!((MIN_TAP_HOLD_MS..=MAX_TAP_HOLD_MS).contains(&tiny.hold_ms));

        let max_x = i32::try_from(screen.width).expect("width fits i32");
        let max_y = i32::try_from(screen.height).expect("height fits i32");
        for seed in 0..40 {
            let mut r = HumanizeRng::new(seed);
            let raw = plan_humanized_tap(Point { x: 0, y: 843 }, None, Some(screen), &mut r);
            assert!(raw.point.x >= 0 && raw.point.x < max_x);
            assert!(raw.point.y >= 0 && raw.point.y < max_y);
        }
    }

    #[test]
    fn humanized_type_preserves_exact_unicode_and_paces_chunks() {
        let input = "Hello, world!\nCafe \u{00e9} \u{1f600}";
        let mut rng = HumanizeRng::new(99);
        let steps = plan_humanized_type(input, &mut rng);
        assert!(steps.len() >= 2);
        assert_eq!(steps[0].delay_before_ms, 0);
        for step in &steps[1..] {
            assert!(step.delay_before_ms > 0);
        }
        let rejoined: String = steps.iter().map(|s| s.chunk.as_str()).collect();
        assert_eq!(rejoined, input);
    }

    #[test]
    fn swipe_catch_opts_clamping_and_host_plan() {
        let clamped = SwipeCatchOpts {
            duration_ms: 0,
            catch_after_ms: 999,
            catch_hold_ms: 20,
            catch_back_px: 40,
        }
        .clamped();
        assert_eq!(clamped.duration_ms, SWIPE_CATCH_DEFAULT_DURATION_MS);
        assert_eq!(clamped.catch_after_ms, SWIPE_CATCH_MAX_AFTER_MS);
        assert_eq!(clamped.catch_hold_ms, SWIPE_CATCH_MIN_HOLD_MS);
        assert_eq!(clamped.catch_back_px, 40);

        let screen = ScreenSize::new(1080, 2400);
        let plan = plan_host_swipe_catch(
            Point { x: 540, y: 1800 },
            Point { x: 540, y: 600 },
            clamped,
            Some(screen),
        )
        .expect("valid host swipe catch plan");
        assert_eq!(plan.catch_point, Point { x: 540, y: 640 });
        assert!(plan_host_swipe_catch(
            Point { x: 100, y: 100 },
            Point { x: 102, y: 102 },
            SwipeCatchOpts::default(),
            Some(screen),
        )
        .is_err());
    }

    #[test]
    fn env_parsing_handles_truthy_and_falsy_values() {
        assert_eq!(parse_humanize_env_value("1"), Some(true));
        assert_eq!(parse_humanize_env_value("true"), Some(true));
        assert_eq!(parse_humanize_env_value("YES"), Some(true));
        assert_eq!(parse_humanize_env_value("on"), Some(true));
        assert_eq!(parse_humanize_env_value("0"), Some(false));
        assert_eq!(parse_humanize_env_value("false"), Some(false));
        assert_eq!(parse_humanize_env_value("off"), Some(false));
        assert_eq!(parse_humanize_env_value(""), None);
        assert!(resolve_humanize_flag(true, Some("0")));
        assert!(resolve_humanize_flag(false, Some("1")));
        assert!(!resolve_humanize_flag(false, Some("0")));
        assert!(!resolve_humanize_flag(false, None));

        assert!(!resolve_humanize_option(Some(false), Some("1")));
        assert!(resolve_humanize_option(Some(true), Some("0")));
        assert!(resolve_humanize_option(None, Some("1")));
        assert!(!resolve_humanize_option(None, Some("0")));
        assert!(!resolve_humanize_option(None, None));
    }

    #[test]
    fn motionevent_script_contains_down_moves_and_up_with_waypoint_timing() {
        let mut rng = HumanizeRng::new(11);
        let plan = plan_humanized_swipe(
            Point { x: 200, y: 1500 },
            Point { x: 200, y: 400 },
            300,
            Some(ScreenSize::new(1080, 2400)),
            &mut rng,
        );
        let script = build_android_motionevent_script(&plan.waypoints).expect("script");
        assert!(script.starts_with("input motionevent DOWN "));
        assert!(script.contains("input motionevent MOVE "));
        assert!(script.contains("input motionevent UP "));
        assert!(script.contains("sleep 0."));
        assert!(script.contains("exit 42"));

        let timed = build_android_motionevent_script(&[
            SwipeWaypoint {
                point: Point { x: 10, y: 20 },
                at_ms: 0,
            },
            SwipeWaypoint {
                point: Point { x: 15, y: 40 },
                at_ms: 45,
            },
            SwipeWaypoint {
                point: Point { x: 20, y: 60 },
                at_ms: 45,
            },
            SwipeWaypoint {
                point: Point { x: 25, y: 80 },
                at_ms: 1120,
            },
        ])
        .expect("timed script");
        assert!(timed.contains("sleep 0.045 2>/dev/null || true; input motionevent MOVE 15 40"));
        assert!(timed.contains("if [ $rc -eq 0 ]; then input motionevent MOVE 20 60"));
        assert!(timed.contains(
            "if [ $rc -eq 0 ]; then sleep 1.075 2>/dev/null || true; fi; input motionevent UP 25 80"
        ));
    }
}
