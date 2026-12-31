//! Canonical `app-map.json` v1 model, SHA-256 screen keys, route resolution, validation,
//! sanitization, rendering, and live screen recording (`phone map`).
//!
//! The JSON format is interoperable with `@lusor/local` (`app-map.ts`) and `browseapps.sh`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use lusor_drivers::interact::{InteractBackend, InteractElement, InteractEngine, SnapshotScreen};
use lusor_format::{is_js_whitespace, trim_js_whitespace, Platform};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::backend::{map_interact_error, resolve_app_target, with_local_engine};
use crate::cli::{GlobalOptions, MapAction, MapInput, MapShowFormat, OutputFormat};
use crate::cloud::with_cloud_engine;
use crate::output::{
    is_snapshot_element_interactive, parse_formatted_interactivity, CliError, CommandOutput,
    EXIT_RUNTIME,
};

/// Canonical `app-map.json` schema version.
pub const APP_MAP_SCHEMA_VERSION: u32 = 1;
/// Canonical stable-chrome layout fingerprint version prefix.
pub const CHROME_FINGERPRINT_VERSION: &str = "chrome:v1";
/// Canonical layout string for screens with no usable chrome tokens.
pub const EMPTY_CHROME_LAYOUT: &str = "chrome:v1|empty";
/// Maximum screens stored in a recorded `AppMap`.
pub const APP_MAP_SCREENS_MAX: usize = 300;
/// Maximum edges stored in a recorded `AppMap`.
pub const APP_MAP_EDGES_MAX: usize = 1000;
/// Maximum control labels stored per screen.
pub const APP_MAP_CONTROLS_MAX: usize = 40;
/// Maximum label characters before truncation (matches `@lusor/local` `APP_MAP_LABEL_CHARS`).
pub const APP_MAP_LABEL_CHARS: usize = 80;
/// Number of lowercase SHA-256 hex characters after the leading `k` in a screen key.
pub const APP_MAP_KEY_CHARS: usize = 32;
/// Maximum BFS route depth supported by [`resolve_map_route`].
pub const APP_MAP_ROUTE_DEPTH_MAX: usize = 8;
/// Maximum JSON map file size accepted when reading from disk (16 MiB).
pub const MAX_MAP_FILE_BYTES: u64 = 16 * 1024 * 1024;

const ROUTE_VERBS: &[&str] = &["tap", "step"];
const NAMED_KINDS: &[&str] = &["label", "text", "desc"];
const VALID_ACTION_KINDS: &[&str] = &["text", "desc", "res", "describe", "label", "point"];
const BACK_NAMES: &[&str] = &["navigate up", "back"];
const ALLOWED_MAP_KEYS: &[&str] = &[
    "schemaVersion",
    "app",
    "platform",
    "sanitized",
    "session_id",
    "screens",
    "edges",
];
const ALLOWED_SCREEN_KEYS: &[&str] = &["key", "app", "title", "layout", "controls"];
const ALLOWED_EDGE_KEYS: &[&str] = &["from", "app", "action", "to", "count"];
const ALLOWED_ACTION_KEYS: &[&str] = &["verb", "kind", "value"];

static ATOMIC_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

const fn default_schema_version() -> u32 {
    APP_MAP_SCHEMA_VERSION
}

const fn default_edge_count() -> u64 {
    1
}

/// Canonical `app-map.json` v1 payload interoperable with `@lusor/local` and `browseapps.sh`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppMap {
    /// Schema version (defaults to `1` when omitted on read).
    #[serde(rename = "schemaVersion", default = "default_schema_version")]
    pub schema_version: u32,
    /// Optional primary Android package name or iOS bundle identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    /// Target mobile platform (`"android"` or `"ios"`).
    #[serde(default)]
    pub platform: String,
    /// Whether this map has been scrubbed by `phone map sanitize`.
    #[serde(default)]
    pub sanitized: bool,
    /// Optional recording session identifier (accepted from `@lusor/local`, stripped on sanitize).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Unique visited screens.
    #[serde(default)]
    pub screens: Vec<AppMapScreen>,
    /// Directed transitions observed between screens.
    #[serde(default)]
    pub edges: Vec<AppMapEdge>,
}

/// One screen node inside an [`AppMap`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppMapScreen {
    /// Deterministic key (`k` + first 32 lowercase hex chars of SHA-256 of `[app, title, layout]`).
    pub key: String,
    /// Android package name or iOS bundle identifier owning this screen.
    #[serde(default)]
    pub app: String,
    /// Human-readable screen title or heading.
    #[serde(default)]
    pub title: String,
    /// Structural layout fingerprint of the screen.
    #[serde(default)]
    pub layout: String,
    /// Deduplicated interactive control labels visible on this screen.
    #[serde(default)]
    pub controls: Vec<String>,
}

/// Action recorded on an [`AppMapEdge`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppMapAction {
    /// Action verb (`tap`, `step`, `type`, `swipe`, `key`, `back`, `open_app`, ...).
    pub verb: String,
    /// Selector kind (`label`, `text`, `desc`, `res`, `describe`, or `point`).
    pub kind: String,
    /// Semantic label, identifier, or target value.
    #[serde(default)]
    pub value: String,
}

/// One directed transition from `from` to `to` through `action`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppMapEdge {
    /// Source screen key.
    pub from: String,
    /// App identifier in which the action executed.
    #[serde(default)]
    pub app: String,
    /// Action taken to leave `from`.
    pub action: AppMapAction,
    /// Destination screen key.
    pub to: String,
    /// Number of observed traversals of this edge.
    #[serde(default = "default_edge_count")]
    pub count: u64,
}

/// Query passed to [`resolve_map_route`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppMapRouteQuery {
    /// Target step label to end the route on.
    pub target: String,
    /// App package or bundle identifier to scope routing to.
    pub app: String,
    /// Optional starting screen title.
    pub from_title: Option<String>,
    /// Optional extra app names treated as back/title controls.
    pub app_names: Vec<String>,
    /// Optional maximum step depth (clamped to `1..=8`).
    pub max_depth: Option<usize>,
}

/// One validation issue reported by [`validate_app_map`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ValidationIssue {
    /// Stable machine-readable error code.
    pub code: String,
    /// JSON path identifying the offending field.
    pub path: String,
    /// Safe human-readable diagnostic message (never echoes raw secrets or PII).
    pub message: String,
}

/// Result returned by [`validate_app_map`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ValidationReport {
    /// Whether all validation checks passed.
    pub valid: bool,
    /// Whether `--strict` rules were enforced.
    pub strict: bool,
    /// Total screen count in the map.
    pub screen_count: usize,
    /// Total edge count in the map.
    pub edge_count: usize,
    /// Collected validation errors (empty when `valid == true`).
    pub errors: Vec<ValidationIssue>,
}

/// Summary statistics returned by [`sanitize_app_map`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SanitizeStats {
    /// Whether `session_id` was present and stripped.
    pub stripped_session_id: bool,
    /// Number of PII or secret replacements performed across fields.
    pub redactions: usize,
    /// Number of raw `point` edges removed.
    pub dropped_point_edges: usize,
    /// Number of duplicate screens merged after redaction and key recomputation.
    pub merged_screens: usize,
    /// Number of duplicate or self-loop edges collapsed after key remapping.
    pub collapsed_edges: usize,
}

const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// Computes the FIPS 180-4 SHA-256 digest of `data` in pure safe Rust.
#[must_use]
pub fn sha256_digest(data: &[u8]) -> [u8; 32] {
    let mut state: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.chunks_exact(64) {
        compress_sha256_block(&mut state, block);
    }

    let mut out = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[allow(clippy::many_single_char_names)]
fn compress_sha256_block(state: &mut [u32; 8], block: &[u8]) {
    let mut schedule = [0u32; 64];
    for (i, word) in block.chunks_exact(4).enumerate() {
        schedule[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
    }
    for i in 16..64 {
        let s0 = schedule[i - 15].rotate_right(7)
            ^ schedule[i - 15].rotate_right(18)
            ^ (schedule[i - 15] >> 3);
        let s1 = schedule[i - 2].rotate_right(17)
            ^ schedule[i - 2].rotate_right(19)
            ^ (schedule[i - 2] >> 10);
        schedule[i] = schedule[i - 16]
            .wrapping_add(s0)
            .wrapping_add(schedule[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(schedule[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

/// Computes the canonical screen key (`k` + 32 lowercase SHA-256 hex chars of `[app, title, layout]`).
///
/// Byte-for-byte compatible with `appMapKey` in `public/packages/local/src/app-map.ts`.
#[must_use]
pub fn app_map_key(app: &str, title: &str, layout: &str) -> String {
    let encoded = serde_json::to_string(&[app, title, layout]).unwrap_or_default();
    let digest = sha256_digest(encoded.as_bytes());
    let mut key = String::with_capacity(1 + APP_MAP_KEY_CHARS);
    key.push('k');
    for byte in &digest[..APP_MAP_KEY_CHARS / 2] {
        let _ = write!(key, "{byte:02x}");
    }
    key
}

/// Truncates a control label to `APP_MAP_LABEL_CHARS - 1` characters with a trailing ellipsis.
#[must_use]
pub fn app_map_label(text: &str) -> String {
    let trimmed = trim_js_whitespace(text);
    let max_chars = APP_MAP_LABEL_CHARS - 1;
    let mut chars = trimmed.chars();
    let mut out = String::with_capacity(trimmed.len().min(APP_MAP_LABEL_CHARS));
    for _ in 0..max_chars {
        let Some(ch) = chars.next() else {
            return out;
        };
        out.push(ch);
    }
    if chars.next().is_some() {
        out.push('\u{2026}');
    }
    out
}

/// Normalizes a label or screen title for route matching (NFKC-compatible folds, collapsed
/// whitespace/hyphens/underscores, lowercase), matching `mapName` in `@lusor/local`.
#[must_use]
pub fn map_name(value: &str) -> String {
    let mut folded = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\u{FF01}'..='\u{FF5E}' => {
                if let Some(ascii) = char::from_u32(u32::from(ch) - 0xFEE0) {
                    folded.push(ascii);
                }
            }
            '\u{3000}' | '\u{00A0}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}' => {
                folded.push(' ');
            }
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2212}' => {
                folded.push('-');
            }
            '\u{FB00}' => folded.push_str("ff"),
            '\u{FB01}' => folded.push_str("fi"),
            '\u{FB02}' => folded.push_str("fl"),
            '\u{FB03}' => folded.push_str("ffi"),
            '\u{FB04}' => folded.push_str("ffl"),
            other => folded.push(other),
        }
    }

    let mut collapsed = String::with_capacity(folded.len());
    let mut in_sep = false;
    for ch in folded.chars() {
        if ch == '-' || ch == '_' || ch.is_whitespace() {
            if !in_sep && !collapsed.is_empty() {
                collapsed.push(' ');
                in_sep = true;
            }
        } else {
            in_sep = false;
            for lc in ch.to_lowercase() {
                collapsed.push(lc);
            }
        }
    }
    if collapsed.ends_with(' ') {
        collapsed.pop();
    }
    collapsed
}

#[derive(Clone)]
struct RouteStep {
    from: String,
    to: String,
    label: String,
    count: u64,
}

fn bfs_shortest_route(
    out: &BTreeMap<String, Vec<RouteStep>>,
    ends: &[RouteStep],
    sources: &[String],
    depth: usize,
) -> Option<Vec<String>> {
    let mut paths: HashMap<String, Vec<String>> = HashMap::with_capacity(sources.len());
    let mut queue: VecDeque<String> = VecDeque::with_capacity(sources.len());
    for src in sources {
        if !paths.contains_key(src) {
            paths.insert(src.clone(), Vec::new());
            queue.push_back(src.clone());
        }
    }
    while let Some(at) = queue.pop_front() {
        let Some(path) = paths.get(&at).cloned() else {
            continue;
        };
        if path.len() >= depth.saturating_sub(1) {
            continue;
        }
        if let Some(next_steps) = out.get(&at) {
            for step in next_steps {
                if paths.contains_key(&step.to) {
                    continue;
                }
                let mut next_path = Vec::with_capacity(path.len() + 1);
                next_path.extend(path.iter().cloned());
                next_path.push(step.label.clone());
                paths.insert(step.to.clone(), next_path);
                queue.push_back(step.to.clone());
            }
        }
    }

    let mut best: Option<Vec<String>> = None;
    for end in ends {
        if let Some(prefix) = paths.get(&end.from) {
            let candidate_len = prefix.len() + 1;
            if best.as_ref().is_none_or(|b| candidate_len < b.len()) {
                let mut full = Vec::with_capacity(candidate_len);
                full.extend(prefix.iter().cloned());
                full.push(end.label.clone());
                best = Some(full);
            }
        }
    }
    best
}

/// Finds the shortest sequence of named steps ending on `query.target` using BFS up to `max_depth <= 8`.
///
/// Faithfully ports `resolveMapRoute` from `public/packages/local/src/app-map.ts`:
/// - Considers only `tap` / `step` verbs with `label` / `text` / `desc` selector kinds.
/// - Skips back controls (`navigate up`, `back`, app names) and self-loops.
/// - Joins screens by `(app, title)` when titled, else by `key`.
/// - Breaks ties deterministically by `count` descending, then `label` ascending.
#[must_use]
pub fn resolve_map_route(map: &AppMap, query: &AppMapRouteQuery) -> Option<Vec<String>> {
    let target = map_name(&query.target);
    let app = query.app.trim().to_ascii_lowercase();
    if target.is_empty() || app.is_empty() {
        return None;
    }
    let depth = query
        .max_depth
        .unwrap_or(APP_MAP_ROUTE_DEPTH_MAX)
        .clamp(1, APP_MAP_ROUTE_DEPTH_MAX);

    let mut backs: HashSet<String> = BACK_NAMES.iter().map(|s| (*s).to_string()).collect();
    backs.insert(map_name(&app));
    if let Some(tail) = app.rsplit('.').next() {
        backs.insert(map_name(tail));
    }
    for name in &query.app_names {
        let folded = map_name(name);
        if !folded.is_empty() {
            backs.insert(folded);
        }
    }

    let mut node_of: HashMap<&str, String> = HashMap::new();
    for screen in &map.screens {
        if screen.app.trim().to_ascii_lowercase() != app {
            continue;
        }
        let title = map_name(&screen.title);
        let node = if title.is_empty() {
            format!("k:{}", screen.key)
        } else {
            format!("t:{title}")
        };
        node_of.insert(screen.key.as_str(), node);
    }

    let mut step_map: HashMap<(String, String, String), RouteStep> = HashMap::new();
    for edge in &map.edges {
        if !ROUTE_VERBS.contains(&edge.action.verb.as_str())
            || !NAMED_KINDS.contains(&edge.action.kind.as_str())
        {
            continue;
        }
        let label = edge.action.value.trim();
        let name = map_name(label);
        if name.is_empty() || backs.contains(&name) {
            continue;
        }
        let Some(from) = node_of.get(edge.from.as_str()) else {
            continue;
        };
        let Some(to) = node_of.get(edge.to.as_str()) else {
            continue;
        };
        if from == to {
            continue;
        }
        let id = (from.clone(), name, to.clone());
        let entry = step_map.entry(id).or_insert_with(|| RouteStep {
            from: from.clone(),
            to: to.clone(),
            label: label.to_string(),
            count: 0,
        });
        entry.count = entry.count.saturating_add(edge.count);
    }

    let mut ordered: Vec<RouteStep> = step_map.into_values().collect();
    ordered.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.from.cmp(&b.from))
            .then_with(|| a.to.cmp(&b.to))
    });

    let ends: Vec<RouteStep> = ordered
        .iter()
        .filter(|s| map_name(&s.label) == target)
        .cloned()
        .collect();
    if ends.is_empty() {
        return None;
    }

    let mut out: BTreeMap<String, Vec<RouteStep>> = BTreeMap::new();
    let mut entered: HashSet<String> = HashSet::new();
    for step in ordered {
        entered.insert(step.to.clone());
        out.entry(step.from.clone()).or_default().push(step);
    }

    if let Some(raw_title) = query.from_title.as_deref() {
        let here = map_name(raw_title);
        if !here.is_empty() {
            if let Some(found) = bfs_shortest_route(&out, &ends, &[format!("t:{here}")], depth) {
                return Some(found);
            }
        }
    }

    let roots: Vec<String> = out
        .keys()
        .filter(|k| !entered.contains(k.as_str()))
        .cloned()
        .collect();
    bfs_shortest_route(&out, &ends, &roots, depth)
}

/// Validates an [`AppMap`] for schema integrity, referential consistency, PII/secret leakage,
/// and optional `--strict` contributor rules (including canonical SHA-256 screen keys).
#[must_use]
pub fn validate_app_map(map: &AppMap, strict: bool) -> ValidationReport {
    let mut errors: Vec<ValidationIssue> = Vec::new();
    validate_map_header(map, strict, &mut errors);
    let seen_keys = validate_map_screens(&map.screens, strict, &mut errors);
    validate_map_edges(&map.edges, &seen_keys, strict, &mut errors);

    ValidationReport {
        valid: errors.is_empty(),
        strict,
        screen_count: map.screens.len(),
        edge_count: map.edges.len(),
        errors,
    }
}

/// Validates a raw JSON [`Value`] as an [`AppMap`], enforcing unknown-field rejection on the raw
/// JSON structure when `strict` is enabled.
#[must_use]
pub fn validate_app_map_json(raw_value: &Value, strict: bool) -> ValidationReport {
    if !raw_value.is_object() {
        return ValidationReport {
            valid: false,
            strict,
            screen_count: 0,
            edge_count: 0,
            errors: vec![ValidationIssue {
                code: "invalid_root".to_string(),
                path: "$".to_string(),
                message: "app map JSON root must be an object".to_string(),
            }],
        };
    }

    let mut strict_raw_errors: Vec<ValidationIssue> = Vec::new();
    if strict {
        collect_unknown_json_fields(raw_value, &mut strict_raw_errors);
    }

    let map: AppMap = match serde_json::from_value(raw_value.clone()) {
        Ok(m) => m,
        Err(err) => {
            let mut errors = strict_raw_errors;
            errors.push(ValidationIssue {
                code: "invalid_schema".to_string(),
                path: "$".to_string(),
                message: format!(
                    "invalid app-map JSON structure: {}",
                    sanitize_serde_error(&err)
                ),
            });
            return ValidationReport {
                valid: false,
                strict,
                screen_count: 0,
                edge_count: 0,
                errors,
            };
        }
    };

    let mut report = validate_app_map(&map, strict);
    if !strict_raw_errors.is_empty() {
        report.errors.extend(strict_raw_errors);
        report.valid = false;
    }
    report
}

fn collect_unknown_json_fields(raw_value: &Value, errors: &mut Vec<ValidationIssue>) {
    let Some(root) = raw_value.as_object() else {
        return;
    };
    collect_unknown_object_keys(root, ALLOWED_MAP_KEYS, "$", "top-level", errors);

    if let Some(screens) = root.get("screens").and_then(Value::as_array) {
        for (idx, item) in screens.iter().enumerate() {
            if let Some(obj) = item.as_object() {
                collect_unknown_object_keys(
                    obj,
                    ALLOWED_SCREEN_KEYS,
                    &format!("screens[{idx}]"),
                    "screen",
                    errors,
                );
            }
        }
    }

    if let Some(edges) = root.get("edges").and_then(Value::as_array) {
        for (idx, item) in edges.iter().enumerate() {
            if let Some(obj) = item.as_object() {
                let edge_path = format!("edges[{idx}]");
                collect_unknown_object_keys(obj, ALLOWED_EDGE_KEYS, &edge_path, "edge", errors);
                if let Some(action_obj) = obj.get("action").and_then(Value::as_object) {
                    collect_unknown_object_keys(
                        action_obj,
                        ALLOWED_ACTION_KEYS,
                        &format!("{edge_path}.action"),
                        "action",
                        errors,
                    );
                }
            }
        }
    }
}

fn collect_unknown_object_keys(
    obj: &serde_json::Map<String, Value>,
    allowed: &[&str],
    parent_path: &str,
    scope_label: &str,
    errors: &mut Vec<ValidationIssue>,
) {
    let mut unknown: Vec<&str> = obj
        .keys()
        .map(String::as_str)
        .filter(|k| !allowed.contains(k))
        .collect();
    unknown.sort_unstable();
    for key in unknown {
        let safe_key = sanitize_diagnostic_value(key);
        errors.push(ValidationIssue {
            code: "unknown_field".to_string(),
            path: format!("{parent_path}.{safe_key}"),
            message: format!(
                "unknown {scope_label} field \"{safe_key}\" is not allowed in strict mode"
            ),
        });
    }
}

fn sanitize_diagnostic_value(raw: &str) -> String {
    let (redacted, _) = redact_pii_and_secrets(raw);
    let collapsed: String = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    app_map_label(&collapsed)
}

fn sanitize_serde_error(err: &serde_json::Error) -> String {
    let raw = err.to_string();
    let (redacted, _) = redact_pii_and_secrets(&raw);
    redact_quoted_serde_strings(&redacted)
}

fn redact_quoted_serde_strings(msg: &str) -> String {
    const MARKER: &str = "string \"";
    let mut out = String::with_capacity(msg.len());
    let mut rest = msg;
    while let Some(pos) = rest.find(MARKER) {
        out.push_str(&rest[..pos + MARKER.len()]);
        out.push_str("<redacted>\"");
        let after = &rest[pos + MARKER.len()..];
        let mut chars = after.char_indices();
        let mut escaped = false;
        let mut end_idx = after.len();
        for (idx, ch) in &mut chars {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                end_idx = idx + 1;
                break;
            }
        }
        rest = &after[end_idx..];
    }
    out.push_str(rest);
    out
}

fn validate_map_header(map: &AppMap, strict: bool, errors: &mut Vec<ValidationIssue>) {
    if map.schema_version != APP_MAP_SCHEMA_VERSION {
        errors.push(ValidationIssue {
            code: "invalid_schema_version".to_string(),
            path: "schemaVersion".to_string(),
            message: format!(
                "schemaVersion must be {APP_MAP_SCHEMA_VERSION} (got {})",
                map.schema_version
            ),
        });
    }

    if !matches!(map.platform.as_str(), "android" | "ios") {
        errors.push(ValidationIssue {
            code: "invalid_platform".to_string(),
            path: "platform".to_string(),
            message: format!(
                "platform must be \"android\" or \"ios\" (got \"{}\")",
                sanitize_diagnostic_value(&map.platform)
            ),
        });
    }

    if let Some(sid) = map.session_id.as_deref() {
        if !sid.trim().is_empty() {
            errors.push(ValidationIssue {
                code: "session_id_present".to_string(),
                path: "session_id".to_string(),
                message: "session_id must be stripped before sharing (run `phone map sanitize`)"
                    .to_string(),
            });
        }
    }

    if strict && !map.sanitized {
        errors.push(ValidationIssue {
            code: "not_sanitized".to_string(),
            path: "sanitized".to_string(),
            message: "strict validation requires sanitized == true (run `phone map sanitize`)"
                .to_string(),
        });
    }

    if let Some(app) = map.app.as_deref() {
        check_field_pii(app, "app", errors);
    }

    if map.screens.is_empty() {
        errors.push(ValidationIssue {
            code: "empty_screens".to_string(),
            path: "screens".to_string(),
            message: "screens must not be empty".to_string(),
        });
    }
}

fn validate_map_screens<'a>(
    screens: &'a [AppMapScreen],
    strict: bool,
    errors: &mut Vec<ValidationIssue>,
) -> HashSet<&'a str> {
    let mut seen_keys: HashSet<&'a str> = HashSet::with_capacity(screens.len());
    for (idx, screen) in screens.iter().enumerate() {
        let base = format!("screens[{idx}]");
        if screen.key.trim().is_empty() {
            errors.push(ValidationIssue {
                code: "empty_screen_key".to_string(),
                path: format!("{base}.key"),
                message: "screen key must not be empty".to_string(),
            });
        } else {
            if !seen_keys.insert(screen.key.as_str()) {
                errors.push(ValidationIssue {
                    code: "duplicate_screen_key".to_string(),
                    path: format!("{base}.key"),
                    message: format!(
                        "duplicate screen key \"{}\"",
                        sanitize_diagnostic_value(&screen.key)
                    ),
                });
            }
            if strict {
                let expected = app_map_key(&screen.app, &screen.title, &screen.layout);
                if screen.key != expected {
                    errors.push(ValidationIssue {
                        code: "non_canonical_screen_key".to_string(),
                        path: format!("{base}.key"),
                        message: "screen key does not match canonical SHA-256 fingerprint (run `phone map sanitize`)"
                            .to_string(),
                    });
                }
            }
        }

        if screen.app.trim().is_empty() {
            errors.push(ValidationIssue {
                code: "empty_screen_app".to_string(),
                path: format!("{base}.app"),
                message: "screen app must not be empty".to_string(),
            });
        } else {
            check_field_pii(&screen.app, &format!("{base}.app"), errors);
        }

        check_field_pii(&screen.title, &format!("{base}.title"), errors);
        check_field_pii(&screen.layout, &format!("{base}.layout"), errors);
        for (c_idx, control) in screen.controls.iter().enumerate() {
            check_field_pii(control, &format!("{base}.controls[{c_idx}]"), errors);
        }
    }
    seen_keys
}

fn validate_map_edges(
    edges: &[AppMapEdge],
    seen_keys: &HashSet<&str>,
    strict: bool,
    errors: &mut Vec<ValidationIssue>,
) {
    for (idx, edge) in edges.iter().enumerate() {
        let base = format!("edges[{idx}]");
        if !seen_keys.contains(edge.from.as_str()) {
            errors.push(ValidationIssue {
                code: "dangling_edge_from".to_string(),
                path: format!("{base}.from"),
                message: format!(
                    "edge source \"{}\" does not exist in screens",
                    sanitize_diagnostic_value(&edge.from)
                ),
            });
        }
        if !seen_keys.contains(edge.to.as_str()) {
            errors.push(ValidationIssue {
                code: "dangling_edge_to".to_string(),
                path: format!("{base}.to"),
                message: format!(
                    "edge target \"{}\" does not exist in screens",
                    sanitize_diagnostic_value(&edge.to)
                ),
            });
        }
        if edge.action.verb.trim().is_empty() {
            errors.push(ValidationIssue {
                code: "empty_action_verb".to_string(),
                path: format!("{base}.action.verb"),
                message: "edge action verb must not be empty".to_string(),
            });
        }
        if !VALID_ACTION_KINDS.contains(&edge.action.kind.as_str()) {
            errors.push(ValidationIssue {
                code: "invalid_action_kind".to_string(),
                path: format!("{base}.action.kind"),
                message: format!(
                    "unknown edge action kind \"{}\" (expected one of: {})",
                    sanitize_diagnostic_value(&edge.action.kind),
                    VALID_ACTION_KINDS.join(", ")
                ),
            });
        }
        if strict && edge.action.kind == "point" {
            errors.push(ValidationIssue {
                code: "raw_point_edge".to_string(),
                path: format!("{base}.action.kind"),
                message: "strict validation rejects raw coordinate-only point edges (run `phone map sanitize`)".to_string(),
            });
        }
        check_field_pii(&edge.app, &format!("{base}.app"), errors);
        check_field_pii(&edge.action.value, &format!("{base}.action.value"), errors);
    }
}

/// Scrubs PII, secrets, `session_id`, and raw `point` edges from `map`, recomputes deterministic
/// screen keys while remapping all edges, and sets `sanitized = true`.
#[must_use]
pub fn sanitize_app_map(map: &mut AppMap, drop_points: bool) -> SanitizeStats {
    let mut stats = SanitizeStats::default();

    if map.session_id.take().is_some() {
        stats.stripped_session_id = true;
    }
    if let Some(app) = &mut map.app {
        let (clean, count) = redact_pii_and_secrets(app);
        *app = clean;
        stats.redactions += count;
    }

    let (new_screens, key_remap) = sanitize_screens(map.screens.drain(..), &mut stats);
    let new_edges = sanitize_edges(map.edges.drain(..), &key_remap, drop_points, &mut stats);

    map.schema_version = APP_MAP_SCHEMA_VERSION;
    map.sanitized = true;
    map.screens = new_screens;
    map.edges = new_edges;

    if map.app.as_deref().is_none_or(|a| a.trim().is_empty()) {
        map.app = infer_unique_app(map);
    }

    stats
}

fn sanitize_screens<I>(
    screens: I,
    stats: &mut SanitizeStats,
) -> (Vec<AppMapScreen>, HashMap<String, String>)
where
    I: IntoIterator<Item = AppMapScreen>,
{
    let mut key_remap: HashMap<String, String> = HashMap::new();
    let mut new_screens: Vec<AppMapScreen> = Vec::new();
    let mut index_by_new_key: HashMap<String, usize> = HashMap::new();

    for screen in screens {
        let old_key = screen.key;
        let (app, c0) = redact_pii_and_secrets(&screen.app);
        let (title, c1) = redact_pii_and_secrets(&screen.title);
        let (layout, c2) = redact_pii_and_secrets(&screen.layout);
        stats.redactions += c0 + c1 + c2;

        let mut clean_controls: Vec<String> = Vec::with_capacity(screen.controls.len());
        for ctrl in screen.controls {
            let (clean, c) = redact_pii_and_secrets(&ctrl);
            stats.redactions += c;
            let trimmed = app_map_label(&clean);
            if !trimmed.is_empty() && !clean_controls.contains(&trimmed) {
                clean_controls.push(trimmed);
            }
        }

        let new_key = app_map_key(&app, &title, &layout);
        key_remap.insert(old_key, new_key.clone());

        if let Some(&existing_idx) = index_by_new_key.get(&new_key) {
            stats.merged_screens += 1;
            let existing = &mut new_screens[existing_idx];
            for ctrl in clean_controls {
                if existing.controls.len() >= APP_MAP_CONTROLS_MAX {
                    break;
                }
                if !existing.controls.contains(&ctrl) {
                    existing.controls.push(ctrl);
                }
            }
        } else {
            clean_controls.truncate(APP_MAP_CONTROLS_MAX);
            index_by_new_key.insert(new_key.clone(), new_screens.len());
            new_screens.push(AppMapScreen {
                key: new_key,
                app,
                title,
                layout,
                controls: clean_controls,
            });
        }
    }

    (new_screens, key_remap)
}

fn sanitize_edges<I>(
    edges: I,
    key_remap: &HashMap<String, String>,
    drop_points: bool,
    stats: &mut SanitizeStats,
) -> Vec<AppMapEdge>
where
    I: IntoIterator<Item = AppMapEdge>,
{
    let mut new_edges: Vec<AppMapEdge> = Vec::new();
    let mut edge_index: HashMap<(String, String, String, String, String, String), usize> =
        HashMap::new();

    for edge in edges {
        if drop_points && edge.action.kind == "point" {
            stats.dropped_point_edges += 1;
            continue;
        }
        let Some(new_from) = key_remap.get(&edge.from).cloned() else {
            stats.collapsed_edges += 1;
            continue;
        };
        let Some(new_to) = key_remap.get(&edge.to).cloned() else {
            stats.collapsed_edges += 1;
            continue;
        };
        if new_from == new_to {
            stats.collapsed_edges += 1;
            continue;
        }
        let (clean_app, c0) = redact_pii_and_secrets(&edge.app);
        let (clean_val, c1) = redact_pii_and_secrets(&edge.action.value);
        stats.redactions += c0 + c1;

        let dedup_key = (
            new_from.clone(),
            clean_app.clone(),
            edge.action.verb.clone(),
            edge.action.kind.clone(),
            clean_val.clone(),
            new_to.clone(),
        );
        if let Some(&idx) = edge_index.get(&dedup_key) {
            stats.collapsed_edges += 1;
            new_edges[idx].count = new_edges[idx].count.saturating_add(edge.count);
        } else {
            edge_index.insert(dedup_key, new_edges.len());
            new_edges.push(AppMapEdge {
                from: new_from,
                app: clean_app,
                action: AppMapAction {
                    verb: edge.action.verb,
                    kind: edge.action.kind,
                    value: clean_val,
                },
                to: new_to,
                count: edge.count.max(1),
            });
        }
    }

    new_edges
}

/// Renders an [`AppMap`] as compact plain text.
#[must_use]
pub fn format_map_compact(map: &AppMap) -> String {
    let mut out = String::new();
    let app_label = map.app.as_deref().unwrap_or("-");
    let _ = writeln!(
        out,
        "app={app_label} platform={} sanitized={} screens={} edges={}",
        map.platform,
        map.sanitized,
        map.screens.len(),
        map.edges.len()
    );

    let title_by_key: HashMap<&str, &str> = map
        .screens
        .iter()
        .map(|s| {
            let label = if s.title.trim().is_empty() {
                s.key.as_str()
            } else {
                s.title.as_str()
            };
            (s.key.as_str(), label)
        })
        .collect();

    out.push_str("\nScreens:\n");
    for screen in &map.screens {
        let preview: Vec<&str> = screen.controls.iter().take(6).map(String::as_str).collect();
        let extra = screen.controls.len().saturating_sub(preview.len());
        let suffix = if extra > 0 {
            format!(" (+{extra} more)")
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "  {}  \"{}\"  app={}  controls=[{}]{}",
            screen.key,
            screen.title,
            screen.app,
            preview.join(", "),
            suffix
        );
    }

    out.push_str("\nEdges:\n");
    if map.edges.is_empty() {
        out.push_str("  (none)\n");
    } else {
        for edge in &map.edges {
            let from_t = title_by_key
                .get(edge.from.as_str())
                .copied()
                .unwrap_or(edge.from.as_str());
            let to_t = title_by_key
                .get(edge.to.as_str())
                .copied()
                .unwrap_or(edge.to.as_str());
            let val = if edge.action.value.is_empty() {
                edge.action.kind.as_str()
            } else {
                edge.action.value.as_str()
            };
            let _ = writeln!(
                out,
                "  \"{from_t}\" --[{} {} x{}]--> \"{to_t}\"",
                edge.action.verb, val, edge.count
            );
        }
    }

    out.trim_end().to_string()
}

/// Renders an [`AppMap`] as clean Markdown.
#[must_use]
pub fn format_map_markdown(map: &AppMap) -> String {
    let mut out = String::new();
    let heading = map
        .app
        .as_deref()
        .filter(|a| !a.trim().is_empty())
        .unwrap_or("App Map");
    let _ = writeln!(out, "# {heading}\n");
    let _ = writeln!(
        out,
        "> platform: `{}` | sanitized: `{}` | screens: {} | edges: {}\n",
        map.platform,
        map.sanitized,
        map.screens.len(),
        map.edges.len()
    );

    let title_by_key: HashMap<&str, &str> = map
        .screens
        .iter()
        .map(|s| {
            let label = if s.title.trim().is_empty() {
                s.key.as_str()
            } else {
                s.title.as_str()
            };
            (s.key.as_str(), label)
        })
        .collect();

    out.push_str("## Screens\n\n");
    for screen in &map.screens {
        let _ = writeln!(
            out,
            "- **{}** (`{}`) in `{}` (layout: `{}`)",
            screen.title, screen.key, screen.app, screen.layout
        );
        if !screen.controls.is_empty() {
            let _ = writeln!(out, "  Controls: {}", screen.controls.join(", "));
        }
    }

    out.push_str("\n## Edges\n\n");
    if map.edges.is_empty() {
        out.push_str("_(no edges)_\n");
    } else {
        for edge in &map.edges {
            let from_t = title_by_key
                .get(edge.from.as_str())
                .copied()
                .unwrap_or(edge.from.as_str());
            let to_t = title_by_key
                .get(edge.to.as_str())
                .copied()
                .unwrap_or(edge.to.as_str());
            let val = if edge.action.value.is_empty() {
                edge.action.kind.as_str()
            } else {
                edge.action.value.as_str()
            };
            let _ = writeln!(
                out,
                "- `{from_t}` -> `{to_t}` via `{}` (`{}`: \"{}\", x{})",
                edge.action.verb, edge.action.kind, val, edge.count
            );
        }
    }

    out.trim_end().to_string()
}

/// Renders an [`AppMap`] as a clean `flowchart LR` Mermaid diagram with quoted labels,
/// collision-free safe node IDs, and deduplicated edges.
#[must_use]
pub fn format_map_mermaid(map: &AppMap) -> String {
    let mut out = String::from("flowchart LR\n");
    let mut id_by_key: HashMap<&str, String> = HashMap::with_capacity(map.screens.len());

    for (idx, screen) in map.screens.iter().enumerate() {
        let node_id = format!("s{idx}");
        let raw_label = if screen.title.trim().is_empty() {
            screen.key.as_str()
        } else {
            screen.title.as_str()
        };
        let safe_label = escape_mermaid_label(raw_label);
        let _ = writeln!(out, "  {node_id}[\"{safe_label}\"]");
        id_by_key.insert(screen.key.as_str(), node_id);
    }

    let mut seen_edges: HashSet<(String, String, String)> = HashSet::new();
    for edge in &map.edges {
        let Some(from_id) = id_by_key.get(edge.from.as_str()) else {
            continue;
        };
        let Some(to_id) = id_by_key.get(edge.to.as_str()) else {
            continue;
        };
        let raw_label = if edge.action.value.trim().is_empty() {
            format!("{} ({})", edge.action.verb, edge.action.kind)
        } else {
            edge.action.value.trim().to_string()
        };
        let safe_label = escape_mermaid_label(&raw_label);
        if seen_edges.insert((from_id.clone(), to_id.clone(), safe_label.clone())) {
            let _ = writeln!(out, "  {from_id} -->|\"{safe_label}\"| {to_id}");
        }
    }

    out.trim_end().to_string()
}

fn escape_mermaid_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = false;
    for ch in raw.chars() {
        match ch {
            '"' => {
                out.push('\'');
                prev_space = false;
            }
            '|' => {
                out.push('/');
                prev_space = false;
            }
            '\n' | '\r' | '\t' => {
                if !prev_space {
                    out.push(' ');
                    prev_space = true;
                }
            }
            c if c.is_control() => {}
            c => {
                prev_space = c == ' ';
                out.push(c);
            }
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        "screen".to_string()
    } else {
        trimmed.to_string()
    }
}

/// One UI element supplied to [`stable_chrome_fingerprint`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FingerprintElement {
    /// Native widget class name or short element type.
    pub cls: String,
    /// Optional resource ID or accessibility identifier.
    #[serde(default)]
    pub id: Option<String>,
    /// Optional visible text.
    #[serde(default)]
    pub text: Option<String>,
    /// Optional accessibility content description.
    #[serde(default)]
    pub desc: Option<String>,
    /// Bounding rectangle `[x, y, width, height]`.
    pub frame: [f64; 4],
    /// Whether the element is interactive when reported.
    #[serde(default)]
    pub interactive: Option<bool>,
    /// Whether the element is a scrollable container when reported.
    #[serde(default)]
    pub scrollable: Option<bool>,
    /// Whether the element is a password input when reported.
    #[serde(default)]
    pub password: Option<bool>,
}

/// Screen dimensions supplied to [`stable_chrome_fingerprint`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FingerprintSize {
    /// Display width in pixels or points.
    pub width: f64,
    /// Display height in pixels or points.
    pub height: f64,
}

/// Input screen payload for [`stable_chrome_fingerprint`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FingerprintInput {
    /// Active foreground Android package name or iOS bundle identifier.
    pub app: String,
    /// Display dimensions if known; inferred from element bounds when absent.
    #[serde(default)]
    pub size: Option<FingerprintSize>,
    /// Flat list of elements on screen.
    pub elements: Vec<FingerprintElement>,
}

/// Canonical `chrome:v1` stable-chrome fingerprint returned by [`stable_chrome_fingerprint`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StableChromeFingerprint {
    /// Sanitized screen heading, or empty string for untitled screens.
    pub title: String,
    /// Canonical `chrome:v1|...` layout string capped at 240 characters.
    pub layout: String,
    /// Deterministic screen key (`k` + 32 lowercase SHA-256 hex chars).
    pub key: String,
}

const TITLE_MAX_CHARS: usize = 80;
const TITLE_CUT_CHARS: usize = 79;
const TOKEN_MAX_CHARS: usize = 32;
const BTN_PREFIX: &str = "btn:";
const BTN_TOKEN_MAX_CHARS: usize = TOKEN_MAX_CHARS - BTN_PREFIX.len();
const LAYOUT_MAX_CHARS: usize = 240;
const HEADER_MAX_TOKENS: usize = 6;
const FOOTER_MAX_TOKENS: usize = 8;
const ACTION_MAX_TOKENS: usize = 8;
const CONTAINMENT_TOLERANCE_PX: f64 = 2.0;

const STATUS_BAR_RIDS: &[&str] = &[
    "statusbarbackground",
    "navigationbarbackground",
    "status_bar",
    "nav_bar_background",
];

const CHROME_ICON_NAMES: &[&str] = &[
    "navigate up",
    "back",
    "close",
    "dismiss",
    "more options",
    "search",
    "menu",
    "share",
    "more",
];

const GENERIC_HEADER_RIDS: &[&str] = &[
    "title",
    "toolbar",
    "toolbar_title",
    "header_title",
    "action_bar_title",
    "page_title",
    "screen_title",
    "heading",
    "container",
    "root",
    "content",
    "header",
    "action_bar",
    "app_bar",
    "nav_bar",
    "navigation_bar",
    "wrapper",
    "layout",
];

const GENERIC_CHROME_RIDS: &[&str] = &[
    "container",
    "root",
    "content",
    "wrapper",
    "layout",
    "icon",
    "image",
    "label",
    "background",
    "overlay",
    "view",
    "frame",
    "scroll",
    "list",
    "bottom_nav",
    "tab_bar",
    "tab_layout",
    "nav_bar",
    "navigation_bar",
];

const EXPLICIT_TITLE_RIDS: &[&str] = &[
    "title",
    "toolbar_title",
    "header_title",
    "action_bar_title",
    "page_title",
    "screen_title",
    "heading",
];

const STATIC_TEXT_CLS_SUFFIXES: &[&str] = &[
    "textview",
    "appcompattextview",
    "materialtextview",
    "statictext",
    "heading",
    "text",
];

const HEADER_CONTROL_CLS_SUFFIXES: &[&str] = &[
    "edittext",
    "textfield",
    "searchfield",
    "searchview",
    "searchautocomplete",
    "autocompletetextview",
    "securetextfield",
    "button",
    "imagebutton",
    "materialbutton",
    "appcompatbutton",
    "tab",
    "tabview",
    "segmentedcontrol",
    "backbutton",
    "icon",
    "back",
    "input",
];

const TAB_OR_BTN_CLS_SUFFIXES: &[&str] = &[
    "button",
    "imagebutton",
    "materialbutton",
    "appcompatbutton",
    "tab",
    "tabview",
    "actionbar$tab",
    "segmentedcontrol",
    "icon",
];

const TAB_OR_TEXT_CLS_SUFFIXES: &[&str] = &[
    "button",
    "imagebutton",
    "materialbutton",
    "appcompatbutton",
    "tab",
    "tabview",
    "actionbar$tab",
    "segmentedcontrol",
    "textview",
    "appcompattextview",
    "materialtextview",
    "statictext",
    "icon",
    "text",
];

const BUTTON_CLS_SUFFIXES: &[&str] =
    &["button", "imagebutton", "materialbutton", "appcompatbutton"];

const SWITCH_CLS_SUFFIXES: &[&str] = &["switch", "switchcompat", "materialswitch", "togglebutton"];

const CHECKBOX_CLS_SUFFIXES: &[&str] = &["checkbox", "appcompatcheckbox", "materialcheckbox"];

const RADIO_CLS_SUFFIXES: &[&str] = &[
    "radiobutton",
    "appcompatradiobutton",
    "materialradiobutton",
    "radio",
];

const SLIDER_CLS_SUFFIXES: &[&str] = &["seekbar", "slider"];

const PICKER_CLS_SUFFIXES: &[&str] = &[
    "pickerwheel",
    "datepicker",
    "timepicker",
    "numberpicker",
    "spinner",
    "picker",
];

const TAB_CLS_SUFFIXES: &[&str] = &["tab", "tabview", "actionbar$tab", "segmentedcontrol"];

struct GeomElement {
    cls_lower: String,
    raw_tail: String,
    clean_tail: String,
    x: f64,
    y: f64,
    h: f64,
    x2: f64,
    y2: f64,
    cx: f64,
    cy: f64,
    area: f64,
    label: String,
    interactive: bool,
    scrollable: bool,
    password: bool,
}

fn collapse_text(value: Option<&str>) -> String {
    let Some(raw) = value else {
        return String::new();
    };
    let mut out = String::with_capacity(raw.len());
    let mut in_ws = false;
    for ch in raw.chars() {
        if is_js_whitespace(ch) {
            if !out.is_empty() {
                in_ws = true;
            }
        } else {
            if in_ws {
                out.push(' ');
                in_ws = false;
            }
            out.push(ch);
        }
    }
    out
}

fn cut_label(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let mut out = String::with_capacity(text.len().min(max_chars + 3));
    for _ in 0..max_chars {
        let Some(ch) = chars.next() else {
            return out;
        };
        out.push(ch);
    }
    if chars.next().is_some() {
        out.push('\u{2026}');
    }
    out
}

fn is_js_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn raw_rid_tail(id: Option<&str>) -> String {
    let Some(raw) = id else {
        return String::new();
    };
    let mut s = trim_js_whitespace(raw);
    if s.is_empty() {
        return String::new();
    }
    if let Some((_, tail)) = s.rsplit_once(":id/") {
        s = tail;
    }
    if let Some((_, tail)) = s.rsplit_once('/') {
        s = tail;
    }
    trim_js_whitespace(s).to_lowercase()
}

fn contains_uuid(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 36 {
        return false;
    }
    bytes.windows(36).any(|w| {
        w[8] == b'-'
            && w[13] == b'-'
            && w[18] == b'-'
            && w[23] == b'-'
            && w[..8].iter().all(u8::is_ascii_hexdigit)
            && w[9..13].iter().all(u8::is_ascii_hexdigit)
            && w[14..18].iter().all(u8::is_ascii_hexdigit)
            && w[19..23].iter().all(u8::is_ascii_hexdigit)
            && w[24..36].iter().all(u8::is_ascii_hexdigit)
    })
}

fn contains_generated_alnum(s: &str) -> bool {
    s.split(['_', '-', '.']).any(|seg| {
        seg.len() >= 16
            && seg.bytes().all(|b| b.is_ascii_alphanumeric())
            && seg.bytes().any(|b| b.is_ascii_digit())
    })
}

fn contains_ten_digits(s: &str) -> bool {
    let mut run = 0usize;
    for b in s.bytes() {
        if b.is_ascii_digit() {
            run += 1;
            if run >= 10 {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

/// Extracts a clean, normalized resource-ID tail suitable for chrome layout tokens.
#[must_use]
pub fn rid_tail(id: Option<&str>) -> String {
    let s = raw_rid_tail(id);
    if s.is_empty() || s.chars().count() > TOKEN_MAX_CHARS {
        return String::new();
    }
    if s.bytes().all(|b| b.is_ascii_digit()) {
        return String::new();
    }
    if contains_uuid(&s) || contains_generated_alnum(&s) || contains_ten_digits(&s) {
        return String::new();
    }
    s
}

fn has_seven_digit_run(text: &str) -> bool {
    let mut digits = 0usize;
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            digits += 1;
            if digits >= 7 {
                return true;
            }
        } else if !(digits > 0 && (is_js_whitespace(ch) || matches!(ch, '(' | ')' | '.' | '-'))) {
            digits = 0;
        }
    }
    false
}

fn contains_url_marker(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("http://") || lower.contains("https://") || lower.contains("www.")
}

fn contains_chrome_jwt(text: &str) -> bool {
    let bytes = text.as_bytes();
    for i in 0..bytes.len() {
        if !bytes[i..].starts_with(b"eyJ") {
            continue;
        }
        if i > 0 && is_js_word_byte(bytes[i - 1]) {
            continue;
        }
        let mut cur = i + 3;
        while cur < bytes.len()
            && (bytes[cur].is_ascii_alphanumeric() || matches!(bytes[cur], b'_' | b'-'))
        {
            cur += 1;
        }
        if cur - (i + 3) < 8 || cur >= bytes.len() || bytes[cur] != b'.' {
            continue;
        }
        cur += 1;
        let seg2_start = cur;
        while cur < bytes.len()
            && (bytes[cur].is_ascii_alphanumeric() || matches!(bytes[cur], b'_' | b'-'))
        {
            cur += 1;
        }
        if cur - seg2_start >= 8 {
            return true;
        }
    }
    false
}

fn contains_chrome_bearer(text: &str) -> bool {
    let bytes = text.as_bytes();
    for i in 0..bytes.len() {
        if !bytes
            .get(i..i + 6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"bearer"))
        {
            continue;
        }
        if i > 0 && is_js_word_byte(bytes[i - 1]) {
            continue;
        }
        let rest = &text[i + 6..];
        let mut chars = rest.chars();
        let Some(first_ws) = chars.next() else {
            continue;
        };
        if !is_js_whitespace(first_ws) {
            continue;
        }
        if chars.any(|c| !is_js_whitespace(c)) {
            return true;
        }
    }
    false
}

fn contains_chrome_api_key(text: &str) -> bool {
    const VARIABLE_PREFIXES: &[(&[u8], usize)] = &[
        (b"sk_live_", 8),
        (b"sk_test_", 8),
        (b"pk_live_", 8),
        (b"pk_test_", 8),
        (b"rk_live_", 8),
        (b"rk_test_", 8),
        (b"sk-", 12),
        (b"ghp_", 10),
        (b"gho_", 10),
        (b"ghu_", 10),
        (b"ghs_", 10),
        (b"ghr_", 10),
        (b"xoxa_", 10),
        (b"xoxb_", 10),
        (b"xoxp_", 10),
        (b"xoxr_", 10),
        (b"aiza", 20),
    ];

    let bytes = text.as_bytes();
    for start in 0..bytes.len() {
        if start > 0 && is_js_word_byte(bytes[start - 1]) {
            continue;
        }
        let rest = &bytes[start..];

        if rest.len() >= 20
            && rest[..4].eq_ignore_ascii_case(b"akia")
            && rest[4..20].iter().all(u8::is_ascii_alphanumeric)
            && !rest.get(20).copied().is_some_and(is_js_word_byte)
        {
            return true;
        }

        for &(prefix, min_tail) in VARIABLE_PREFIXES {
            if rest.len() >= prefix.len() + min_tail
                && rest[..prefix.len()].eq_ignore_ascii_case(prefix)
            {
                let tail = &rest[prefix.len()..];
                let run_len = tail
                    .iter()
                    .take_while(|&&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                    .count();
                if run_len >= min_tail {
                    for k in (min_tail..=run_len).rev() {
                        let prev_word = is_js_word_byte(tail[k - 1]);
                        let next_word = tail.get(k).copied().is_some_and(is_js_word_byte);
                        if prev_word != next_word {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

fn has_opaque_high_entropy_token(text: &str) -> bool {
    for part in text.split(is_js_whitespace) {
        let cleaned = part.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        if cleaned.len() >= 20
            && cleaned.bytes().all(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'=' | b'~' | b'/' | b'-')
            })
            && cleaned.bytes().any(|b| b.is_ascii_alphabetic())
            && cleaned.bytes().any(|b| b.is_ascii_digit())
        {
            return true;
        }
    }
    false
}

fn contains_pii_or_secret(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    if text.contains('@') {
        return true;
    }
    if has_seven_digit_run(text) {
        return true;
    }
    if contains_url_marker(text) {
        return true;
    }
    if contains_chrome_jwt(text) || contains_chrome_bearer(text) || contains_chrome_api_key(text) {
        return true;
    }
    has_opaque_high_entropy_token(text)
}

fn is_clock_text(text: &str) -> bool {
    let bytes = text.as_bytes();
    let Some(colon) = bytes.iter().position(|&b| b == b':') else {
        return false;
    };
    if !(1..=2).contains(&colon) || !bytes[..colon].iter().all(u8::is_ascii_digit) {
        return false;
    }
    let after = &text[colon + 1..];
    let after_bytes = after.as_bytes();
    if after_bytes.len() < 2 || !after_bytes[0].is_ascii_digit() || !after_bytes[1].is_ascii_digit()
    {
        return false;
    }
    let tail = trim_js_whitespace(&after[2..]);
    tail.is_empty() || tail.eq_ignore_ascii_case("am") || tail.eq_ignore_ascii_case("pm")
}

fn is_battery_text(text: &str) -> bool {
    let Some(digits) = text.strip_suffix('%') else {
        return false;
    };
    (1..=3).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
}

fn is_network_text(text: &str) -> bool {
    matches!(
        text.to_ascii_lowercase().as_str(),
        "5g" | "4g"
            | "3g"
            | "2g"
            | "lte"
            | "wifi"
            | "wi-fi"
            | "edge"
            | "hspa"
            | "hspa+"
            | "vlte"
            | "volte"
            | "no service"
            | "sos"
    )
}

/// Validates and sanitizes a raw screen title candidate, returning `""` when rejected.
#[must_use]
pub fn sanitize_screen_title(raw: Option<&str>) -> String {
    let text = collapse_text(raw);
    if text.is_empty() || text.chars().count() > TITLE_MAX_CHARS {
        return String::new();
    }
    if is_clock_text(&text) || is_battery_text(&text) || is_network_text(&text) {
        return String::new();
    }
    if !text.chars().any(char::is_alphabetic) {
        return String::new();
    }
    if contains_pii_or_secret(&text) {
        return String::new();
    }
    let lower = text.to_lowercase();
    if CHROME_ICON_NAMES.contains(&lower.as_str()) {
        return String::new();
    }
    cut_label(&text, TITLE_CUT_CHARS)
}

fn strip_trailing_badge(label: &str) -> &str {
    let mut s = label;
    loop {
        let bytes = s.as_bytes();
        if let Some(&last) = bytes.last() {
            if matches!(last, b']' | b')') {
                let mut idx = bytes.len() - 1;
                if idx > 0 && bytes[idx - 1] == b'+' {
                    idx -= 1;
                }
                let digits_end = idx;
                while idx > 0 && bytes[idx - 1].is_ascii_digit() {
                    idx -= 1;
                }
                if idx < digits_end && idx > 0 && matches!(bytes[idx - 1], b'[' | b'(') {
                    let prefix = &s[..idx - 1];
                    s = prefix.trim_end_matches(is_js_whitespace);
                    continue;
                }
            }
            let mut idx = bytes.len();
            if idx > 0 && bytes[idx - 1] == b'+' {
                idx -= 1;
            }
            let digits_end = idx;
            while idx > 0 && bytes[idx - 1].is_ascii_digit() {
                idx -= 1;
            }
            if idx < digits_end {
                let before_digits = &s[..idx];
                let trimmed = before_digits.trim_end_matches(is_js_whitespace);
                if trimmed.len() < before_digits.len() {
                    s = trimmed;
                    continue;
                }
            }
        }
        break;
    }
    trim_js_whitespace(s)
}

fn fold_nfkc_ascii_into(ch: char, out: &mut String) {
    match ch {
        '\u{FF01}'..='\u{FF5E}' => {
            if let Some(ascii) = char::from_u32(u32::from(ch) - 0xFEE0) {
                out.push(ascii);
            }
        }
        '\u{3000}' | '\u{00A0}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}' => {
            out.push(' ');
        }
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2212}' => {
            out.push('-');
        }
        '\u{FB00}' => out.push_str("ff"),
        '\u{FB01}' => out.push_str("fi"),
        '\u{FB02}' => out.push_str("fl"),
        '\u{FB03}' => out.push_str("ffi"),
        '\u{FB04}' => out.push_str("ffl"),
        '\u{00B2}' => out.push('2'),
        '\u{00B3}' => out.push('3'),
        '\u{00B9}' => out.push('1'),
        '\u{017F}' => out.push('s'),
        '\u{212A}' => out.push('k'),
        other => out.push(other),
    }
}

fn sanitize_token(raw: &str, max_chars: usize) -> String {
    let trimmed = collapse_text(Some(raw));
    if trimmed.is_empty() || contains_pii_or_secret(&trimmed) {
        return String::new();
    }
    let mut folded = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        fold_nfkc_ascii_into(ch, &mut folded);
    }

    let mut normalized = String::with_capacity(folded.len());
    let mut pending_sep = false;
    for ch in folded.chars() {
        let lc = ch.to_ascii_lowercase();
        if lc.is_ascii_lowercase() || lc.is_ascii_digit() {
            if pending_sep && !normalized.is_empty() {
                normalized.push('_');
            }
            pending_sep = false;
            normalized.push(lc);
        } else if !normalized.is_empty() {
            pending_sep = true;
        }
    }

    if normalized.is_empty() || normalized.bytes().all(|b| b.is_ascii_digit()) {
        return String::new();
    }
    let clipped = if normalized.len() > max_chars {
        normalized[..max_chars].trim_end_matches('_')
    } else {
        normalized.as_str()
    };
    if clipped.is_empty() || clipped.bytes().all(|b| b.is_ascii_digit()) {
        String::new()
    } else {
        clipped.to_string()
    }
}

fn matches_class_suffix(cls_lower: &str, suffixes: &[&str]) -> bool {
    suffixes.iter().any(|suffix| {
        cls_lower.strip_suffix(suffix).is_some_and(|prefix| {
            prefix.is_empty() || prefix.ends_with('.') || prefix.ends_with("xcuielementtype")
        })
    })
}

fn has_underscore_token(haystack: &str, token: &str) -> bool {
    if haystack.is_empty() || token.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let mut offset = 0usize;
    while let Some(rel) = haystack[offset..].find(token) {
        let start = offset + rel;
        let end = start + token.len();
        let left_ok = start == 0 || bytes[start - 1] == b'_';
        let right_ok = end == bytes.len() || bytes[end] == b'_';
        if left_ok && right_ok {
            return true;
        }
        offset = start + 1;
    }
    false
}

fn is_scroll_cls(cls_lower: &str) -> bool {
    cls_lower.contains("recyclerview")
        || cls_lower.contains("listview")
        || cls_lower.contains("gridview")
        || cls_lower.contains("scrollview")
        || cls_lower.contains("viewpager")
        || cls_lower.contains("webview")
        || cls_lower.contains("table")
        || cls_lower.contains("collectionview")
}

fn is_nav_tab_bar_element(el: &GeomElement) -> bool {
    el.cls_lower.contains("tabbar")
        || el.cls_lower.contains("tablayout")
        || el.cls_lower.contains("bottomnavigation")
        || el.cls_lower.contains("navigationbarview")
        || el.raw_tail.contains("bottom_nav")
        || el.raw_tail.contains("tab_bar")
        || el.raw_tail.contains("tab_layout")
        || el.raw_tail.contains("nav_bar")
        || el.raw_tail.contains("navigation_bar")
}

fn is_bottom_nav_excl(cls_lower: &str) -> bool {
    cls_lower.contains("navigationbarview") || cls_lower.contains("bottomnavigation")
}

fn is_header_bar_element(el: &GeomElement) -> bool {
    (el.cls_lower.contains("toolbar") || el.cls_lower.contains("navigationbar"))
        && !is_bottom_nav_excl(&el.cls_lower)
}

fn is_explicit_header_cls(cls_lower: &str) -> bool {
    (cls_lower.contains("toolbar")
        || cls_lower.contains("navigationbar")
        || cls_lower.contains("heading"))
        && !is_bottom_nav_excl(cls_lower)
}

fn is_explicit_title_rid(clean_tail: &str) -> bool {
    EXPLICIT_TITLE_RIDS
        .iter()
        .any(|tok| has_underscore_token(clean_tail, tok))
}

fn is_password_cls(cls_lower: &str) -> bool {
    cls_lower.contains("securetextfield")
}

fn is_search_cls(cls_lower: &str) -> bool {
    cls_lower.contains("searchview")
        || cls_lower.contains("searchfield")
        || cls_lower.contains("searchautocomplete")
}

fn is_input_cls(cls_lower: &str) -> bool {
    cls_lower.contains("edittext")
        || cls_lower.contains("textfield")
        || cls_lower.contains("autocompletetextview")
        || cls_lower == "input"
}

fn is_excluded(el: &GeomElement, screen_height: f64) -> bool {
    if el.y2 <= 0.04 * screen_height || STATUS_BAR_RIDS.contains(&el.raw_tail.as_str()) {
        return true;
    }
    if el.cls_lower == "key"
        || el.cls_lower == "xcuielementtypekey"
        || el.raw_tail.starts_with("key_")
        || el.raw_tail.contains("keyboard")
        || el.raw_tail.contains("ime_")
    {
        return true;
    }
    if el.raw_tail.contains("insertion_handle")
        || el.raw_tail.contains("snackbar")
        || el.raw_tail.contains("toast")
        || el.raw_tail.contains("progress")
        || el.raw_tail.contains("tooltip")
        || el.raw_tail.contains("badge")
        || el.raw_tail.contains("unread")
        || el.raw_tail.contains("notification_dot")
        || el.raw_tail == "popoverdismissregion"
        || el.cls_lower.contains("progressbar")
        || el.cls_lower.contains("progressindicator")
        || el.cls_lower.contains("activityindicator")
    {
        return true;
    }
    false
}

fn center_within(inner: &GeomElement, outer: &GeomElement) -> bool {
    inner.cx >= outer.x - CONTAINMENT_TOLERANCE_PX
        && inner.cx <= outer.x2 + CONTAINMENT_TOLERANCE_PX
        && inner.cy >= outer.y - CONTAINMENT_TOLERANCE_PX
        && inner.cy <= outer.y2 + CONTAINMENT_TOLERANCE_PX
}

fn is_inside_any(idx: usize, valid: &[GeomElement], container_indices: &[usize]) -> bool {
    let el = &valid[idx];
    container_indices.iter().any(|&c_idx| {
        idx != c_idx && el.area < valid[c_idx].area && center_within(el, &valid[c_idx])
    })
}

fn has_smaller_labeled_child(
    idx: usize,
    valid: &[GeomElement],
    candidate_indices: &[usize],
) -> bool {
    let container = &valid[idx];
    candidate_indices.iter().any(|&child_idx| {
        let child = &valid[child_idx];
        child_idx != idx
            && !child.label.is_empty()
            && child.area < container.area
            && center_within(child, container)
    })
}

fn header_role(el: &GeomElement) -> Option<String> {
    let lower_label = el.label.to_lowercase();
    let tail = el.clean_tail.as_str();
    let label_starts_search = lower_label
        .strip_prefix("search")
        .is_some_and(|rest| rest.is_empty() || !is_js_word_byte(rest.as_bytes()[0]));
    if is_search_cls(&el.cls_lower)
        || has_underscore_token(tail, "search")
        || (!is_input_cls(&el.cls_lower) && label_starts_search)
    {
        return Some("search".to_string());
    }
    if is_input_cls(&el.cls_lower) || is_password_cls(&el.cls_lower) {
        return Some("input".to_string());
    }
    if matches_class_suffix(&el.cls_lower, TAB_CLS_SUFFIXES) {
        return Some("tab".to_string());
    }
    if el.cls_lower.contains("backbutton")
        || matches!(
            lower_label.as_str(),
            "navigate up" | "back" | "go back" | "up" | "backbutton"
        )
        || has_underscore_token(tail, "back")
        || has_underscore_token(tail, "navigate_up")
        || has_underscore_token(tail, "backbutton")
    {
        return Some("back".to_string());
    }
    if matches!(
        lower_label.as_str(),
        "close" | "dismiss" | "cancel" | "clear"
    ) || has_underscore_token(tail, "close")
        || has_underscore_token(tail, "dismiss")
    {
        return Some("close".to_string());
    }
    if matches!(
        lower_label.as_str(),
        "menu" | "open navigation drawer" | "navigation drawer" | "drawer"
    ) || has_underscore_token(tail, "menu")
        || has_underscore_token(tail, "drawer")
    {
        return Some("menu".to_string());
    }
    if lower_label == "share" || has_underscore_token(tail, "share") {
        return Some("share".to_string());
    }
    if matches!(lower_label.as_str(), "more" | "more options" | "overflow")
        || has_underscore_token(tail, "more")
        || has_underscore_token(tail, "overflow")
    {
        return Some("more".to_string());
    }
    if lower_label == "settings" || has_underscore_token(tail, "settings") {
        return Some("settings".to_string());
    }
    if matches!(lower_label.as_str(), "filter" | "filters" | "sort")
        || has_underscore_token(tail, "filter")
    {
        return Some("filter".to_string());
    }
    if matches!(lower_label.as_str(), "add" | "new" | "create" | "compose")
        || has_underscore_token(tail, "add")
        || has_underscore_token(tail, "compose")
    {
        return Some("add".to_string());
    }
    if !tail.is_empty() && !GENERIC_HEADER_RIDS.contains(&tail) {
        let tok = sanitize_token(tail, TOKEN_MAX_CHARS);
        if !tok.is_empty() && !GENERIC_HEADER_RIDS.contains(&tok.as_str()) {
            return Some(tok);
        }
    }
    None
}

fn action_control_role(el: &GeomElement) -> Option<&'static str> {
    if el.password || is_password_cls(&el.cls_lower) {
        return Some("password");
    }
    if is_search_cls(&el.cls_lower) {
        return Some("search");
    }
    if is_input_cls(&el.cls_lower) {
        return Some("input");
    }
    if matches_class_suffix(&el.cls_lower, SWITCH_CLS_SUFFIXES) {
        return Some("switch");
    }
    if matches_class_suffix(&el.cls_lower, CHECKBOX_CLS_SUFFIXES) {
        return Some("checkbox");
    }
    if matches_class_suffix(&el.cls_lower, RADIO_CLS_SUFFIXES) {
        return Some("radio");
    }
    if matches_class_suffix(&el.cls_lower, SLIDER_CLS_SUFFIXES) {
        return Some("slider");
    }
    if matches_class_suffix(&el.cls_lower, PICKER_CLS_SUFFIXES) {
        return Some("picker");
    }
    None
}

fn assemble_layout(h: &[String], f: &[String], a: &[String]) -> String {
    let bands: [(&str, &[String]); 3] = [("h", h), ("f", f), ("a", a)];
    let mut out = String::from(CHROME_FINGERPRINT_VERSION);
    let mut any_band = false;
    for (name, tokens) in bands {
        if tokens.is_empty() {
            continue;
        }
        let mut band_str = String::new();
        for tok in tokens {
            let next_len = if band_str.is_empty() {
                name.len() + 1 + tok.len()
            } else {
                band_str.len() + 1 + tok.len()
            };
            if out.len() + 1 + next_len > LAYOUT_MAX_CHARS {
                break;
            }
            if band_str.is_empty() {
                band_str.push_str(name);
                band_str.push('=');
            } else {
                band_str.push(',');
            }
            band_str.push_str(tok);
        }
        if !band_str.is_empty() {
            out.push('|');
            out.push_str(&band_str);
            any_band = true;
        }
    }
    if any_band {
        out
    } else {
        EMPTY_CHROME_LAYOUT.to_string()
    }
}

fn resolve_fingerprint_height(input: &FingerprintInput) -> f64 {
    if let Some(size) = input.size {
        if size.height.is_finite() && size.height > 0.0 {
            return size.height;
        }
    }
    let mut max_bottom = 0.0f64;
    for el in &input.elements {
        let [x, y, w, h] = el.frame;
        if x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 {
            let bottom = y + h;
            if bottom > max_bottom {
                max_bottom = bottom;
            }
        }
    }
    max_bottom
}

fn extract_chrome_title(
    valid: &[GeomElement],
    in_scroll: &[bool],
    inside_bottom_bar: &[bool],
    bottom_bar_flags: &[bool],
    header_bars: &[usize],
    screen_height: f64,
) -> String {
    let mut tier1: Vec<(usize, String)> = Vec::new();
    let mut tier2: Vec<(usize, String)> = Vec::new();
    for (idx, g) in valid.iter().enumerate() {
        if in_scroll[idx] || inside_bottom_bar[idx] || bottom_bar_flags[idx] {
            continue;
        }
        let candidate = sanitize_screen_title(Some(&g.label));
        if candidate.is_empty() {
            continue;
        }

        if g.y <= 0.35 * screen_height {
            let explicit_cls = is_explicit_header_cls(&g.cls_lower);
            let explicit_rid = !g.clean_tail.is_empty() && is_explicit_title_rid(&g.clean_tail);
            let static_in_header_bar = matches_class_suffix(&g.cls_lower, STATIC_TEXT_CLS_SUFFIXES)
                && is_inside_any(idx, valid, header_bars);
            if explicit_cls || explicit_rid || static_in_header_bar {
                tier1.push((idx, candidate));
                continue;
            }
        }

        if g.y <= 0.22 * screen_height
            && g.y2 > 0.04 * screen_height
            && !g.interactive
            && !g.password
            && matches_class_suffix(&g.cls_lower, STATIC_TEXT_CLS_SUFFIXES)
            && !matches_class_suffix(&g.cls_lower, TAB_CLS_SUFFIXES)
            && !matches_class_suffix(&g.cls_lower, BUTTON_CLS_SUFFIXES)
            && !is_input_cls(&g.cls_lower)
        {
            tier2.push((idx, candidate));
        }
    }

    let order = |a: &(usize, String), b: &(usize, String)| {
        valid[a.0]
            .y
            .total_cmp(&valid[b.0].y)
            .then_with(|| valid[a.0].x.total_cmp(&valid[b.0].x))
    };
    tier1.sort_by(order);
    tier2.sort_by(order);
    tier1
        .into_iter()
        .next()
        .or_else(|| tier2.into_iter().next())
        .map_or_else(String::new, |(_, t)| t)
}

fn extract_header_tokens(
    valid: &[GeomElement],
    in_scroll: &[bool],
    screen_height: f64,
) -> Vec<String> {
    let mut h_set = BTreeSet::new();
    for (idx, g) in valid.iter().enumerate() {
        if g.cy > 0.16 * screen_height || in_scroll[idx] || is_header_bar_element(g) {
            continue;
        }
        if !g.interactive && !matches_class_suffix(&g.cls_lower, HEADER_CONTROL_CLS_SUFFIXES) {
            continue;
        }
        if let Some(role) = header_role(g) {
            h_set.insert(role);
        }
    }
    h_set.into_iter().take(HEADER_MAX_TOKENS).collect()
}

fn extract_footer_tokens(
    valid: &[GeomElement],
    in_scroll: &[bool],
    inside_bottom_bar: &[bool],
    bottom_bar_flags: &[bool],
    screen_height: f64,
) -> Vec<String> {
    let footer_candidates: Vec<usize> = valid
        .iter()
        .enumerate()
        .filter_map(|(idx, g)| {
            if bottom_bar_flags[idx] {
                return None;
            }
            let keep = if inside_bottom_bar[idx] {
                g.interactive || matches_class_suffix(&g.cls_lower, TAB_OR_TEXT_CLS_SUFFIXES)
            } else {
                !in_scroll[idx]
                    && g.cy >= 0.82 * screen_height
                    && (g.interactive
                        || matches_class_suffix(&g.cls_lower, TAB_OR_BTN_CLS_SUFFIXES))
            };
            keep.then_some(idx)
        })
        .collect();

    let mut f_set = BTreeSet::new();
    for &idx in &footer_candidates {
        let g = &valid[idx];
        if g.label.is_empty() {
            if g.interactive || matches_class_suffix(&g.cls_lower, TAB_OR_BTN_CLS_SUFFIXES) {
                if has_smaller_labeled_child(idx, valid, &footer_candidates) {
                    continue;
                }
                if !g.clean_tail.is_empty() && !GENERIC_CHROME_RIDS.contains(&g.clean_tail.as_str())
                {
                    let tok = sanitize_token(&g.clean_tail, TOKEN_MAX_CHARS);
                    if !tok.is_empty() && !GENERIC_CHROME_RIDS.contains(&tok.as_str()) {
                        f_set.insert(tok);
                    }
                }
            }
        } else {
            if contains_pii_or_secret(&g.label) {
                continue;
            }
            let tok = sanitize_token(strip_trailing_badge(&g.label), TOKEN_MAX_CHARS);
            if !tok.is_empty() {
                f_set.insert(tok);
            }
        }
    }
    f_set.into_iter().take(FOOTER_MAX_TOKENS).collect()
}

fn extract_action_tokens(
    valid: &[GeomElement],
    in_scroll: &[bool],
    inside_bottom_bar: &[bool],
    bottom_bar_flags: &[bool],
    scroll_container_flags: &[bool],
    screen_height: f64,
) -> Vec<String> {
    let action_candidates: Vec<usize> = valid
        .iter()
        .enumerate()
        .filter_map(|(idx, g)| {
            let keep = g.cy > 0.16 * screen_height
                && g.cy < 0.82 * screen_height
                && !in_scroll[idx]
                && !inside_bottom_bar[idx]
                && !bottom_bar_flags[idx]
                && !is_header_bar_element(g);
            keep.then_some(idx)
        })
        .collect();
    let labeled_action_controls: Vec<usize> = action_candidates
        .iter()
        .copied()
        .filter(|&idx| {
            let g = &valid[idx];
            !g.label.is_empty()
                && (matches_class_suffix(&g.cls_lower, BUTTON_CLS_SUFFIXES) || g.interactive)
        })
        .collect();

    let mut a_set = BTreeSet::new();
    for &idx in &action_candidates {
        let g = &valid[idx];
        if let Some(role) = action_control_role(g) {
            a_set.insert(role.to_string());
            continue;
        }
        if scroll_container_flags[idx] {
            continue;
        }
        if !matches_class_suffix(&g.cls_lower, BUTTON_CLS_SUFFIXES) && !g.interactive {
            continue;
        }
        if g.label.is_empty() {
            if has_smaller_labeled_child(idx, valid, &labeled_action_controls) {
                continue;
            }
            if !g.clean_tail.is_empty() && !GENERIC_CHROME_RIDS.contains(&g.clean_tail.as_str()) {
                let tok = sanitize_token(&g.clean_tail, BTN_TOKEN_MAX_CHARS);
                if !tok.is_empty() && !GENERIC_CHROME_RIDS.contains(&tok.as_str()) {
                    a_set.insert(format!("{BTN_PREFIX}{tok}"));
                }
            }
        } else {
            if contains_pii_or_secret(&g.label) {
                continue;
            }
            let words = g
                .label
                .split(is_js_whitespace)
                .filter(|s| !s.is_empty())
                .count();
            if g.label.chars().count() > 24 || words > 3 {
                continue;
            }
            let tok = sanitize_token(&g.label, BTN_TOKEN_MAX_CHARS);
            if !tok.is_empty() {
                a_set.insert(format!("{BTN_PREFIX}{tok}"));
            }
        }
    }
    a_set.into_iter().take(ACTION_MAX_TOKENS).collect()
}

fn collect_valid_geom_elements(
    elements: &[FingerprintElement],
    screen_height: f64,
) -> Vec<GeomElement> {
    let mut valid = Vec::with_capacity(elements.len());
    for el in elements {
        let [x, y, w, h] = el.frame;
        if !x.is_finite()
            || !y.is_finite()
            || !w.is_finite()
            || !h.is_finite()
            || w <= 0.0
            || h <= 0.0
        {
            continue;
        }
        let text = collapse_text(el.text.as_deref());
        let desc = collapse_text(el.desc.as_deref());
        let cls_lower = trim_js_whitespace(&el.cls).to_ascii_lowercase();
        let geom = GeomElement {
            cls_lower,
            raw_tail: raw_rid_tail(el.id.as_deref()),
            clean_tail: rid_tail(el.id.as_deref()),
            x,
            y,
            h,
            x2: x + w,
            y2: y + h,
            cx: x + w / 2.0,
            cy: y + h / 2.0,
            area: w * h,
            label: if text.is_empty() { desc } else { text },
            interactive: el.interactive == Some(true),
            scrollable: el.scrollable == Some(true),
            password: el.password == Some(true),
        };
        if !is_excluded(&geom, screen_height) {
            valid.push(geom);
        }
    }
    valid
}

/// Computes the canonical `chrome:v1` stable-chrome fingerprint (title, layout, key) for a screen.
///
/// Mirrors `stableChromeFingerprint` in `public/packages/local/src/screen-fingerprint.ts` byte for byte.
#[must_use]
pub fn stable_chrome_fingerprint(input: &FingerprintInput) -> StableChromeFingerprint {
    let screen_height = resolve_fingerprint_height(input);
    if !screen_height.is_finite() || screen_height <= 0.0 {
        let layout = EMPTY_CHROME_LAYOUT.to_string();
        let key = app_map_key(&input.app, "", &layout);
        return StableChromeFingerprint {
            title: String::new(),
            layout,
            key,
        };
    }

    let valid = collect_valid_geom_elements(&input.elements, screen_height);

    let mut bottom_bars = Vec::new();
    let mut bottom_bar_flags = vec![false; valid.len()];
    let mut scroll_containers = Vec::new();
    let mut scroll_container_flags = vec![false; valid.len()];

    for (idx, geom) in valid.iter().enumerate() {
        let is_nav = is_nav_tab_bar_element(geom);
        if is_nav && geom.h <= 0.2 * screen_height && geom.cy >= 0.78 * screen_height {
            bottom_bars.push(idx);
            bottom_bar_flags[idx] = true;
        }
        if (geom.scrollable || is_scroll_cls(&geom.cls_lower))
            && geom.h >= 0.15 * screen_height
            && !is_nav
        {
            scroll_containers.push(idx);
            scroll_container_flags[idx] = true;
        }
    }

    let mut in_scroll = vec![false; valid.len()];
    let mut inside_bottom_bar = vec![false; valid.len()];
    let mut header_bars = Vec::new();
    for idx in 0..valid.len() {
        in_scroll[idx] = is_inside_any(idx, &valid, &scroll_containers);
        inside_bottom_bar[idx] = is_inside_any(idx, &valid, &bottom_bars);
        if is_header_bar_element(&valid[idx])
            && valid[idx].y <= 0.35 * screen_height
            && !in_scroll[idx]
        {
            header_bars.push(idx);
        }
    }

    let title = extract_chrome_title(
        &valid,
        &in_scroll,
        &inside_bottom_bar,
        &bottom_bar_flags,
        &header_bars,
        screen_height,
    );
    let h_tokens = extract_header_tokens(&valid, &in_scroll, screen_height);
    let f_tokens = extract_footer_tokens(
        &valid,
        &in_scroll,
        &inside_bottom_bar,
        &bottom_bar_flags,
        screen_height,
    );
    let a_tokens = extract_action_tokens(
        &valid,
        &in_scroll,
        &inside_bottom_bar,
        &bottom_bar_flags,
        &scroll_container_flags,
        screen_height,
    );
    let layout = assemble_layout(&h_tokens, &f_tokens, &a_tokens);
    let key = app_map_key(&input.app, &title, &layout);
    StableChromeFingerprint { title, layout, key }
}

fn contains_formatted_flag(line: &str, flag: &str) -> bool {
    let bytes = line.as_bytes();
    let mut offset = 0usize;
    while let Some(rel) = line[offset..].find(flag) {
        let start = offset + rel;
        let end = start + flag.len();
        let left_ok = start > 0 && bytes[start - 1].is_ascii_whitespace();
        let right_ok = end == bytes.len() || !is_js_word_byte(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        offset = start + 1;
    }
    false
}

fn parse_formatted_chrome_flags(screen: &SnapshotScreen) -> Option<Vec<(bool, bool)>> {
    let formatted = screen.formatted.as_deref()?;
    let mut lines = formatted.lines();
    let first = lines.next()?;
    let mut node_lines: Vec<&str> = Vec::with_capacity(screen.elements.len());
    if !first.starts_with("Text escapes: ") {
        node_lines.push(first);
    }
    node_lines.extend(lines);
    if node_lines.len() != screen.elements.len() {
        return None;
    }
    Some(
        node_lines
            .into_iter()
            .map(|line| {
                (
                    contains_formatted_flag(line, "scrollable=true"),
                    contains_formatted_flag(line, "password=true"),
                )
            })
            .collect(),
    )
}

/// Fingerprints a live [`SnapshotScreen`] into an [`AppMapScreen`] node using canonical `chrome:v1`.
#[must_use]
pub fn fingerprint_snapshot(screen: &SnapshotScreen) -> AppMapScreen {
    let app = screen
        .app
        .as_deref()
        .map(trim_js_whitespace)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_string();

    let native_flags = parse_formatted_interactivity(screen);
    let chrome_flags = parse_formatted_chrome_flags(screen);
    let elements = screen
        .elements
        .iter()
        .enumerate()
        .map(|(idx, el)| {
            let interactive =
                el.clickable || is_snapshot_element_interactive(el, idx, native_flags.as_deref());
            let (scrollable, password) = chrome_flags
                .as_deref()
                .and_then(|flags| flags.get(idx).copied())
                .unwrap_or((false, false));
            FingerprintElement {
                cls: el.class.clone(),
                id: el.id.clone(),
                text: el.text.clone(),
                desc: el.desc.clone(),
                frame: [
                    f64::from(el.frame[0]),
                    f64::from(el.frame[1]),
                    f64::from(el.frame[2]),
                    f64::from(el.frame[3]),
                ],
                interactive: Some(interactive),
                scrollable: scrollable.then_some(true),
                password: password.then_some(true),
            }
        })
        .collect();

    let fp = stable_chrome_fingerprint(&FingerprintInput {
        app: app.clone(),
        size: screen.size.map(|s| FingerprintSize {
            width: f64::from(s.width),
            height: f64::from(s.height),
        }),
        elements,
    });
    let controls = extract_screen_controls(screen);

    AppMapScreen {
        key: fp.key,
        app,
        title: fp.title,
        layout: fp.layout,
        controls,
    }
}

pub(crate) fn is_scroll_or_page_container(el: &InteractElement, screen: &SnapshotScreen) -> bool {
    let lower = el.class.to_ascii_lowercase();
    if lower.contains("scrollview")
        || lower.contains("recyclerview")
        || lower.contains("listview")
        || lower.contains("gridview")
        || lower.contains("viewpager")
        || lower.contains("webview")
    {
        return true;
    }
    let has_own_label = el
        .text
        .as_deref()
        .is_some_and(|t| !trim_js_whitespace(t).is_empty())
        || el
            .desc
            .as_deref()
            .is_some_and(|d| !trim_js_whitespace(d).is_empty());
    if !has_own_label {
        if let Some(size) = screen.size {
            let max_h = i64::from(size.height.max(1));
            if i64::from(el.frame[3]) * 100 >= max_h * 55 {
                return true;
            }
        }
    }
    false
}

pub(crate) fn frame_contains(outer: [i32; 4], inner: [i32; 4]) -> bool {
    if outer[2] <= 0 || outer[3] <= 0 || inner[2] <= 0 || inner[3] <= 0 {
        return false;
    }
    let ox1 = i64::from(outer[0]);
    let oy1 = i64::from(outer[1]);
    let ox2 = ox1 + i64::from(outer[2]);
    let oy2 = oy1 + i64::from(outer[3]);
    let ix1 = i64::from(inner[0]);
    let iy1 = i64::from(inner[1]);
    let ix2 = ix1 + i64::from(inner[2]);
    let iy2 = iy1 + i64::from(inner[3]);
    ix1 >= ox1 - 2 && iy1 >= oy1 - 2 && ix2 <= ox2 + 2 && iy2 <= oy2 + 2
}

pub(crate) fn own_element_label(el: &InteractElement) -> Option<String> {
    let raw = el
        .text
        .as_deref()
        .map(trim_js_whitespace)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            el.desc
                .as_deref()
                .map(trim_js_whitespace)
                .filter(|s| !s.is_empty())
        })?;
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut = app_map_label(&collapsed);
    if cut.is_empty() {
        None
    } else {
        Some(cut)
    }
}

/// Resolves a semantic control label for element `idx`: uses the element's own `text`/`desc`
/// when present, or falls back to the primary title/text child contained inside a clickable
/// row container (the standard Android `RecyclerView` / `LinearLayout` row pattern).
pub(crate) fn effective_control_label(screen: &SnapshotScreen, idx: usize) -> Option<String> {
    let el = screen.elements.get(idx)?;
    if let Some(own) = own_element_label(el) {
        return Some(own);
    }
    if is_scroll_or_page_container(el, screen) {
        return None;
    }

    let mut fallback: Option<String> = None;
    for child in &screen.elements[idx + 1..] {
        if !frame_contains(el.frame, child.frame) {
            break;
        }
        let Some(lbl) = own_element_label(child) else {
            continue;
        };
        let is_title_id = child.id.as_deref().is_some_and(|raw| {
            let lower = raw.to_ascii_lowercase();
            lower.ends_with(":id/title") || lower.ends_with("_title") || lower.ends_with("/title")
        });
        if is_title_id {
            return Some(lbl);
        }
        if fallback.is_none() {
            fallback = Some(lbl);
        }
    }
    fallback
}

fn extract_screen_controls(screen: &SnapshotScreen) -> Vec<String> {
    let native_flags = parse_formatted_interactivity(screen);
    let mut controls: Vec<String> = Vec::new();
    for (idx, el) in screen.elements.iter().enumerate() {
        if !is_snapshot_element_interactive(el, idx, native_flags.as_deref()) {
            continue;
        }
        if is_scroll_or_page_container(el, screen) {
            continue;
        }
        let Some(cut) = effective_control_label(screen, idx) else {
            continue;
        };
        if !cut.is_empty() && !controls.contains(&cut) {
            controls.push(cut);
            if controls.len() >= APP_MAP_CONTROLS_MAX {
                break;
            }
        }
    }
    controls
}

/// Executes a parsed [`MapAction`] subcommand (`show`, `route`, `validate`, `sanitize`, `record`).
///
/// # Errors
///
/// Returns [`CliError`] on I/O, JSON parsing, validation setup, or live device errors.
pub fn run_map(global: &GlobalOptions, action: &MapAction) -> Result<CommandOutput, CliError> {
    match action {
        MapAction::Show { input, format } => run_map_show(global, input, *format),
        MapAction::Route {
            input,
            to,
            app,
            from_title,
            max_depth,
        } => run_map_route(input, to, app.as_deref(), from_title.as_deref(), *max_depth),
        MapAction::Validate { input, strict } => run_map_validate(input, *strict),
        MapAction::Sanitize {
            in_path,
            out_path,
            in_place,
            drop_points,
        } => run_map_sanitize(
            in_path,
            out_path.as_deref(),
            *in_place,
            *drop_points,
            global.output_format() == OutputFormat::Json,
        ),
        MapAction::Record {
            out_path,
            steps,
            interval_ms,
            sanitize,
        } => run_map_record(global, out_path.as_deref(), *steps, *interval_ms, *sanitize),
    }
}

fn run_map_show(
    global: &GlobalOptions,
    input: &MapInput,
    format_override: Option<MapShowFormat>,
) -> Result<CommandOutput, CliError> {
    let map = load_map_input(input)?;
    let fmt = format_override.unwrap_or(match global.output_format() {
        OutputFormat::Compact => MapShowFormat::Compact,
        OutputFormat::Markdown => MapShowFormat::Markdown,
        OutputFormat::Json => MapShowFormat::Json,
    });

    let text = match fmt {
        MapShowFormat::Compact => format_map_compact(&map),
        MapShowFormat::Markdown => format_map_markdown(&map),
        MapShowFormat::Mermaid => format_map_mermaid(&map),
        MapShowFormat::Json => serde_json::to_string_pretty(&map).unwrap_or_default(),
    };

    let mut payload = serde_json::Map::new();
    payload.insert("format".to_string(), json!(fmt.as_str()));
    payload.insert("screenCount".to_string(), json!(map.screens.len()));
    payload.insert("edgeCount".to_string(), json!(map.edges.len()));
    if fmt == MapShowFormat::Mermaid {
        payload.insert("mermaid".to_string(), json!(text));
    }
    payload.insert(
        "map".to_string(),
        serde_json::to_value(&map).unwrap_or(Value::Null),
    );
    Ok(CommandOutput::ok(text, Value::Object(payload)))
}

fn run_map_route(
    input: &MapInput,
    to: &str,
    app_arg: Option<&str>,
    from_title: Option<&str>,
    max_depth: Option<usize>,
) -> Result<CommandOutput, CliError> {
    let map = load_map_input(input)?;
    let resolved_app = resolve_route_app(&map, app_arg)?;

    let query = AppMapRouteQuery {
        target: to.to_string(),
        app: resolved_app.clone(),
        from_title: from_title.map(ToString::to_string),
        app_names: Vec::new(),
        max_depth,
    };

    if let Some(steps) = resolve_map_route(&map, &query) {
        let text = steps.join(" -> ");
        Ok(CommandOutput::ok(
            text,
            json!({
                "found": true,
                "app": resolved_app,
                "target": to,
                "fromTitle": from_title,
                "length": steps.len(),
                "steps": steps,
            }),
        ))
    } else {
        Ok(CommandOutput::ok(
            format!("no route found to \"{to}\" in {resolved_app}"),
            json!({
                "found": false,
                "app": resolved_app,
                "target": to,
                "fromTitle": from_title,
                "length": 0,
                "steps": [],
            }),
        )
        .with_exit_code(EXIT_RUNTIME))
    }
}

fn resolve_route_app(map: &AppMap, explicit: Option<&str>) -> Result<String, CliError> {
    if let Some(raw) = explicit {
        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();
        let has_exact = map
            .screens
            .iter()
            .any(|s| s.app.trim().to_ascii_lowercase() == lower);
        if has_exact {
            return Ok(trimmed.to_string());
        }
        let platform = if map.platform.eq_ignore_ascii_case("ios") {
            Platform::Ios
        } else {
            Platform::Android
        };
        let aliased = resolve_app_target(trimmed, platform);
        if map
            .screens
            .iter()
            .any(|s| s.app.trim().eq_ignore_ascii_case(&aliased))
        {
            return Ok(aliased);
        }
        return Ok(trimmed.to_string());
    }

    if let Some(primary) = map.app.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(primary.to_string());
    }
    if let Some(unique) = infer_unique_app(map) {
        return Ok(unique);
    }
    Err(CliError::bad_request(
        "bad_request",
        "map has zero or multiple apps; pass --app <app>",
    ))
}

fn infer_unique_app(map: &AppMap) -> Option<String> {
    let mut found: Option<String> = None;
    for screen in &map.screens {
        let trimmed = screen.app.trim();
        if trimmed.is_empty() {
            continue;
        }
        match &found {
            None => found = Some(trimmed.to_string()),
            Some(existing) if existing.eq_ignore_ascii_case(trimmed) => {}
            Some(_) => return None,
        }
    }
    found
}

fn run_map_validate(input: &MapInput, strict: bool) -> Result<CommandOutput, CliError> {
    let raw_value = load_raw_json_input(input)?;
    let report = validate_app_map_json(&raw_value, strict);
    Ok(validation_report_output(&report))
}

fn validation_report_output(report: &ValidationReport) -> CommandOutput {
    if report.valid {
        let mode = if report.strict { "strict" } else { "standard" };
        CommandOutput::ok(
            format!(
                "ok: valid app map ({mode}, {} screens, {} edges)",
                report.screen_count, report.edge_count
            ),
            serde_json::to_value(report).unwrap_or_else(|_| json!({ "valid": true })),
        )
    } else {
        let mut text = String::new();
        for (idx, err) in report.errors.iter().enumerate() {
            if idx > 0 {
                text.push('\n');
            }
            let _ = write!(text, "error [{}] {}: {}", err.code, err.path, err.message);
        }
        CommandOutput::ok(
            text,
            serde_json::to_value(report).unwrap_or_else(|_| json!({ "valid": false })),
        )
        .with_exit_code(EXIT_RUNTIME)
    }
}

fn run_map_sanitize(
    in_path: &str,
    out_path: Option<&str>,
    in_place: bool,
    drop_points: bool,
    json_mode: bool,
) -> Result<CommandOutput, CliError> {
    let mut map = load_map_from_path(Path::new(in_path), false)?;
    let stats = sanitize_app_map(&mut map, drop_points);
    let target = if in_place { Some(in_path) } else { out_path };

    if let Some(dest) = target {
        write_json_atomic(Path::new(dest), &map)?;
        let text = format!(
            "ok: sanitized app map -> {dest} ({} screens, {} edges, {} redactions, {} dropped point edges)",
            map.screens.len(),
            map.edges.len(),
            stats.redactions,
            stats.dropped_point_edges
        );
        Ok(CommandOutput::ok(
            text,
            json!({
                "path": dest,
                "sanitized": true,
                "screenCount": map.screens.len(),
                "edgeCount": map.edges.len(),
                "stats": stats,
                "map": map,
            }),
        ))
    } else {
        let pretty = serde_json::to_string_pretty(&map).map_err(|err| {
            CliError::runtime(
                "serialize_error",
                format!("failed to encode app map: {err}"),
            )
        })?;
        let payload = if json_mode {
            json!({
                "sanitized": true,
                "screenCount": map.screens.len(),
                "edgeCount": map.edges.len(),
                "stats": stats,
                "map": map,
            })
        } else {
            serde_json::to_value(&map).unwrap_or(Value::Null)
        };
        Ok(CommandOutput::ok(pretty, payload))
    }
}

fn run_map_record(
    global: &GlobalOptions,
    out_path: Option<&str>,
    steps: usize,
    interval_ms: u64,
    sanitize: bool,
) -> Result<CommandOutput, CliError> {
    if global.cloud {
        return with_cloud_engine(global, |engine, _| {
            execute_map_record(engine, global, out_path, steps, interval_ms, sanitize)
        });
    }

    with_local_engine(global, |engine, _| {
        execute_map_record(engine, global, out_path, steps, interval_ms, sanitize)
    })
}

fn execute_map_record<B: InteractBackend>(
    engine: &mut InteractEngine<B>,
    global: &GlobalOptions,
    out_path: Option<&str>,
    steps: usize,
    interval_ms: u64,
    sanitize: bool,
) -> Result<CommandOutput, CliError> {
    let mut map = record_live_map(
        engine,
        steps,
        Duration::from_millis(interval_ms),
        out_path.map(Path::new),
        sanitize,
    )?;
    let sanitize_stats = if sanitize {
        Some(sanitize_app_map(&mut map, true))
    } else {
        None
    };
    if let Some(dest) = out_path {
        write_json_atomic(Path::new(dest), &map)?;
    }

    let text = match (out_path, global.output_format()) {
        (Some(dest), OutputFormat::Compact) => format!(
            "ok: recorded {} screens and {} edges -> {dest}",
            map.screens.len(),
            map.edges.len()
        ),
        (_, OutputFormat::Markdown) => format_map_markdown(&map),
        (_, OutputFormat::Compact | OutputFormat::Json) => format_map_compact(&map),
    };

    let mut payload = json!({
        "path": out_path,
        "steps": steps,
        "intervalMs": interval_ms,
        "sanitized": map.sanitized,
        "sanitizeStats": sanitize_stats,
        "screenCount": map.screens.len(),
        "edgeCount": map.edges.len(),
        "map": map,
    });
    if global.cloud {
        if let Value::Object(obj) = &mut payload {
            obj.insert("mode".to_string(), json!("cloud"));
        }
    }

    Ok(CommandOutput::ok(text, payload))
}

/// Polls `engine` for `steps` snapshots separated by `interval`, recording unique screens and
/// inferred transitions into an [`AppMap`].
///
/// When `flush_out` is provided, writes an atomic checkpoint to that path whenever a new screen
/// or transition is recorded so interrupting early leaves a valid `app-map.json` on disk.
///
/// # Errors
///
/// Returns [`CliError`] on driver snapshot or filesystem write errors.
pub fn record_live_map<B: InteractBackend>(
    engine: &mut InteractEngine<B>,
    steps: usize,
    interval: Duration,
    flush_out: Option<&Path>,
    sanitize_on_flush: bool,
) -> Result<AppMap, CliError> {
    let platform = match engine.platform() {
        Platform::Android => "android",
        Platform::Ios => "ios",
    };
    let mut map = AppMap {
        schema_version: APP_MAP_SCHEMA_VERSION,
        app: None,
        platform: platform.to_string(),
        sanitized: false,
        session_id: None,
        screens: Vec::new(),
        edges: Vec::new(),
    };
    let mut screen_idx: HashMap<String, usize> = HashMap::new();
    let mut edge_idx: HashMap<(String, String, String, String, String), usize> = HashMap::new();
    let mut prev_screen: Option<AppMapScreen> = None;

    for step in 0..steps {
        if step > 0 && !interval.is_zero() {
            thread::sleep(interval);
        }
        let snap = engine.state().map_err(map_interact_error)?;
        let fp = fingerprint_snapshot(&snap);
        let mut changed = false;

        if map.app.is_none() && fp.app != "unknown" {
            map.app = Some(fp.app.clone());
        }

        if let Some(&idx) = screen_idx.get(&fp.key) {
            let existing = &mut map.screens[idx];
            for ctrl in &fp.controls {
                if existing.controls.len() >= APP_MAP_CONTROLS_MAX {
                    break;
                }
                if !existing.controls.contains(ctrl) {
                    existing.controls.push(ctrl.clone());
                    changed = true;
                }
            }
        } else if map.screens.len() < APP_MAP_SCREENS_MAX {
            screen_idx.insert(fp.key.clone(), map.screens.len());
            map.screens.push(fp.clone());
            changed = true;
        }

        if let Some(prev) = &prev_screen {
            if prev.key != fp.key
                && screen_idx.contains_key(&prev.key)
                && screen_idx.contains_key(&fp.key)
            {
                let action = infer_transition_action(prev, &fp);
                let dedup = (
                    prev.key.clone(),
                    action.verb.clone(),
                    action.kind.clone(),
                    action.value.clone(),
                    fp.key.clone(),
                );
                if let Some(&idx) = edge_idx.get(&dedup) {
                    map.edges[idx].count = map.edges[idx].count.saturating_add(1);
                    changed = true;
                } else if map.edges.len() < APP_MAP_EDGES_MAX {
                    edge_idx.insert(dedup, map.edges.len());
                    map.edges.push(AppMapEdge {
                        from: prev.key.clone(),
                        app: prev.app.clone(),
                        action,
                        to: fp.key.clone(),
                        count: 1,
                    });
                    changed = true;
                }
            }
        }

        prev_screen = Some(fp);

        if changed {
            if let Some(path) = flush_out {
                let mut to_write = map.clone();
                if sanitize_on_flush {
                    let _ = sanitize_app_map(&mut to_write, true);
                }
                write_json_atomic(path, &to_write)?;
            }
        }
    }

    Ok(map)
}

fn infer_transition_action(prev: &AppMapScreen, curr: &AppMapScreen) -> AppMapAction {
    let curr_title_norm = map_name(&curr.title);
    if !curr_title_norm.is_empty() {
        if let Some(matched) = prev
            .controls
            .iter()
            .find(|c| map_name(c) == curr_title_norm)
        {
            return AppMapAction {
                verb: "step".to_string(),
                kind: "label".to_string(),
                value: matched.clone(),
            };
        }
    }
    if !curr.app.eq_ignore_ascii_case(&prev.app) && !curr.app.trim().is_empty() {
        return AppMapAction {
            verb: "open_app".to_string(),
            kind: "res".to_string(),
            value: app_map_label(&curr.app),
        };
    }
    if !curr.title.trim().is_empty() {
        return AppMapAction {
            verb: "step".to_string(),
            kind: "label".to_string(),
            value: app_map_label(&curr.title),
        };
    }
    AppMapAction {
        verb: "step".to_string(),
        kind: "point".to_string(),
        value: String::new(),
    }
}

/// Loads an [`AppMap`] from a [`MapInput`] (either a regular JSON file or an inline JSON value).
///
/// # Errors
///
/// Returns [`CliError`] if the path is disallowed, unreadable, too large, or malformed JSON.
pub fn load_map_input(input: &MapInput) -> Result<AppMap, CliError> {
    match input {
        MapInput::Path {
            path,
            require_json_ext,
        } => load_map_from_path(Path::new(path), *require_json_ext),
        MapInput::Inline(val) => serde_json::from_value(val.clone()).map_err(|err| {
            CliError::bad_request(
                "invalid_map",
                format!(
                    "invalid inline app-map JSON: {}",
                    sanitize_serde_error(&err)
                ),
            )
        }),
    }
}

fn load_raw_json_input(input: &MapInput) -> Result<Value, CliError> {
    match input {
        MapInput::Path {
            path,
            require_json_ext,
        } => {
            let raw = read_safe_json_file(Path::new(path), *require_json_ext)?;
            serde_json::from_str(&raw).map_err(|err| {
                CliError::runtime(
                    "invalid_json",
                    format!(
                        "failed to parse JSON {path}: {}",
                        sanitize_serde_error(&err)
                    ),
                )
            })
        }
        MapInput::Inline(val) => Ok(val.clone()),
    }
}

/// Reads and deserializes an [`AppMap`] from `path`, refusing symlinks and non-regular files.
///
/// # Errors
///
/// Returns [`CliError`] on disallowed path, size limit violation, I/O error, or invalid JSON.
pub fn load_map_from_path(path: &Path, require_json_ext: bool) -> Result<AppMap, CliError> {
    let raw = read_safe_json_file(path, require_json_ext)?;
    serde_json::from_str(&raw).map_err(|err| {
        CliError::bad_request(
            "invalid_map",
            format!(
                "invalid app-map JSON in {}: {}",
                path.display(),
                sanitize_serde_error(&err)
            ),
        )
    })
}

/// Reads UTF-8 text from a regular, non-symlink file capped at [`MAX_MAP_FILE_BYTES`].
///
/// # Errors
///
/// Returns [`CliError`] on invalid extension, symlink, non-regular file, size cap, or I/O error.
pub fn read_safe_json_file(path: &Path, require_json_ext: bool) -> Result<String, CliError> {
    if require_json_ext {
        let is_json = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
        if !is_json {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!("path must end with .json: {}", path.display()),
            ));
        }
    }

    let meta = fs::symlink_metadata(path).map_err(|err| {
        CliError::runtime(
            "io_error",
            format!("failed to read {}: {err}", path.display()),
        )
    })?;
    if meta.file_type().is_symlink() {
        return Err(CliError::bad_request(
            "unsafe_path",
            format!("refusing symbolic link: {}", path.display()),
        ));
    }
    if !meta.is_file() {
        return Err(CliError::bad_request(
            "unsafe_path",
            format!("path is not a regular file: {}", path.display()),
        ));
    }
    if meta.len() > MAX_MAP_FILE_BYTES {
        return Err(CliError::bad_request(
            "file_too_large",
            format!(
                "file exceeds {} byte limit: {}",
                MAX_MAP_FILE_BYTES,
                path.display()
            ),
        ));
    }

    fs::read_to_string(path).map_err(|err| {
        CliError::runtime(
            "io_error",
            format!("failed to read {}: {err}", path.display()),
        )
    })
}

/// Atomically writes `value` as pretty JSON to `path` via an owner-only (`0o600` on Unix)
/// sibling temp file + rename.
///
/// Refuses symlinks and non-regular destinations.
///
/// # Errors
///
/// Returns [`CliError`] on symlink violation, serialization error, or filesystem failure.
pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), CliError> {
    let mut encoded = serde_json::to_string_pretty(value).map_err(|err| {
        CliError::runtime(
            "serialize_error",
            format!("failed to serialize JSON: {err}"),
        )
    })?;
    encoded.push('\n');
    write_bytes_atomic(path, encoded.as_bytes(), 0o600)
}

/// Atomically writes `bytes` to `path` via a sibling `create_new` temp file + rename with
/// explicit Unix permissions (`unix_mode`, e.g. `0o600` or `0o700`).
///
/// Refuses symlinks and non-regular destinations as well as symlink parent directories.
///
/// # Errors
///
/// Returns [`CliError`] on symlink violation or filesystem failure.
pub(crate) fn write_bytes_atomic(
    path: &Path,
    bytes: &[u8],
    unix_mode: u32,
) -> Result<(), CliError> {
    check_safe_write_destination(path)?;

    let parent: PathBuf = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    if let Ok(meta) = fs::symlink_metadata(&parent) {
        if meta.file_type().is_symlink() {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!(
                    "refusing to write inside symbolic link directory: {}",
                    parent.display()
                ),
            ));
        }
        if !meta.is_dir() {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!("parent path is not a directory: {}", parent.display()),
            ));
        }
    } else {
        fs::create_dir_all(&parent).map_err(|err| {
            CliError::runtime(
                "io_error",
                format!("failed to create directory {}: {err}", parent.display()),
            )
        })?;
    }

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("phone-cli.tmp");
    let seq = ATOMIC_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp_path).map_err(|err| {
        CliError::runtime(
            "io_error",
            format!("failed to create temp file {}: {err}", tmp_path.display()),
        )
    })?;

    #[cfg(not(unix))]
    let _ = unix_mode;

    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(CliError::runtime(
            "io_error",
            format!("failed to write temp file {}: {err}", tmp_path.display()),
        ));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Err(err) = file.set_permissions(fs::Permissions::from_mode(unix_mode)) {
            drop(file);
            let _ = fs::remove_file(&tmp_path);
            return Err(CliError::runtime(
                "io_error",
                format!(
                    "failed to set permissions on temp file {}: {err}",
                    tmp_path.display()
                ),
            ));
        }
    }
    drop(file);

    if let Err(err) = check_safe_write_destination(path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(CliError::runtime(
            "io_error",
            format!("failed to replace {}: {err}", path.display()),
        ));
    }
    Ok(())
}

pub(crate) fn check_safe_write_destination(path: &Path) -> Result<(), CliError> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!("refusing to overwrite symbolic link: {}", path.display()),
            ));
        }
        if !meta.is_file() {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!("target path is not a regular file: {}", path.display()),
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// PII & secret detection / redaction (pure Rust, zero external regex crates)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SensitiveKind {
    Secret,
    Email,
    CardNumber,
    Phone,
    Ssn,
}

impl SensitiveKind {
    const fn placeholder(self) -> &'static str {
        match self {
            Self::Secret => "[redacted-secret]",
            Self::Email => "[redacted-email]",
            Self::CardNumber => "[redacted-number]",
            Self::Phone => "[redacted-phone]",
            Self::Ssn => "[redacted-ssn]",
        }
    }

    const fn code(self) -> &'static str {
        match self {
            Self::Secret => "pii_secret",
            Self::Email => "pii_email",
            Self::CardNumber => "pii_number",
            Self::Phone => "pii_phone",
            Self::Ssn => "pii_ssn",
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Secret => "secret or token",
            Self::Email => "email address",
            Self::CardNumber => "13-19 digit card-like number",
            Self::Phone => "phone number",
            Self::Ssn => "social security number",
        }
    }
}

fn check_field_pii(text: &str, field_path: &str, errors: &mut Vec<ValidationIssue>) {
    let mut reported: Vec<SensitiveKind> = Vec::new();
    for (_, _, kind) in find_sensitive_spans(text) {
        if !reported.contains(&kind) {
            reported.push(kind);
            errors.push(ValidationIssue {
                code: kind.code().to_string(),
                path: field_path.to_string(),
                message: format!(
                    "detected potential {} (run `phone map sanitize`)",
                    kind.label()
                ),
            });
        }
    }
}

/// Redacts secrets, emails, 13-19 digit card-like numbers, and phone numbers from `input`.
///
/// Returns `(redacted_text, replacement_count)`.
#[must_use]
pub fn redact_pii_and_secrets(input: &str) -> (String, usize) {
    let spans = find_sensitive_spans(input);
    if spans.is_empty() {
        return (input.to_string(), 0);
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut count = 0usize;
    for (start, end, kind) in spans {
        if start < cursor || end > input.len() {
            continue;
        }
        out.push_str(&input[cursor..start]);
        out.push_str(kind.placeholder());
        cursor = end;
        count += 1;
    }
    out.push_str(&input[cursor..]);
    (out, count)
}

/// Finds non-overlapping `(start_byte, end_byte, SensitiveKind)` spans in `text` in priority order:
/// secrets first, then emails, then 13-19 digit card runs, then SSNs, then phone numbers.
fn find_sensitive_spans(text: &str) -> Vec<(usize, usize, SensitiveKind)> {
    let mut spans: Vec<(usize, usize, SensitiveKind)> = Vec::new();
    let folded = FoldedText::new(text);
    let bytes = folded.bytes.as_slice();
    let len = bytes.len();

    let overlaps = |existing: &[(usize, usize, SensitiveKind)], s: usize, e: usize| -> bool {
        existing.iter().any(|&(es, ee, _)| s < ee && e > es)
    };

    // 1. Secrets: Bearer tokens, JWTs (`eyJ...`), and known API key prefixes.
    let mut i = 0usize;
    while i < len {
        if is_token_boundary_before(bytes, i) {
            if let Some(end) = match_bearer_token(bytes, i)
                .or_else(|| match_jwt(bytes, i))
                .or_else(|| match_prefixed_secret(bytes, i))
            {
                spans.push((i, end, SensitiveKind::Secret));
                i = end;
                continue;
            }
        }
        i += 1;
    }

    // 2. Email addresses (`local@domain.tld`).
    let mut at_pos = 0usize;
    while at_pos < len {
        if bytes[at_pos] == b'@' {
            if let Some((start, end)) = match_email_at(bytes, at_pos) {
                if !overlaps(&spans, start, end) {
                    spans.push((start, end, SensitiveKind::Email));
                    at_pos = end;
                    continue;
                }
            }
        }
        at_pos += 1;
    }

    // 3. 13-19 digit card-like runs (plain or space/hyphen separated).
    let mut pos = 0usize;
    while pos < len {
        if bytes[pos].is_ascii_digit() && is_digit_boundary_before(bytes, pos) {
            if let Some(end) = match_card_number(bytes, pos) {
                if !overlaps(&spans, pos, end) {
                    spans.push((pos, end, SensitiveKind::CardNumber));
                    pos = end;
                    continue;
                }
            }
        }
        pos += 1;
    }

    // 4. US Social Security numbers (`DDD-DD-DDDD`).
    let mut pos = 0usize;
    while pos + 11 <= len {
        if bytes[pos].is_ascii_digit() && is_ssn_boundary_before(bytes, pos) {
            if let Some(end) = match_ssn(bytes, pos) {
                if !overlaps(&spans, pos, end) {
                    spans.push((pos, end, SensitiveKind::Ssn));
                    pos = end;
                    continue;
                }
            }
        }
        pos += 1;
    }

    // 5. Phone numbers (`+CC ...`, `(555) 123-4567`, `06 39 98 00 01`, `07700 900123`).
    let mut pos = 0usize;
    while pos < len {
        if let Some(end) = match_date(bytes, pos) {
            pos = end;
            continue;
        }
        if (bytes[pos] == b'+' || bytes[pos] == b'(' || bytes[pos].is_ascii_digit())
            && is_phone_boundary_before(bytes, pos)
        {
            if let Some(end) = match_phone_number(bytes, pos) {
                if !overlaps(&spans, pos, end) {
                    spans.push((pos, end, SensitiveKind::Phone));
                    pos = end;
                    continue;
                }
            }
        }
        pos += 1;
    }

    spans.sort_by_key(|&(start, _, _)| start);
    spans
        .into_iter()
        .map(|(start, end, kind)| (folded.offsets[start].0, folded.offsets[end - 1].1, kind))
        .collect()
}

/// `text` with one byte per character, so the ASCII matchers also see local digits (`\u{09E6}`),
/// no-break spaces and hyphens. Invisible direction marks, which Android puts around phone
/// numbers, are left out. `offsets` holds the byte range of each character in the original text.
struct FoldedText {
    bytes: Vec<u8>,
    offsets: Vec<(usize, usize)>,
}

impl FoldedText {
    /// Stands for any character the matchers do not care about.
    const OTHER: u8 = 0xFF;

    fn new(text: &str) -> Self {
        let mut bytes = Vec::with_capacity(text.len());
        let mut offsets = Vec::with_capacity(text.len());
        for (at, c) in text.char_indices() {
            let byte = match c {
                _ if c.is_ascii() => c as u8,
                '\u{00AD}'
                | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}' => continue,
                '\u{2010}' | '\u{2011}' | '\u{FF0D}' => b'-',
                '\u{FF0B}' => b'+',
                '\u{FF08}' => b'(',
                '\u{FF09}' => b')',
                _ if c.is_whitespace() => b' ',
                _ => local_digit(c).unwrap_or(Self::OTHER),
            };
            bytes.push(byte);
            offsets.push((at, at + c.len_utf8()));
        }
        Self { bytes, offsets }
    }
}

/// ASCII digit for a decimal digit of another script, such as Arabic, Devanagari or Bengali.
fn local_digit(c: char) -> Option<u8> {
    const ZEROS: &[u32] = &[
        0x0660, 0x06F0, 0x07C0, 0x0966, 0x09E6, 0x0A66, 0x0AE6, 0x0B66, 0x0BE6, 0x0C66, 0x0CE6,
        0x0D66, 0x0E50, 0x0ED0, 0x0F20, 0x1040, 0x17E0, 0x1810, 0xFF10,
    ];
    ZEROS
        .iter()
        .filter_map(|zero| u32::from(c).checked_sub(*zero))
        .find(|value| *value < 10)
        .and_then(|value| u8::try_from(value).ok())
        .map(|value| b'0' + value)
}

fn is_ssn_boundary_before(bytes: &[u8], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = bytes[idx - 1];
    !(prev.is_ascii_alphanumeric() || matches!(prev, b'_' | b'.' | b'-'))
}

fn is_ssn_boundary_after(bytes: &[u8], idx: usize) -> bool {
    if idx >= bytes.len() {
        return true;
    }
    let next = bytes[idx];
    !(next.is_ascii_alphanumeric() || matches!(next, b'_' | b'.' | b'-'))
}

fn match_ssn(bytes: &[u8], start: usize) -> Option<usize> {
    let slice = bytes.get(start..start + 11)?;
    let valid = slice[0].is_ascii_digit()
        && slice[1].is_ascii_digit()
        && slice[2].is_ascii_digit()
        && slice[3] == b'-'
        && slice[4].is_ascii_digit()
        && slice[5].is_ascii_digit()
        && slice[6] == b'-'
        && slice[7].is_ascii_digit()
        && slice[8].is_ascii_digit()
        && slice[9].is_ascii_digit()
        && slice[10].is_ascii_digit();
    if valid && is_ssn_boundary_after(bytes, start + 11) {
        Some(start + 11)
    } else {
        None
    }
}

fn is_token_boundary_before(bytes: &[u8], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = bytes[idx - 1];
    !(prev.is_ascii_alphanumeric() || prev == b'_')
}

fn is_digit_boundary_before(bytes: &[u8], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = bytes[idx - 1];
    !(prev.is_ascii_alphanumeric() || prev == b'_' || prev == b'.')
}

fn is_digit_boundary_after(bytes: &[u8], idx: usize) -> bool {
    if idx >= bytes.len() {
        return true;
    }
    let next = bytes[idx];
    if next == b'.' {
        // A full stop ends the number, a decimal point or file extension does not.
        return !bytes.get(idx + 1).is_some_and(u8::is_ascii_alphanumeric);
    }
    !(next.is_ascii_alphanumeric() || next == b'_')
}

fn is_phone_boundary_before(bytes: &[u8], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = bytes[idx - 1];
    !(prev.is_ascii_alphanumeric() || matches!(prev, b'_' | b'.' | b'/'))
}

/// True when `idx` continues a longer run of digit groups, such as the `12` in `2026-12`.
fn follows_digit_group(bytes: &[u8], idx: usize) -> bool {
    idx >= 2 && matches!(bytes[idx - 1], b' ' | b'-' | b'.') && bytes[idx - 2].is_ascii_digit()
}

/// Matches `2026-12-30`, `30.12.2026` and similar dates, which look like short phone numbers.
fn match_date(bytes: &[u8], start: usize) -> Option<usize> {
    if start > 0 && bytes[start - 1].is_ascii_digit() {
        return None;
    }
    let mut parts = [(0usize, 0u32); 3];
    let mut cur = start;
    let mut sep = 0u8;
    for (i, part) in parts.iter_mut().enumerate() {
        if i > 0 {
            let b = *bytes.get(cur)?;
            if !matches!(b, b'-' | b'.' | b'/' | b' ') || (i == 2 && b != sep) {
                return None;
            }
            sep = b;
            cur += 1;
        }
        while let Some(b) = bytes.get(cur).filter(|b| b.is_ascii_digit()) {
            part.0 += 1;
            if part.0 > 4 {
                return None;
            }
            part.1 = part.1 * 10 + u32::from(b - b'0');
            cur += 1;
        }
    }
    let year = |p: (usize, u32)| p.0 == 4 && (1900..2100).contains(&p.1);
    let day = |p: (usize, u32)| (1..=2).contains(&p.0) && (1..=31).contains(&p.1);
    let [a, b, c] = parts;
    ((year(a) && day(b) && day(c)) || (day(a) && day(b) && year(c))).then_some(cur)
}

fn match_bearer_token(bytes: &[u8], start: usize) -> Option<usize> {
    if !bytes
        .get(start..start + 7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"bearer "))
    {
        return None;
    }
    let mut cur = start + 7;
    while cur < bytes.len() && bytes[cur] == b' ' {
        cur += 1;
    }
    let tok_start = cur;
    while cur < bytes.len() && is_secret_token_char(bytes[cur]) {
        cur += 1;
    }
    if cur - tok_start >= 12 {
        Some(cur)
    } else {
        None
    }
}

fn match_jwt(bytes: &[u8], start: usize) -> Option<usize> {
    if !bytes[start..].starts_with(b"eyJ") {
        return None;
    }
    let mut cur = start + 3;
    while cur < bytes.len() && is_b64url_byte(bytes[cur]) {
        cur += 1;
    }
    if cur - start < 8 || cur >= bytes.len() || bytes[cur] != b'.' {
        return None;
    }
    cur += 1;
    let seg2_start = cur;
    while cur < bytes.len() && is_b64url_byte(bytes[cur]) {
        cur += 1;
    }
    if cur - seg2_start < 8 {
        return None;
    }
    if cur < bytes.len() && bytes[cur] == b'.' {
        cur += 1;
        let seg3_start = cur;
        while cur < bytes.len() && is_b64url_byte(bytes[cur]) {
            cur += 1;
        }
        if cur - seg3_start >= 4 {
            return Some(cur);
        }
    }
    if bytes[seg2_start..].starts_with(b"eyJ") {
        Some(cur)
    } else {
        None
    }
}

fn match_prefixed_secret(bytes: &[u8], start: usize) -> Option<usize> {
    const PREFIXES: &[(&[u8], usize)] = &[
        (b"sk-", 8),
        (b"ghp_", 8),
        (b"gho_", 8),
        (b"ghu_", 8),
        (b"ghs_", 8),
        (b"ghr_", 8),
        (b"github_pat_", 20),
        (b"glpat-", 20),
        (b"xoxb-", 8),
        (b"xoxp-", 8),
        (b"xoxa-", 8),
        (b"xoxr-", 8),
        (b"AIza", 12),
        (b"lusor_", 8),
        // Payment-provider secret and restricted keys. Publishable `pk_` keys are meant to be public.
        (b"sk_live_", 16),
        (b"sk_test_", 16),
        (b"rk_live_", 16),
        (b"rk_test_", 16),
        // Long tails, because `npm_config_registry` and `hf_home` are ordinary names.
        (b"npm_", 36),
        (b"hf_", 30),
    ];
    let rest = &bytes[start..];
    if let Some(end) = match_aws_access_key_id(rest) {
        return Some(start + end);
    }
    for &(prefix, min_tail) in PREFIXES {
        if rest.starts_with(prefix) {
            let mut cur = start + prefix.len();
            while cur < bytes.len() && is_api_key_char(bytes[cur]) {
                cur += 1;
            }
            if cur - (start + prefix.len()) >= min_tail {
                return Some(cur);
            }
        }
    }
    None
}

/// AWS access key IDs: `AKIA` or `ASIA` and exactly 16 upper-case letters or digits.
fn match_aws_access_key_id(rest: &[u8]) -> Option<usize> {
    const LEN: usize = 20;
    let id = rest.get(..LEN)?;
    let known = id.starts_with(b"AKIA") || id.starts_with(b"ASIA");
    let shaped = id
        .iter()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
    let ends = !rest.get(LEN).is_some_and(|b| is_api_key_char(*b));
    (known && shaped && ends).then_some(LEN)
}

fn is_b64url_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'=')
}

fn is_api_key_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')
}

fn is_secret_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+' | b'/' | b'=' | b'~')
}

fn match_email_at(bytes: &[u8], at: usize) -> Option<(usize, usize)> {
    let mut start = at;
    while start > 0 && is_email_local_byte(bytes[start - 1]) {
        start -= 1;
    }
    while start < at && bytes[start] == b'.' {
        start += 1;
    }
    if start == at || !bytes[start..at].iter().any(u8::is_ascii_alphanumeric) {
        return None;
    }

    let mut end = at + 1;
    while end < bytes.len() && is_email_domain_byte(bytes[end]) {
        end += 1;
    }
    while end > at + 1 && matches!(bytes[end - 1], b'.' | b'-') {
        end -= 1;
    }
    let mut domain = &bytes[at + 1..end];
    if let Some(last_dot) = domain.iter().rposition(|&b| b == b'.') {
        let tld = &domain[last_dot + 1..];
        if let Some(hyphen_pos) = tld.iter().position(|&b| b == b'-') {
            if hyphen_pos >= 2 && tld[..hyphen_pos].iter().all(u8::is_ascii_alphabetic) {
                end = at + 1 + last_dot + 1 + hyphen_pos;
                domain = &bytes[at + 1..end];
            }
        }
    }
    if domain.len() < 4 || !domain.contains(&b'.') {
        return None;
    }
    let mut labels = domain.split(|&b| b == b'.');
    let mut count = 0usize;
    let mut last_label: &[u8] = &[];
    for lbl in &mut labels {
        if lbl.is_empty() || lbl.starts_with(b"-") || lbl.ends_with(b"-") {
            return None;
        }
        count += 1;
        last_label = lbl;
    }
    if count < 2 || last_label.len() < 2 || !last_label.iter().all(u8::is_ascii_alphabetic) {
        return None;
    }
    Some((start, end))
}

fn is_email_local_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-')
}

fn is_email_domain_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')
}

fn match_card_number(bytes: &[u8], start: usize) -> Option<usize> {
    let mut cur = start;
    let mut digits = 0usize;
    let mut last_was_sep = false;

    while cur < bytes.len() {
        let b = bytes[cur];
        if b.is_ascii_digit() {
            digits += 1;
            last_was_sep = false;
            cur += 1;
        } else if matches!(b, b' ' | b'-') && !last_was_sep {
            if cur + 1 < bytes.len() && bytes[cur + 1].is_ascii_digit() {
                last_was_sep = true;
                cur += 1;
            } else {
                break;
            }
        } else {
            break;
        }
    }

    if (13..=19).contains(&digits) && is_digit_boundary_after(bytes, cur) {
        Some(cur)
    } else {
        None
    }
}

fn match_phone_number(bytes: &[u8], start: usize) -> Option<usize> {
    let has_plus = bytes[start] == b'+';
    let mut cur = start;
    let mut digits = 0usize;
    let mut separators = 0usize;
    let mut group_lens: Vec<usize> = Vec::new();
    let mut cur_group = 0usize;
    let mut open_parens = 0usize;

    if has_plus {
        cur += 1;
        if cur >= bytes.len() || !bytes[cur].is_ascii_digit() {
            return None;
        }
    }

    while cur < bytes.len() {
        let b = bytes[cur];
        if b.is_ascii_digit() {
            digits += 1;
            cur_group += 1;
            cur += 1;
        } else if b == b'(' && open_parens == 0 && cur_group == 0 {
            open_parens += 1;
            separators += 1;
            cur += 1;
        } else if b == b')' && open_parens == 1 && (1..=5).contains(&cur_group) {
            open_parens = 0;
            group_lens.push(cur_group);
            cur_group = 0;
            separators += 1;
            cur += 1;
        } else if matches!(b, b' ' | b'-' | b'.') {
            let next = bytes.get(cur + 1).copied();
            if next.is_some_and(|n| n.is_ascii_digit() || (n == b'(' && open_parens == 0)) {
                if cur_group > 0 {
                    group_lens.push(cur_group);
                    cur_group = 0;
                }
                separators += 1;
                cur += 1;
            } else {
                break;
            }
        } else {
            break;
        }
    }
    if cur_group > 0 {
        group_lens.push(cur_group);
    }

    if open_parens != 0 || !is_digit_boundary_after(bytes, cur) {
        return None;
    }

    let number = &bytes[start..cur];

    // International `+` numbers: 8..=15 digits (with or without separators),
    // excluding single-dot signed decimals such as `+0.12345678` or `+12.345678`.
    if has_plus {
        let single_dot_decimal = separators == 1 && number.contains(&b'.');
        return (!single_dot_decimal && (8..=15).contains(&digits)).then_some(cur);
    }

    // Domestic separated phone numbers (e.g. `555-123-4567`, `(555) 123-4567`, `010-1234-5678`):
    // require at least 2 separators and 10..=12 digits with realistic 3-4 digit tail group so
    // versions (`15.0.1`) never trigger false positives.
    if separators >= 2
        && (10..=12).contains(&digits)
        && group_lens.len() >= 3
        && group_lens
            .last()
            .is_some_and(|&last| (3..=4).contains(&last))
    {
        return Some(cur);
    }

    let mut lead = number.iter().copied().filter(u8::is_ascii_digit);
    let lead = (lead.next()?, lead.next()?);

    // National numbers with a trunk `0`, however they are grouped (`07700 900123`,
    // `06 39 98 00 01`, `01700000000`). A single-dot decimal such as `0.123456789`
    // or `01.23456789` is not one.
    if lead.0 == b'0' && (9..=12).contains(&digits) && !(separators == 1 && number.contains(&b'.'))
    {
        return Some(cur);
    }

    // The rest have no prefix to go by, so never start in the middle of a longer number.
    if follows_digit_group(bytes, start) {
        return None;
    }
    if separators == 0 {
        // `2025550123`, `12025550123`, `13800138000`, `89123456789`. Unix timestamps start with 1.
        let plausible = match digits {
            10 => lead.0 >= b'2',
            11 => (lead.0 == b'1' && lead.1 >= b'2') || lead.0 == b'8',
            _ => false,
        };
        return plausible.then_some(cur);
    }
    // `98765 43210`, `601 234 567`, `8123 4567`, `32 12 34 56`, `8 (912) 345-67-89`.
    let years = number
        .split(|b| !b.is_ascii_digit())
        .all(|group| group.len() == 4 && matches!(group, [b'1', b'9', ..] | [b'2', b'0', ..]));
    let grouped = group_lens.iter().skip(1).all(|len| (2..=5).contains(len))
        && group_lens[0] <= 5
        && !number.contains(&b'.');
    (grouped && !years && (8..=12).contains(&digits)).then_some(cur)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lusor_drivers::uiautomator::ScreenSize;

    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct GoldenVectorFile {
        schema_version: u32,
        algorithm: String,
        vectors: Vec<GoldenVector>,
        invariance_groups: Vec<VectorGroup>,
        distinct_groups: Vec<VectorGroup>,
    }

    #[derive(Debug, Deserialize)]
    struct GoldenVector {
        name: String,
        input: FingerprintInput,
        expected: ExpectedFingerprint,
    }

    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ExpectedFingerprint {
        title: String,
        layout: String,
        screen_id: String,
    }

    #[derive(Debug, Deserialize)]
    struct VectorGroup {
        name: String,
        vectors: Vec<String>,
    }

    fn app_maps_dir() -> PathBuf {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let monorepo = manifest_dir.join("../../packages/phone-cli/app_maps");
        if monorepo.is_dir() {
            monorepo
        } else {
            manifest_dir.join("../../app_maps")
        }
    }

    fn load_golden_vectors() -> GoldenVectorFile {
        let path = app_maps_dir().join("fingerprint-vectors.json");
        let raw = fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
        serde_json::from_str(&raw)
            .unwrap_or_else(|err| panic!("failed to parse {}: {err}", path.display()))
    }

    #[test]
    fn stable_chrome_fingerprint_matches_all_14_golden_vectors() {
        let suite = load_golden_vectors();
        assert_eq!(suite.schema_version, APP_MAP_SCHEMA_VERSION);
        assert_eq!(suite.algorithm, CHROME_FINGERPRINT_VERSION);
        assert_eq!(suite.vectors.len(), 14);

        let mut by_name: HashMap<&str, &GoldenVector> = HashMap::with_capacity(suite.vectors.len());
        for vec in &suite.vectors {
            let actual = stable_chrome_fingerprint(&vec.input);
            assert_eq!(
                actual.title, vec.expected.title,
                "title drift on vector {}",
                vec.name
            );
            assert_eq!(
                actual.layout, vec.expected.layout,
                "layout drift on vector {}",
                vec.name
            );
            assert_eq!(
                actual.key, vec.expected.screen_id,
                "screenId drift on vector {}",
                vec.name
            );
            assert_eq!(
                actual.key,
                app_map_key(&vec.input.app, &actual.title, &actual.layout),
                "key mismatch on vector {}",
                vec.name
            );
            assert!(
                actual.layout.starts_with("chrome:v1|"),
                "layout prefix mismatch on vector {}",
                vec.name
            );
            assert!(
                actual.layout.len() <= LAYOUT_MAX_CHARS,
                "layout exceeds 240 chars on vector {}",
                vec.name
            );
            by_name.insert(vec.name.as_str(), vec);
        }

        for group in &suite.invariance_groups {
            let results: Vec<StableChromeFingerprint> = group
                .vectors
                .iter()
                .map(|name| {
                    let vec = by_name
                        .get(name.as_str())
                        .unwrap_or_else(|| panic!("missing invariance vector {name}"));
                    stable_chrome_fingerprint(&vec.input)
                })
                .collect();
            for item in results.iter().skip(1) {
                assert_eq!(item, &results[0], "invariance group {} drifted", group.name);
            }
        }

        for group in &suite.distinct_groups {
            let mut keys = HashSet::new();
            for name in &group.vectors {
                let vec = by_name
                    .get(name.as_str())
                    .unwrap_or_else(|| panic!("missing distinct vector {name}"));
                let fp = stable_chrome_fingerprint(&vec.input);
                assert!(
                    keys.insert(fp.key),
                    "distinct group {} collided on vector {name}",
                    group.name
                );
            }
        }
    }

    #[test]
    fn stable_chrome_fingerprint_caps_and_scrubs_edge_cases() {
        let mut elements = Vec::new();
        for i in 0..6 {
            elements.push(FingerprintElement {
                cls: "android.widget.ImageButton".to_string(),
                id: Some(format!("com.example.big:id/custom_header_action_{i:02}")),
                text: None,
                desc: None,
                frame: [f64::from(i * 160), 100.0, 140.0, 140.0],
                interactive: Some(true),
                scrollable: None,
                password: None,
            });
        }
        for i in 0..16 {
            elements.push(FingerprintElement {
                cls: "android.widget.Button".to_string(),
                id: None,
                text: Some(format!("ActionLabelNumber{i:02}")),
                desc: None,
                frame: [48.0, f64::from(450 + i * 70), 900.0, 60.0],
                interactive: Some(true),
                scrollable: None,
                password: None,
            });
        }
        for i in 0..8 {
            elements.push(FingerprintElement {
                cls: "android.widget.FrameLayout".to_string(),
                id: None,
                text: None,
                desc: Some(format!("NavigationTabItem{i:02}")),
                frame: [f64::from(i * 130), 2200.0, 120.0, 180.0],
                interactive: Some(true),
                scrollable: None,
                password: None,
            });
        }
        let fp = stable_chrome_fingerprint(&FingerprintInput {
            app: "com.example.big".to_string(),
            size: Some(FingerprintSize {
                width: 1080.0,
                height: 2400.0,
            }),
            elements,
        });
        assert!(fp.layout.len() <= LAYOUT_MAX_CHARS);
        assert!(!fp.layout.ends_with(','));
        assert!(!fp.layout.ends_with('|'));
        assert!(!fp.layout.ends_with('='));

        assert_eq!(
            sanitize_screen_title(Some(
                "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abc123"
            )),
            ""
        );
        assert_eq!(sanitize_screen_title(Some("Bearer token_value_here")), "");
        assert_eq!(sanitize_screen_title(Some("a1b2c3d4e5f6g7h8i9j0")), "");
        assert_eq!(sanitize_screen_title(Some("9:41 AM")), "");
        assert_eq!(sanitize_screen_title(Some("100%")), "");
        assert_eq!(sanitize_screen_title(Some("Wi-Fi")), "");
        assert_eq!(sanitize_screen_title(Some("Navigate up")), "");
        assert_eq!(
            sanitize_screen_title(Some("Create account")),
            "Create account"
        );
    }

    #[test]
    fn fingerprint_snapshot_matches_chrome_v1_create_account_vector() {
        let snap = SnapshotScreen {
            seq: 1,
            size: Some(ScreenSize::new(1080, 2400)),
            app: Some("com.example.music".to_string()),
            elements: vec![
                InteractElement {
                    r#ref: Some("e0".to_string()),
                    frame: [0, 0, 1080, 72],
                    text: None,
                    desc: None,
                    id: Some("android:id/statusBarBackground".to_string()),
                    class: "android.view.View".to_string(),
                    value: None,
                    range: None,
                    checked: None,
                    selected: None,
                    disabled: None,
                    focused: None,
                    clickable: false,
                },
                InteractElement {
                    r#ref: Some("e1".to_string()),
                    frame: [0, 96, 144, 144],
                    text: None,
                    desc: Some("Navigate up".to_string()),
                    id: Some("com.example.music:id/back_button".to_string()),
                    class: "android.widget.ImageButton".to_string(),
                    value: None,
                    range: None,
                    checked: None,
                    selected: None,
                    disabled: None,
                    focused: None,
                    clickable: true,
                },
                InteractElement {
                    r#ref: Some("e2".to_string()),
                    frame: [168, 124, 620, 84],
                    text: Some("Create account".to_string()),
                    desc: None,
                    id: Some("com.example.music:id/title".to_string()),
                    class: "android.widget.TextView".to_string(),
                    value: None,
                    range: None,
                    checked: None,
                    selected: None,
                    disabled: None,
                    focused: None,
                    clickable: false,
                },
                InteractElement {
                    r#ref: Some("e3".to_string()),
                    frame: [64, 520, 952, 132],
                    text: Some("Email".to_string()),
                    desc: None,
                    id: Some("com.example.music:id/email_field".to_string()),
                    class: "android.widget.EditText".to_string(),
                    value: None,
                    range: None,
                    checked: None,
                    selected: None,
                    disabled: None,
                    focused: None,
                    clickable: true,
                },
                InteractElement {
                    r#ref: Some("e4".to_string()),
                    frame: [64, 720, 952, 132],
                    text: Some("Next".to_string()),
                    desc: None,
                    id: Some("com.example.music:id/next_btn".to_string()),
                    class: "android.widget.Button".to_string(),
                    value: None,
                    range: None,
                    checked: None,
                    selected: None,
                    disabled: None,
                    focused: None,
                    clickable: true,
                },
            ],
            formatted: None,
        };
        let screen = fingerprint_snapshot(&snap);
        assert_eq!(screen.title, "Create account");
        assert_eq!(screen.layout, "chrome:v1|h=back|a=btn:next,input");
        assert_eq!(screen.key, "k30c9d878946335c1468fff2b534715f1");
    }

    #[test]
    fn strict_validation_accepts_all_existing_starter_app_maps_and_chrome_v1_maps() {
        let app_maps_dir = app_maps_dir();
        let mut checked = 0usize;
        for entry in fs::read_dir(&app_maps_dir).expect("read app_maps dir") {
            let entry = entry.expect("dir entry");
            let candidate = entry.path().join("app-map.json");
            if !candidate.is_file() {
                continue;
            }
            let raw = fs::read_to_string(&candidate)
                .unwrap_or_else(|err| panic!("failed to read {}: {err}", candidate.display()));
            let value: Value = serde_json::from_str(&raw)
                .unwrap_or_else(|err| panic!("failed to parse {}: {err}", candidate.display()));
            let report = validate_app_map_json(&value, true);
            assert!(
                report.valid,
                "strict validation failed on {}: {:?}",
                candidate.display(),
                report.errors
            );
            checked += 1;
        }
        assert!(checked > 0, "expected at least one starter app-map.json");

        let chrome_map = json!({
            "schemaVersion": 1,
            "app": "com.example.music",
            "platform": "android",
            "sanitized": true,
            "screens": [{
                "key": "k30c9d878946335c1468fff2b534715f1",
                "app": "com.example.music",
                "title": "Create account",
                "layout": "chrome:v1|h=back|a=btn:next,input",
                "controls": ["Next"]
            }],
            "edges": []
        });
        let report = validate_app_map_json(&chrome_map, true);
        assert!(
            report.valid,
            "chrome:v1 strict validation failed: {:?}",
            report.errors
        );
    }
}
