//! Clean-room MIT opt-in zero-key local hybrid vision, model manager, and Set-of-Mark renderer.
//!
//! Provides four self-contained capabilities with zero model API keys and zero static linking of
//! heavy native ML runtimes:
//!
//! 1. **Curated model manager (`phone setup vision` / `phone vision status`):** pinned HTTPS URLs
//!    for strictly `Apache-2.0` / `MIT` ONNX OCR and UI detection models with mandatory `SHA-256`
//!    verification, non-HTTPS redirect refusal, bounded streaming downloads, and atomic install
//!    into user-owned `0700` `~/.cache/phone-cli/vision/` (`0600` files).
//! 2. **Local vision backends:** native macOS `Apple Vision` (`VNRecognizeTextRequest`) via
//!    fixed-argv out-of-process helper, opt-in dynamic `ONNX Runtime` discovery (`ORT_DYLIB_PATH`
//!    / cache dir / `PHONE_CLI_VISION_ONNX_BIN`), local `tesseract --tsv` OCR fallback when on
//!    `PATH`, and a built-in pure-Rust contrast/connected-component UI box detector that runs
//!    immediately on macOS, Linux, and Windows.
//! 3. **AX + Vision fusion engine:** deduplicates visual/OCR detections against real accessibility
//!    tree nodes (`IoU >= 0.45` and normalized text matching) so native AX elements always take
//!    priority, then appends unlabeled visual/OCR targets in deterministic reading order so
//!    `InteractEngine` stamps them as first-class generational `e0..eN` refs.
//! 4. **Pure-Rust PNG Set-of-Mark (`SoM`) overlay renderer:** decodes PNG screenshots via `flate2`,
//!    draws high-contrast bounding boxes and numbered `e0..eN` bitmap-font badges, and re-encodes
//!    valid PNG bytes with no-clobber file writing (`som-seq-<N>.png` or `--som-out <path>`).

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use lusor_drivers::interact::{Frame, InteractElement, RawScreen, SnapshotScreen};
use lusor_drivers::uiautomator::ScreenSize;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use url::Url;

use crate::cli::{GlobalOptions, SnapshotReadMode, VisionAction};
use crate::device_aliases::write_private_file_auto_named;
use crate::ios_native::find_executable_on_path;
use crate::output::{encode_base64, CliError, CommandOutput};

/// Environment variable overriding the vision cache directory (default `~/.cache/phone-cli/vision`).
pub const VISION_CACHE_DIR_ENV: &str = "PHONE_CLI_VISION_DIR";
/// Environment variable specifying an explicit dynamic `ONNX Runtime` shared library path.
pub const ORT_DYLIB_PATH_ENV: &str = "ORT_DYLIB_PATH";
/// Environment variable pointing to an optional local `ONNX Runtime` worker binary.
///
/// Configured exclusively via local host environment; never accepted from MCP arguments.
pub const VISION_ONNX_BIN_ENV: &str = "PHONE_CLI_VISION_ONNX_BIN";

/// Default `IoU` threshold used to deduplicate vision detections against AX nodes and each other.
pub const DEFAULT_FUSION_IOU_THRESHOLD: f64 = 0.45;

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
const MAX_PNG_BYTES: usize = 64 * 1024 * 1024;
const MAX_PNG_DIM: u32 = 16_384;
const MAX_PNG_RGBA_BYTES: usize = 64 * 1024 * 1024;
const MAX_PNG_RAW_BYTES: usize = 64 * 1024 * 1024;
const MAX_PNG_PIXELS: usize = MAX_PNG_RGBA_BYTES / 4;
const MAX_CONTRAST_BOXES: usize = 64;
const MAX_DOWNLOAD_REDIRECTS: usize = 5;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const VISION_TOOL_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_VISION_STDOUT_BYTES: usize = 512 * 1024;
const MAX_VISION_STDERR_BYTES: usize = 16 * 1024;
const CHILD_POLL_INTERVAL: Duration = Duration::from_millis(20);
const READING_BAND_PX: i32 = 12;

static VISION_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Functional category of a curated local vision model artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisionModelKind {
    /// Text-region bounding-box detector (`ONNX`).
    OcrDetector,
    /// Cropped text-line recognizer (`ONNX`).
    OcrRecognizer,
    /// Character dictionary table for CTC OCR decoding.
    OcrDictionary,
    /// Visual UI/object bounding-box detector (`ONNX`).
    UiDetector,
}

impl VisionModelKind {
    /// Returns the canonical lowercase string label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OcrDetector => "ocr_detector",
            Self::OcrRecognizer => "ocr_recognizer",
            Self::OcrDictionary => "ocr_dictionary",
            Self::UiDetector => "ui_detector",
        }
    }
}

/// Curated opt-in model entry in the built-in permissive vision registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisionModelSpec {
    /// Short model identifier passed to `phone setup vision --model <id>`.
    pub id: &'static str,
    /// Human-readable model display name.
    pub name: &'static str,
    /// Functional model category.
    pub kind: VisionModelKind,
    /// SPDX license identifier (strictly `"Apache-2.0"` or `"MIT"`).
    pub license: &'static str,
    /// Target filename stored inside the vision cache directory.
    pub filename: &'static str,
    /// Immutable commit-pinned `HTTPS` download URL.
    pub url: &'static str,
    /// Exact expected byte length of the verified artifact.
    pub expected_bytes: u64,
    /// Hard maximum download byte cap enforced before hashing.
    pub max_bytes: u64,
    /// Expected lowercase 64-character `SHA-256` hex digest.
    pub sha256: &'static str,
}

/// Curated built-in registry of strictly `Apache-2.0` / `MIT` local vision models.
///
/// Every artifact is commit-pinned over `HTTPS` and verified by exact byte length and `SHA-256`
/// digest before atomic installation into `~/.cache/phone-cli/vision/`.
pub const VISION_MODEL_REGISTRY: &[VisionModelSpec] = &[
    VisionModelSpec {
        id: "ppocr-v4-det",
        name: "PP-OCRv4 Mobile Text Detector (ONNX)",
        kind: VisionModelKind::OcrDetector,
        license: "Apache-2.0",
        filename: "ch_PP-OCRv4_det_infer.onnx",
        url: "https://huggingface.co/SWHL/RapidOCR/resolve/1cfba2e90fc938db55889873735088de210cc173/PP-OCRv4/ch_PP-OCRv4_det_infer.onnx",
        expected_bytes: 4_745_517,
        max_bytes: 8 * 1024 * 1024,
        sha256: "d2a7720d45a54257208b1e13e36a8479894cb74155a5efe29462512d42f49da9",
    },
    VisionModelSpec {
        id: "ppocr-v4-rec",
        name: "PP-OCRv4 Mobile Text Recognizer (ONNX)",
        kind: VisionModelKind::OcrRecognizer,
        license: "Apache-2.0",
        filename: "ch_PP-OCRv4_rec_infer.onnx",
        url: "https://huggingface.co/SWHL/RapidOCR/resolve/1cfba2e90fc938db55889873735088de210cc173/PP-OCRv4/ch_PP-OCRv4_rec_infer.onnx",
        expected_bytes: 10_857_958,
        max_bytes: 16 * 1024 * 1024,
        sha256: "48fc40f24f6d2a207a2b1091d3437eb3cc3eb6b676dc3ef9c37384005483683b",
    },
    VisionModelSpec {
        id: "ppocr-v4-keys",
        name: "PP-OCRv4 Character Dictionary",
        kind: VisionModelKind::OcrDictionary,
        license: "Apache-2.0",
        filename: "ppocr_keys_v1.txt",
        url: "https://raw.githubusercontent.com/PaddlePaddle/PaddleOCR/8cce9b6fd7ccb50226d0c38f94054d81c29b8184/ppocr/utils/ppocr_keys_v1.txt",
        expected_bytes: 26_249,
        max_bytes: 256 * 1024,
        sha256: "28b2362ad4ab2dc38769aa72feb535e3a9ddb3fd2a7585a05920e6393b1dc7f7",
    },
    VisionModelSpec {
        id: "ppocr-v3-en-det",
        name: "PP-OCRv3 English Text Detector (ONNX)",
        kind: VisionModelKind::OcrDetector,
        license: "Apache-2.0",
        filename: "en_PP-OCRv3_det_infer.onnx",
        url: "https://huggingface.co/SWHL/RapidOCR/resolve/1cfba2e90fc938db55889873735088de210cc173/PP-OCRv4/en_PP-OCRv3_det_infer.onnx",
        expected_bytes: 2_423_224,
        max_bytes: 8 * 1024 * 1024,
        sha256: "f139598bc2af4e4b6fe98dec11574e30edfdd91fc94ac1425c18ace3bd5a866b",
    },
    VisionModelSpec {
        id: "ppocr-v3-en-rec",
        name: "PP-OCRv3 English Text Recognizer (ONNX)",
        kind: VisionModelKind::OcrRecognizer,
        license: "Apache-2.0",
        filename: "en_PP-OCRv3_rec_infer.onnx",
        url: "https://huggingface.co/SWHL/RapidOCR/resolve/1cfba2e90fc938db55889873735088de210cc173/PP-OCRv3/en_PP-OCRv3_rec_infer.onnx",
        expected_bytes: 8_967_018,
        max_bytes: 16 * 1024 * 1024,
        sha256: "ef7abd8bd3629ae57ea2c28b425c1bd258a871b93fd2fe7c433946ade9b5d9ea",
    },
    VisionModelSpec {
        id: "ppocr-en-keys",
        name: "PP-OCR English Character Dictionary",
        kind: VisionModelKind::OcrDictionary,
        license: "Apache-2.0",
        filename: "en_dict.txt",
        url: "https://raw.githubusercontent.com/PaddlePaddle/PaddleOCR/8cce9b6fd7ccb50226d0c38f94054d81c29b8184/ppocr/utils/en_dict.txt",
        expected_bytes: 190,
        max_bytes: 64 * 1024,
        sha256: "5662df9d2d03f0e8ca0d3b0649d6acbab904b6a14b3d3521463c71c37c668ce3",
    },
    VisionModelSpec {
        id: "rtdetr-r18vd-int8",
        name: "RT-DETR ResNet-18 INT8 UI/Object Detector (ONNX)",
        kind: VisionModelKind::UiDetector,
        license: "Apache-2.0",
        filename: "rtdetr_r18vd_int8.onnx",
        url: "https://huggingface.co/onnx-community/rtdetr_r18vd/resolve/f2bee7444f4c29003df7e9ef07c4c1c6632eca6f/onnx/model_int8.onnx",
        expected_bytes: 21_713_196,
        max_bytes: 32 * 1024 * 1024,
        sha256: "328dfaa2505a376b2316a8fec5dcbc52125c477d8cd744977db5922c1b4d4486",
    },
];

/// Returns `true` when `license` is strictly `Apache-2.0` or `MIT`.
#[must_use]
pub fn is_permissive_model_license(license: &str) -> bool {
    matches!(license, "Apache-2.0" | "MIT")
}

/// Returns `true` when `digest` is a canonical 64-character lowercase hexadecimal `SHA-256` string.
#[must_use]
pub fn is_valid_sha256_hex(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

/// Resolves a `--model <id>` selector (or default OCR pack when `None`) into curated model specs.
///
/// Supported bundle aliases:
/// - `default` / `ppocr-v4` (default when omitted): `ppocr-v4-det`, `ppocr-v4-rec`, `ppocr-v4-keys`
/// - `ppocr-en` / `en`: `ppocr-v3-en-det`, `ppocr-v3-en-rec`, `ppocr-en-keys`
/// - `ui-det`: `rtdetr-r18vd-int8`
/// - `all`: `ppocr-v4-det`, `ppocr-v4-rec`, `ppocr-v4-keys`, `rtdetr-r18vd-int8`
///
/// # Errors
///
/// Returns exit-2 [`CliError`] if `selector` names an unknown model or bundle.
pub fn resolve_model_selection(
    selector: Option<&str>,
) -> Result<Vec<&'static VisionModelSpec>, CliError> {
    let raw = selector.map_or("default", str::trim);
    let normalized = raw.to_ascii_lowercase();
    let ids: Vec<&str> = match normalized.as_str() {
        "" | "default" | "ppocr-v4" | "ocr" => {
            vec!["ppocr-v4-det", "ppocr-v4-rec", "ppocr-v4-keys"]
        }
        "ppocr-en" | "en" => vec!["ppocr-v3-en-det", "ppocr-v3-en-rec", "ppocr-en-keys"],
        "ui-det" | "rtdetr" => vec!["rtdetr-r18vd-int8"],
        "all" => vec![
            "ppocr-v4-det",
            "ppocr-v4-rec",
            "ppocr-v4-keys",
            "rtdetr-r18vd-int8",
        ],
        single => vec![single],
    };

    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        let Some(spec) = VISION_MODEL_REGISTRY.iter().find(|m| m.id == id) else {
            let valid: Vec<&str> = VISION_MODEL_REGISTRY.iter().map(|m| m.id).collect();
            return Err(CliError::bad_request(
                "unknown_model",
                format!(
                    "unknown vision model \"{raw}\": choose a bundle (default, ppocr-en, ui-det, all) or one of: {}",
                    valid.join(", ")
                ),
            ));
        };
        out.push(spec);
    }
    Ok(out)
}

/// Resolves the default user-owned vision cache directory (`~/.cache/phone-cli/vision`).
///
/// Honors `PHONE_CLI_VISION_DIR` when set to a non-empty path.
#[must_use]
pub fn default_vision_cache_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var(VISION_CACHE_DIR_ENV) {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return resolve_dir_path(Path::new(trimmed));
        }
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map_or_else(
            || std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            PathBuf::from,
        );
    home.join(".cache").join("phone-cli").join("vision")
}

/// Resolves an explicit `--dir` override or falls back to [`default_vision_cache_dir`].
///
/// # Errors
///
/// Returns exit-2 [`CliError`] if an explicit directory path is empty or contains NUL bytes.
pub fn resolve_vision_cache_dir(override_dir: Option<&str>) -> Result<PathBuf, CliError> {
    let Some(raw) = override_dir else {
        return Ok(default_vision_cache_dir());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(CliError::bad_request(
            "bad_request",
            "--dir requires a valid non-empty filesystem path",
        ));
    }
    let raw_path = Path::new(trimmed);
    check_no_parent_dir_components(raw_path, "vision cache directory")?;
    Ok(resolve_dir_path(raw_path))
}

/// Readiness state of one local vision backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisionBackendState {
    /// Backend is installed and ready to run locally with zero API keys.
    Active,
    /// Dynamic runtime library is detected, but curated models have not been installed yet.
    AwaitingModels,
    /// Verified models are installed, but dynamic `ONNX Runtime` library/runner is not installed yet.
    AwaitingRuntime,
    /// Neither runtime library nor opt-in models are installed yet.
    NotConfigured,
    /// Backend is unavailable on this OS or executable is not installed on `PATH`.
    Unavailable,
}

impl VisionBackendState {
    /// Returns the canonical lowercase string state.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::AwaitingModels => "awaiting_models",
            Self::AwaitingRuntime => "awaiting_runtime",
            Self::NotConfigured => "not_configured",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Availability details for one local vision backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VisionBackendStatus {
    /// Machine-readable backend identifier (`apple-vision`, `onnx-runtime`, `tesseract`, `contrast-ui-box`).
    pub id: String,
    /// Whether the backend can execute right now.
    pub available: bool,
    /// Honest readiness state.
    pub state: VisionBackendState,
    /// Human-readable status detail.
    pub detail: String,
    /// Resolved local executable or shared library path when found.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Optional remediation hint when not active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

/// Installation and checksum verification state for one curated vision model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VisionModelStatus {
    /// Model registry identifier.
    pub id: String,
    /// Model display name.
    pub name: String,
    /// Functional model category.
    pub kind: VisionModelKind,
    /// SPDX permissive license (`Apache-2.0` or `MIT`).
    pub license: String,
    /// Target filename in the vision cache directory.
    pub filename: String,
    /// Full local path inside the vision cache directory.
    pub path: String,
    /// Whether a regular file exists at `path`.
    pub installed: bool,
    /// Whether the installed file matches the pinned `expected_bytes` and `SHA-256` digest.
    pub verified: bool,
    /// Actual file byte size when installed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// Expected verified byte size.
    pub expected_bytes: u64,
    /// Expected lowercase `SHA-256` hex digest.
    pub sha256: String,
}

/// Aggregate local vision readiness report surfaced by `phone setup vision --status` and `phone doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VisionStatusReport {
    /// Active vision cache directory path.
    pub cache_dir: String,
    /// Whether the vision cache directory currently exists.
    pub cache_dir_exists: bool,
    /// Whether local hybrid vision can run right now (always `true` via built-in UI box detector).
    pub ready_for_hybrid: bool,
    /// Whether at least one zero-key local OCR backend is actively ready.
    pub ocr_ready: bool,
    /// Discovered dynamic `ONNX Runtime` shared library path, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub onnx_dylib_path: Option<String>,
    /// Discovered local `ONNX Runtime` runner binary (`PHONE_CLI_VISION_ONNX_BIN`), if configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub onnx_runner_path: Option<String>,
    /// Number of registry models present and verified by `SHA-256`.
    pub verified_model_count: usize,
    /// Total number of curated models in the registry.
    pub total_registry_models: usize,
    /// Per-backend local vision availability.
    pub backends: Vec<VisionBackendStatus>,
    /// Per-model installation and `SHA-256` verification status.
    pub models: Vec<VisionModelStatus>,
}

/// Outcome of installing or checking one model during `phone setup vision`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VisionModelInstallItem {
    /// Model registry identifier.
    pub id: String,
    /// Model display name.
    pub name: String,
    /// SPDX license identifier.
    pub license: String,
    /// Pinned download URL.
    pub url: String,
    /// Local destination path.
    pub path: String,
    /// Outcome (`installed`, `already_installed`, or `planned`).
    pub action: String,
    /// Verified or expected byte count.
    pub bytes: u64,
    /// Verified or expected `SHA-256` digest.
    pub sha256: String,
}

/// One detected visual or OCR UI target in screen or image coordinates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VisionBox {
    /// Recognized text when provided by an OCR backend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Optional semantic label or description for unlabeled controls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Coarse UI role (`text`, `button`, `icon`, or `control`).
    pub role: String,
    /// Axis-aligned bounding rectangle `[x, y, width, height]`.
    pub bounds: Frame,
    /// Detection confidence in `0.0..=1.0`.
    pub confidence: f32,
    /// Backend that produced this detection (`apple-vision`, `onnx-runtime`, `tesseract`, `contrast-ui-box`).
    pub source: String,
}

/// Summary of fusing native AX elements with local vision detections.
#[derive(Debug, Clone, PartialEq)]
pub struct FusionResult {
    /// Fused [`RawScreen`] ready for `InteractEngine` generational `e0..eN` ref stamping.
    pub screen: RawScreen,
    /// Number of original AX elements preserved untouched.
    pub ax_count: usize,
    /// Number of raw vision detections considered.
    pub vision_input_count: usize,
    /// Number of vision detections appended after deduplication.
    pub added_count: usize,
    /// Number of vision detections suppressed because they duplicated AX or higher-priority boxes.
    pub deduplicated_count: usize,
}

/// Result of running the full local hybrid vision pipeline against an AX screen and PNG screenshot.
#[derive(Debug, Clone, PartialEq)]
pub struct HybridVisionResult {
    /// Fused screen ready to stamp with `seq` and `e0..eN`.
    pub fusion: FusionResult,
    /// Backends that executed during this hybrid read.
    pub backends_used: Vec<String>,
    /// Decoded PNG image dimensions `(width, height)`.
    pub image_size: (u32, u32),
}

/// Compact serializable summary of a hybrid vision pass attached to snapshot JSON outputs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HybridVisionSummary {
    /// Local vision backends that executed.
    pub backends_used: Vec<String>,
    /// Original accessibility elements preserved untouched.
    pub ax_elements: usize,
    /// Raw vision detections considered before deduplication.
    pub vision_detected: usize,
    /// New visual/OCR elements appended as generational refs.
    pub added_elements: usize,
    /// Redundant detections dropped by `IoU` or text matching.
    pub deduplicated_elements: usize,
    /// Screenshot pixel width analyzed.
    pub image_width: u32,
    /// Screenshot pixel height analyzed.
    pub image_height: u32,
}

impl HybridVisionResult {
    /// Converts this full fusion result into a compact [`HybridVisionSummary`].
    #[must_use]
    pub fn summary(&self) -> HybridVisionSummary {
        HybridVisionSummary {
            backends_used: self.backends_used.clone(),
            ax_elements: self.fusion.ax_count,
            vision_detected: self.fusion.vision_input_count,
            added_elements: self.fusion.added_count,
            deduplicated_elements: self.fusion.deduplicated_count,
            image_width: self.image_size.0,
            image_height: self.image_size.1,
        }
    }
}

/// Attaches `read` mode and optional hybrid vision summary metadata onto a snapshot [`CommandOutput`].
pub fn attach_hybrid_vision_metadata(
    output: &mut CommandOutput,
    read_mode: SnapshotReadMode,
    summary: Option<&HybridVisionSummary>,
) {
    if let Value::Object(map) = &mut output.json {
        map.insert("read".to_string(), json!(read_mode.as_str()));
        if let Some(meta) = summary {
            if let Ok(val) = serde_json::to_value(meta) {
                map.insert("vision".to_string(), val);
            }
        }
    }
    if let Some(meta) = summary {
        if meta.added_elements > 0 {
            let _ = write!(
                output.text,
                "\nvision: +{} target(s) fused via {} ({} AX + {} vision)",
                meta.added_elements,
                meta.backends_used.join(", "),
                meta.ax_elements,
                meta.added_elements
            );
        }
    }
}

/// Decoded 8-bit `RGBA` image buffer produced by [`decode_png_rgba`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaImage {
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
    /// Packed `RGBA` pixels (`width * height * 4` bytes, row-major top-to-bottom).
    pub pixels: Vec<u8>,
}

/// Configurable download spec used internally for both registry models and unit tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelDownloadSpec {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) license: String,
    pub(crate) filename: String,
    pub(crate) url: String,
    pub(crate) expected_bytes: u64,
    pub(crate) max_bytes: u64,
    pub(crate) sha256: String,
}

impl From<&VisionModelSpec> for ModelDownloadSpec {
    fn from(spec: &VisionModelSpec) -> Self {
        Self {
            id: spec.id.to_string(),
            name: spec.name.to_string(),
            license: spec.license.to_string(),
            filename: spec.filename.to_string(),
            url: spec.url.to_string(),
            expected_bytes: spec.expected_bytes,
            max_bytes: spec.max_bytes,
            sha256: spec.sha256.to_string(),
        }
    }
}

/// Transport policy governing allowed schemes during model download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DownloadSchemePolicy {
    /// Production default: strictly `https://` on initial request and every redirect hop.
    StrictHttpsOnly,
    /// Test-only loopback `http://127.0.0.1` / `http://[::1]` transport (still refuses non-loopback `http://`).
    #[cfg(test)]
    LoopbackHttpForTests,
}

/// Executes `phone setup vision` or `phone vision setup|status`.
///
/// # Errors
///
/// Returns [`CliError`] on invalid options, symlink violations, non-HTTPS URLs/redirects,
/// network failures, or `SHA-256` verification failures.
pub fn run_vision_command(
    _global: &GlobalOptions,
    action: &VisionAction,
) -> Result<CommandOutput, CliError> {
    match action {
        VisionAction::Status { dir } => {
            let cache_dir = resolve_vision_cache_dir(dir.as_deref())?;
            let report = probe_vision_status(&cache_dir)?;
            let text = format_vision_status_text(&report);
            let json_val = serde_json::to_value(&report).map_err(|err| {
                CliError::runtime("serialize_error", format!("failed to encode status: {err}"))
            })?;
            Ok(CommandOutput::ok(text, json_val))
        }
        VisionAction::Setup {
            model,
            dir,
            status,
            dry_run,
        } => {
            let cache_dir = resolve_vision_cache_dir(dir.as_deref())?;
            if *status {
                let report = probe_vision_status(&cache_dir)?;
                let text = format_vision_status_text(&report);
                let json_val = serde_json::to_value(&report).map_err(|err| {
                    CliError::runtime("serialize_error", format!("failed to encode status: {err}"))
                })?;
                return Ok(CommandOutput::ok(text, json_val));
            }

            let selected = resolve_model_selection(model.as_deref())?;
            let mut items = Vec::with_capacity(selected.len());
            for spec in selected {
                let dl = ModelDownloadSpec::from(spec);
                let item = install_model_with_policy(
                    &dl,
                    &cache_dir,
                    *dry_run,
                    DownloadSchemePolicy::StrictHttpsOnly,
                )?;
                items.push(item);
            }

            let post_status = probe_vision_status(&cache_dir)?;
            let mut text = String::new();
            let heading = if *dry_run {
                "vision setup dry-run (no files downloaded):"
            } else {
                "vision setup complete:"
            };
            let _ = writeln!(text, "{heading}");
            let _ = writeln!(text, "cache dir: {}", cache_dir.display());
            for item in &items {
                let _ = writeln!(
                    text,
                    "  [{}] {} ({}, {} bytes, sha256={}...)",
                    item.action,
                    item.id,
                    item.license,
                    item.bytes,
                    &item.sha256[..12]
                );
            }
            let active_backends: Vec<&str> = post_status
                .backends
                .iter()
                .filter(|b| b.available)
                .map(|b| b.id.as_str())
                .collect();
            let _ = write!(
                text,
                "active backends: {}",
                if active_backends.is_empty() {
                    "none".to_string()
                } else {
                    active_backends.join(", ")
                }
            );

            Ok(CommandOutput::ok(
                text,
                json!({
                    "dryRun": dry_run,
                    "cacheDir": cache_dir.to_string_lossy(),
                    "models": items,
                    "status": post_status,
                }),
            ))
        }
    }
}

/// Probes all local vision backends and curated model checksums in `cache_dir` (zero network).
///
/// # Errors
///
/// Returns [`CliError`] if `cache_dir` contains a symbolic link component.
#[allow(clippy::too_many_lines)]
pub fn probe_vision_status(cache_dir: &Path) -> Result<VisionStatusReport, CliError> {
    let resolved = resolve_dir_path(cache_dir);
    check_no_symlink_components(&resolved, "vision cache directory")?;
    let cache_dir_meta = check_not_symlink(&resolved, "vision cache directory")?;
    let cache_dir_exists = cache_dir_meta.as_ref().is_some_and(fs::Metadata::is_dir);
    let cache_dir_trusted = cache_dir_meta
        .as_ref()
        .is_some_and(|meta| meta.is_dir() && has_owner_only_dir_mode(meta));

    let mut models = Vec::with_capacity(VISION_MODEL_REGISTRY.len());
    let mut verified_model_count = 0usize;
    let mut has_verified_ocr_pack = false;
    let mut has_verified_v4_det = false;
    let mut has_verified_v4_rec = false;
    let mut has_verified_v3_det = false;
    let mut has_verified_v3_rec = false;
    let mut has_verified_ui_det = false;

    for spec in VISION_MODEL_REGISTRY {
        let model_path = resolved.join(spec.filename);
        let (installed, verified, size_bytes) = if cache_dir_exists {
            let (inst, file_verified, sz) =
                inspect_installed_model_file(&model_path, spec.expected_bytes, spec.sha256)?;
            (inst, cache_dir_trusted && file_verified, sz)
        } else {
            (false, false, None)
        };
        if verified {
            verified_model_count += 1;
            match spec.id {
                "ppocr-v4-det" => has_verified_v4_det = true,
                "ppocr-v4-rec" => has_verified_v4_rec = true,
                "ppocr-v3-en-det" => has_verified_v3_det = true,
                "ppocr-v3-en-rec" => has_verified_v3_rec = true,
                "rtdetr-r18vd-int8" => has_verified_ui_det = true,
                _ => {}
            }
        }
        models.push(VisionModelStatus {
            id: spec.id.to_string(),
            name: spec.name.to_string(),
            kind: spec.kind,
            license: spec.license.to_string(),
            filename: spec.filename.to_string(),
            path: model_path.to_string_lossy().into_owned(),
            installed,
            verified,
            size_bytes,
            expected_bytes: spec.expected_bytes,
            sha256: spec.sha256.to_string(),
        });
    }
    if (has_verified_v4_det && has_verified_v4_rec) || (has_verified_v3_det && has_verified_v3_rec)
    {
        has_verified_ocr_pack = true;
    }

    let onnx_dylib = discover_onnx_runtime_dylib(&resolved);
    let onnx_runner = discover_onnx_runner_bin();
    let tesseract_bin = find_executable_on_path("tesseract");
    let apple_vision_backend = probe_apple_vision_backend();

    let onnx_has_models = has_verified_ocr_pack || has_verified_ui_det;
    let onnx_backend = match (onnx_runner.as_ref(), onnx_dylib.as_ref(), onnx_has_models) {
        (Some(runner), _, true) => {
            let mut caps = Vec::new();
            if has_verified_ocr_pack {
                caps.push("OCR");
            }
            if has_verified_ui_det {
                caps.push("UI detector");
            }
            VisionBackendStatus {
                id: "onnx-runtime".to_string(),
                available: true,
                state: VisionBackendState::Active,
                detail: format!(
                    "ONNX worker and {verified_model_count} verified Apache-2.0 model(s) ready ({})",
                    caps.join(" + ")
                ),
                path: Some(runner.to_string_lossy().into_owned()),
                fix: None,
            }
        }
        (None, Some(dylib), true) => VisionBackendStatus {
            id: "onnx-runtime".to_string(),
            available: false,
            state: VisionBackendState::AwaitingRuntime,
            detail: format!(
                "{verified_model_count} verified model(s) and libonnxruntime installed, but ONNX worker is missing (set {VISION_ONNX_BIN_ENV})"
            ),
            path: Some(dylib.to_string_lossy().into_owned()),
            fix: Some(format!(
                "Export {VISION_ONNX_BIN_ENV}=/path/to/onnx-vision-worker to enable ONNX inference (or install tesseract / use macOS Apple Vision for zero-config local OCR)."
            )),
        },
        (None, None, true) => VisionBackendStatus {
            id: "onnx-runtime".to_string(),
            available: false,
            state: VisionBackendState::AwaitingRuntime,
            detail: format!(
                "{verified_model_count} verified Apache-2.0 model(s) installed, but ONNX worker ({VISION_ONNX_BIN_ENV}) and dynamic libonnxruntime are missing"
            ),
            path: None,
            fix: Some(format!(
                "Install libonnxruntime dynamically into {} (or set {ORT_DYLIB_PATH_ENV}) and export {VISION_ONNX_BIN_ENV}=/path/to/onnx-vision-worker.",
                resolved.display()
            )),
        },
        (Some(runner), _, false) => VisionBackendStatus {
            id: "onnx-runtime".to_string(),
            available: false,
            state: VisionBackendState::AwaitingModels,
            detail: "ONNX worker configured, awaiting verified Apache-2.0 models".to_string(),
            path: Some(runner.to_string_lossy().into_owned()),
            fix: Some(
                "Run `phone setup vision` to download SHA-256 verified Apache-2.0 ONNX models."
                    .to_string(),
            ),
        },
        (None, Some(dylib), false) => VisionBackendStatus {
            id: "onnx-runtime".to_string(),
            available: false,
            state: VisionBackendState::AwaitingModels,
            detail: format!(
                "dynamic libonnxruntime detected, awaiting verified Apache-2.0 models and ONNX worker ({VISION_ONNX_BIN_ENV})"
            ),
            path: Some(dylib.to_string_lossy().into_owned()),
            fix: Some(format!(
                "Run `phone setup vision` to download verified models and export {VISION_ONNX_BIN_ENV}=/path/to/onnx-vision-worker."
            )),
        },
        (None, None, false) => VisionBackendStatus {
            id: "onnx-runtime".to_string(),
            available: false,
            state: VisionBackendState::NotConfigured,
            detail: format!(
                "opt-in ONNX models and ONNX worker ({VISION_ONNX_BIN_ENV}) not installed"
            ),
            path: None,
            fix: Some(format!(
                "Run `phone setup vision` to download verified Apache-2.0 ONNX models and configure {VISION_ONNX_BIN_ENV}."
            )),
        },
    };

    let tesseract_backend = if let Some(bin) = tesseract_bin {
        VisionBackendStatus {
            id: "tesseract".to_string(),
            available: true,
            state: VisionBackendState::Active,
            detail: "local tesseract TSV OCR ready on PATH (zero API key)".to_string(),
            path: Some(bin.to_string_lossy().into_owned()),
            fix: None,
        }
    } else {
        VisionBackendStatus {
            id: "tesseract".to_string(),
            available: false,
            state: VisionBackendState::Unavailable,
            detail: "tesseract not found on PATH".to_string(),
            path: None,
            fix: Some(
                "Optional local OCR fallback: install tesseract (brew install tesseract / apt install tesseract-ocr)."
                    .to_string(),
            ),
        }
    };

    let contrast_backend = VisionBackendStatus {
        id: "contrast-ui-box".to_string(),
        available: true,
        state: VisionBackendState::Active,
        detail: "built-in pure-Rust PNG contrast/connected-component UI box detector active (zero deps, zero API key)".to_string(),
        path: None,
        fix: None,
    };

    let ocr_ready = apple_vision_backend.available
        || (onnx_backend.available && has_verified_ocr_pack)
        || tesseract_backend.available;

    let backends = vec![
        apple_vision_backend,
        onnx_backend,
        tesseract_backend,
        contrast_backend,
    ];

    Ok(VisionStatusReport {
        cache_dir: resolved.to_string_lossy().into_owned(),
        cache_dir_exists,
        ready_for_hybrid: true,
        ocr_ready,
        onnx_dylib_path: onnx_dylib.map(|p| p.to_string_lossy().into_owned()),
        onnx_runner_path: onnx_runner.map(|p| p.to_string_lossy().into_owned()),
        verified_model_count,
        total_registry_models: VISION_MODEL_REGISTRY.len(),
        backends,
        models,
    })
}

fn format_vision_status_text(report: &VisionStatusReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "vision cache: {} ({})",
        report.cache_dir,
        if report.cache_dir_exists {
            "exists"
        } else {
            "not created yet"
        }
    );
    let _ = writeln!(out, "backends:");
    for b in &report.backends {
        let _ = writeln!(out, "  [{}] {}: {}", b.state.as_str(), b.id, b.detail);
        if let Some(fix) = &b.fix {
            let _ = writeln!(out, "       fix: {fix}");
        }
    }
    let _ = writeln!(
        out,
        "models ({}/{} verified):",
        report.verified_model_count, report.total_registry_models
    );
    for m in &report.models {
        let state = if m.verified {
            "verified"
        } else if m.installed {
            "checksum-mismatch"
        } else {
            "not-installed"
        };
        let _ = writeln!(
            out,
            "  [{}] {} ({}, {} bytes)",
            state, m.id, m.license, m.expected_bytes
        );
    }
    out.trim_end().to_string()
}

fn probe_apple_vision_backend() -> VisionBackendStatus {
    #[cfg(target_os = "macos")]
    {
        let swift = Path::new("/usr/bin/swift");
        if swift.is_file() {
            VisionBackendStatus {
                id: "apple-vision".to_string(),
                available: true,
                state: VisionBackendState::Active,
                detail: "macOS native Apple Vision (VNRecognizeTextRequest) ready via /usr/bin/swift (zero API key)".to_string(),
                path: Some(swift.to_string_lossy().into_owned()),
                fix: None,
            }
        } else if let Some(bin) = find_executable_on_path("swift") {
            VisionBackendStatus {
                id: "apple-vision".to_string(),
                available: true,
                state: VisionBackendState::Active,
                detail: "macOS native Apple Vision (VNRecognizeTextRequest) ready via swift on PATH (zero API key)".to_string(),
                path: Some(bin.to_string_lossy().into_owned()),
                fix: None,
            }
        } else {
            VisionBackendStatus {
                id: "apple-vision".to_string(),
                available: false,
                state: VisionBackendState::Unavailable,
                detail: "swift runtime not found for macOS Apple Vision bridge".to_string(),
                path: None,
                fix: Some(
                    "Install macOS Command Line Tools (`xcode-select --install`).".to_string(),
                ),
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        VisionBackendStatus {
            id: "apple-vision".to_string(),
            available: false,
            state: VisionBackendState::Unavailable,
            detail: "macOS only (Apple Vision framework)".to_string(),
            path: None,
            fix: None,
        }
    }
}

/// Discovers an opt-in dynamic `ONNX Runtime` shared library without statically linking it.
#[must_use]
pub fn discover_onnx_runtime_dylib(cache_dir: &Path) -> Option<PathBuf> {
    if let Ok(raw) = std::env::var(ORT_DYLIB_PATH_ENV) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed);
            if is_valid_regular_dylib(&candidate) {
                return Some(candidate);
            }
        }
    }

    let search_dirs: Vec<PathBuf> = vec![
        cache_dir.to_path_buf(),
        PathBuf::from("/opt/homebrew/lib"),
        PathBuf::from("/usr/local/lib"),
        PathBuf::from("/usr/lib"),
        PathBuf::from("/usr/lib/x86_64-linux-gnu"),
        PathBuf::from("/usr/lib/aarch64-linux-gnu"),
    ];
    let exact_names: &[&str] = if cfg!(target_os = "macos") {
        &["libonnxruntime.dylib"]
    } else if cfg!(target_os = "windows") {
        &["onnxruntime.dll"]
    } else {
        &["libonnxruntime.so", "libonnxruntime.so.1"]
    };

    for dir in &search_dirs {
        for name in exact_names {
            let candidate = dir.join(name);
            if is_valid_regular_dylib(&candidate) {
                return Some(candidate);
            }
        }
        if let Ok(entries) = fs::read_dir(dir) {
            let mut versioned: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name().and_then(|n| n.to_str()).is_some_and(|name| {
                        (name.starts_with("libonnxruntime.")
                            && (name.contains(".so")
                                || Path::new(name)
                                    .extension()
                                    .is_some_and(|ext| ext.eq_ignore_ascii_case("dylib"))))
                            || name.eq_ignore_ascii_case("onnxruntime.dll")
                    }) && is_valid_regular_dylib(p)
                })
                .collect();
            versioned.sort();
            if let Some(found) = versioned.into_iter().next() {
                return Some(found);
            }
        }
    }
    None
}

fn discover_onnx_runner_bin() -> Option<PathBuf> {
    let raw = std::env::var(VISION_ONNX_BIN_ENV).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let path = PathBuf::from(trimmed);
    let meta = fs::metadata(&path).ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    Some(path)
}

fn is_valid_regular_dylib(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| {
            let lower = name.to_ascii_lowercase();
            let ext_match = Path::new(name).extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("dylib")
                    || ext.eq_ignore_ascii_case("dll")
                    || ext.eq_ignore_ascii_case("so")
            });
            ext_match || lower.contains(".so.")
        })
}

#[cfg(unix)]
pub(crate) fn current_effective_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                let mut fields = rest.split_whitespace();
                let _real = fields.next();
                if let Some(effective) = fields.next() {
                    if let Ok(uid) = effective.parse::<u32>() {
                        return Some(uid);
                    }
                }
            }
        }
    }
    if let Ok(meta) = fs::metadata("/proc/self") {
        return Some(meta.uid());
    }
    let out = std::process::Command::new("/usr/bin/id")
        .arg("-u")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout)
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
}

pub(crate) fn verify_unix_owner_and_mode_for_uid(
    meta: &fs::Metadata,
    path: &Path,
    label: &str,
    expected_mode: u32,
    expected_uid: Option<u32>,
) -> Result<(), CliError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mode = meta.permissions().mode() & 0o7777;
        if mode != expected_mode {
            return Err(CliError::runtime(
                "integrity_error",
                format!(
                    "{label} has unsafe permissions ({mode:04o}, expected {expected_mode:04o}): {}",
                    path.display()
                ),
            ));
        }
        let my_uid = expected_uid.ok_or_else(|| {
            CliError::runtime(
                "integrity_error",
                format!(
                    "unable to determine current user UID to verify ownership of {label}: {}",
                    path.display()
                ),
            )
        })?;
        if meta.uid() != my_uid {
            return Err(CliError::runtime(
                "integrity_error",
                format!(
                    "{label} is owned by uid {} (expected {}): {}",
                    meta.uid(),
                    my_uid,
                    path.display()
                ),
            ));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (meta, path, label, expected_mode, expected_uid);
        Ok(())
    }
}

fn has_owner_only_file_mode(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        verify_unix_owner_and_mode_for_uid(
            meta,
            Path::new(""),
            "vision model file",
            0o600,
            current_effective_uid(),
        )
        .is_ok()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

fn has_owner_only_dir_mode(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        verify_unix_owner_and_mode_for_uid(
            meta,
            Path::new(""),
            "vision cache directory",
            0o700,
            current_effective_uid(),
        )
        .is_ok()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

fn inspect_installed_model_file(
    path: &Path,
    expected_bytes: u64,
    expected_sha256: &str,
) -> Result<(bool, bool, Option<u64>), CliError> {
    let Some(meta) = check_not_symlink(path, "vision model file")? else {
        return Ok((false, false, None));
    };
    if !meta.is_file() {
        return Err(CliError::bad_request(
            "unsafe_path",
            format!(
                "vision model path is not a regular file: {}",
                path.display()
            ),
        ));
    }
    let len = meta.len();
    if !has_owner_only_file_mode(&meta) {
        return Ok((true, false, Some(len)));
    }
    if expected_bytes > 0 && len != expected_bytes {
        return Ok((true, false, Some(len)));
    }
    let digest = sha256_file_hex(path)?;
    let verified = digest == expected_sha256;
    Ok((true, verified, Some(len)))
}

/// Verified individual model file paths ready to be passed to an out-of-process ONNX worker.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct VerifiedOnnxModels {
    pub(crate) ocr_det: Option<PathBuf>,
    pub(crate) ocr_rec: Option<PathBuf>,
    pub(crate) ocr_keys: Option<PathBuf>,
    pub(crate) ui_det: Option<PathBuf>,
}

impl VerifiedOnnxModels {
    pub(crate) const fn has_ocr(&self) -> bool {
        self.ocr_det.is_some() && self.ocr_rec.is_some()
    }

    pub(crate) const fn has_ui(&self) -> bool {
        self.ui_det.is_some()
    }

    pub(crate) const fn has_any(&self) -> bool {
        self.has_ocr() || self.has_ui()
    }

    pub(crate) fn ocr_only(&self) -> Self {
        Self {
            ocr_det: self.ocr_det.clone(),
            ocr_rec: self.ocr_rec.clone(),
            ocr_keys: self.ocr_keys.clone(),
            ui_det: None,
        }
    }

    pub(crate) fn ui_only(&self) -> Self {
        Self {
            ocr_det: None,
            ocr_rec: None,
            ocr_keys: None,
            ui_det: self.ui_det.clone(),
        }
    }
}

fn verify_cached_model_file_strict(
    path: &Path,
    model_id: &str,
    expected_bytes: u64,
    expected_sha256: &str,
) -> Result<Option<PathBuf>, CliError> {
    let Some(meta) = check_not_symlink(path, "vision model file")? else {
        return Ok(None);
    };
    if !meta.is_file() {
        return Err(CliError::runtime(
            "integrity_error",
            format!(
                "cached vision model \"{model_id}\" is not a regular file: {}",
                path.display()
            ),
        ));
    }
    #[cfg(unix)]
    let expected_uid = current_effective_uid();
    #[cfg(not(unix))]
    let expected_uid = None;
    verify_unix_owner_and_mode_for_uid(
        &meta,
        path,
        &format!("cached vision model \"{model_id}\""),
        0o600,
        expected_uid,
    )?;
    let actual_bytes = meta.len();
    if expected_bytes > 0 && actual_bytes != expected_bytes {
        return Err(CliError::runtime(
            "integrity_error",
            format!(
                "cached vision model \"{model_id}\" byte-size mismatch (expected {expected_bytes}, found {actual_bytes}): {}",
                path.display()
            ),
        ));
    }
    let actual_sha = sha256_file_hex(path)?;
    if actual_sha != expected_sha256 {
        return Err(CliError::runtime(
            "integrity_error",
            format!(
                "cached vision model \"{model_id}\" SHA-256 verification failed (expected {expected_sha256}, got {actual_sha}): {}",
                path.display()
            ),
        ));
    }
    Ok(Some(path.to_path_buf()))
}

pub(crate) fn collect_verified_onnx_models_for_specs(
    cache_dir: &Path,
    specs: &[VisionModelSpec],
) -> Result<VerifiedOnnxModels, CliError> {
    check_no_parent_dir_components(cache_dir, "vision cache directory")?;
    let resolved = resolve_dir_path(cache_dir);
    check_no_symlink_components(&resolved, "vision cache directory")?;
    let Some(dir_meta) = check_not_symlink(&resolved, "vision cache directory")? else {
        return Ok(VerifiedOnnxModels::default());
    };
    if !dir_meta.is_dir() {
        return Err(CliError::bad_request(
            "unsafe_path",
            format!(
                "vision cache directory is not a directory: {}",
                resolved.display()
            ),
        ));
    }
    #[cfg(unix)]
    let expected_uid = current_effective_uid();
    #[cfg(not(unix))]
    let expected_uid = None;
    verify_unix_owner_and_mode_for_uid(
        &dir_meta,
        &resolved,
        "vision cache directory",
        0o700,
        expected_uid,
    )?;

    let mut verified_by_id: BTreeMap<&str, PathBuf> = BTreeMap::new();
    let mut fallback_det: Option<PathBuf> = None;
    let mut fallback_rec: Option<PathBuf> = None;
    let mut fallback_keys: Option<PathBuf> = None;
    let mut ui_det: Option<PathBuf> = None;

    for spec in specs {
        let model_path = resolved.join(spec.filename);
        if let Some(verified_path) =
            verify_cached_model_file_strict(&model_path, spec.id, spec.expected_bytes, spec.sha256)?
        {
            verified_by_id.insert(spec.id, verified_path.clone());
            match spec.kind {
                VisionModelKind::OcrDetector if fallback_det.is_none() => {
                    fallback_det = Some(verified_path);
                }
                VisionModelKind::OcrRecognizer if fallback_rec.is_none() => {
                    fallback_rec = Some(verified_path);
                }
                VisionModelKind::OcrDictionary if fallback_keys.is_none() => {
                    fallback_keys = Some(verified_path);
                }
                VisionModelKind::UiDetector if ui_det.is_none() => {
                    ui_det = Some(verified_path);
                }
                _ => {}
            }
        }
    }

    let (ocr_det, ocr_rec, ocr_keys) = if let (Some(det), Some(rec)) = (
        verified_by_id.get("ppocr-v4-det"),
        verified_by_id.get("ppocr-v4-rec"),
    ) {
        (
            Some(det.clone()),
            Some(rec.clone()),
            verified_by_id.get("ppocr-v4-keys").cloned(),
        )
    } else if let (Some(det), Some(rec)) = (
        verified_by_id.get("ppocr-v3-en-det"),
        verified_by_id.get("ppocr-v3-en-rec"),
    ) {
        (
            Some(det.clone()),
            Some(rec.clone()),
            verified_by_id.get("ppocr-en-keys").cloned(),
        )
    } else {
        (fallback_det, fallback_rec, fallback_keys)
    };

    if let Some(curated_ui) = verified_by_id.get("rtdetr-r18vd-int8") {
        ui_det = Some(curated_ui.clone());
    }

    Ok(VerifiedOnnxModels {
        ocr_det,
        ocr_rec,
        ocr_keys,
        ui_det,
    })
}

pub(crate) fn validate_download_url(
    raw: &str,
    policy: DownloadSchemePolicy,
) -> Result<Url, CliError> {
    let trimmed = raw.trim();
    let parsed = Url::parse(trimmed).map_err(|err| {
        CliError::bad_request("invalid_url", format!("invalid model URL \"{raw}\": {err}"))
    })?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(CliError::bad_request(
            "invalid_url",
            "model URLs must not contain embedded credentials",
        ));
    }
    let Some(host) = parsed.host() else {
        return Err(CliError::bad_request(
            "invalid_url",
            format!("model URL is missing a host: {raw}"),
        ));
    };
    match policy {
        DownloadSchemePolicy::StrictHttpsOnly => {
            if parsed.scheme() != "https" {
                return Err(CliError::bad_request(
                    "insecure_url",
                    format!(
                        "refusing non-HTTPS model URL \"{raw}\": only https:// downloads are allowed"
                    ),
                ));
            }
        }
        #[cfg(test)]
        DownloadSchemePolicy::LoopbackHttpForTests => {
            if parsed.scheme() != "https" {
                let is_loopback = matches!(
                    host,
                    url::Host::Ipv4(ip) if ip.is_loopback()
                ) || matches!(
                    host,
                    url::Host::Ipv6(ip) if ip.is_loopback()
                );
                if parsed.scheme() != "http" || !is_loopback {
                    return Err(CliError::bad_request(
                        "insecure_url",
                        format!("refusing non-HTTPS model URL \"{raw}\""),
                    ));
                }
            }
        }
    }
    let _ = host;
    Ok(parsed)
}

fn validate_model_filename(name: &str) -> Result<(), CliError> {
    if name.is_empty()
        || name.starts_with('.')
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name == ".."
    {
        return Err(CliError::bad_request(
            "unsafe_path",
            format!("invalid vision model filename \"{name}\""),
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
pub(crate) fn install_model_with_policy(
    spec: &ModelDownloadSpec,
    cache_dir: &Path,
    dry_run: bool,
    policy: DownloadSchemePolicy,
) -> Result<VisionModelInstallItem, CliError> {
    if !is_permissive_model_license(&spec.license) {
        return Err(CliError::bad_request(
            "disallowed_license",
            format!(
                "refusing model \"{}\" with non-permissive license \"{}\": only Apache-2.0 and MIT models are allowed",
                spec.id, spec.license
            ),
        ));
    }
    if !is_valid_sha256_hex(&spec.sha256) {
        return Err(CliError::bad_request(
            "missing_checksum",
            format!(
                "refusing model \"{}\" without a valid 64-character lowercase SHA-256 digest",
                spec.id
            ),
        ));
    }
    validate_model_filename(&spec.filename)?;
    if spec.max_bytes == 0 || (spec.expected_bytes > 0 && spec.expected_bytes > spec.max_bytes) {
        return Err(CliError::bad_request(
            "invalid_bounds",
            format!("invalid size bounds for model \"{}\"", spec.id),
        ));
    }
    let initial_url = validate_download_url(&spec.url, policy)?;

    let resolved_dir = resolve_dir_path(cache_dir);
    check_no_parent_dir_components(cache_dir, "vision cache directory")?;
    check_no_symlink_components(&resolved_dir, "vision cache directory")?;
    let dest_path = resolved_dir.join(&spec.filename);

    if resolved_dir.exists() {
        let (_, verified, size) =
            inspect_installed_model_file(&dest_path, spec.expected_bytes, &spec.sha256)?;
        if verified {
            if !dry_run {
                ensure_private_dir(&resolved_dir, "vision cache directory")?;
            }
            return Ok(VisionModelInstallItem {
                id: spec.id.clone(),
                name: spec.name.clone(),
                license: spec.license.clone(),
                url: spec.url.clone(),
                path: dest_path.to_string_lossy().into_owned(),
                action: "already_installed".to_string(),
                bytes: size.unwrap_or(spec.expected_bytes),
                sha256: spec.sha256.clone(),
            });
        }
    }

    if dry_run {
        return Ok(VisionModelInstallItem {
            id: spec.id.clone(),
            name: spec.name.clone(),
            license: spec.license.clone(),
            url: spec.url.clone(),
            path: dest_path.to_string_lossy().into_owned(),
            action: "planned".to_string(),
            bytes: spec.expected_bytes,
            sha256: spec.sha256.clone(),
        });
    }

    ensure_private_dir(&resolved_dir, "vision cache directory")?;
    if let Some(meta) = check_not_symlink(&dest_path, "vision model file")? {
        if !meta.is_file() {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!(
                    "vision model path is not a regular file: {}",
                    dest_path.display()
                ),
            ));
        }
    }

    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(DOWNLOAD_TIMEOUT))
        .build()
        .new_agent();

    let mut current_url = initial_url;
    let mut response_opt = None;
    for hop in 0..=MAX_DOWNLOAD_REDIRECTS {
        let resp = agent.get(current_url.as_str()).call().map_err(|err| {
            CliError::runtime(
                "download_error",
                format!("failed to download model \"{}\": {err}", spec.id),
            )
        })?;
        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if hop == MAX_DOWNLOAD_REDIRECTS {
                return Err(CliError::runtime(
                    "download_error",
                    format!(
                        "model \"{}\" exceeded maximum redirect limit ({MAX_DOWNLOAD_REDIRECTS})",
                        spec.id
                    ),
                ));
            }
            let loc = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| {
                    CliError::runtime(
                        "download_error",
                        format!(
                            "redirect ({status}) for model \"{}\" missing Location header",
                            spec.id
                        ),
                    )
                })?;
            let resolved_redirect = current_url.join(loc).map_err(|err| {
                CliError::runtime(
                    "download_error",
                    format!("invalid redirect Location \"{loc}\": {err}"),
                )
            })?;
            // INVARIANT: every redirect hop must strictly satisfy the HTTPS-only scheme policy.
            current_url =
                validate_download_url(resolved_redirect.as_str(), policy).map_err(|e| {
                    CliError::bad_request(
                        "insecure_redirect",
                        format!("refusing redirect for model \"{}\": {}", spec.id, e.message),
                    )
                })?;
            continue;
        }
        if status != 200 {
            return Err(CliError::runtime(
                "download_error",
                format!(
                    "model \"{}\" download returned HTTP {status} from {}",
                    spec.id, current_url
                ),
            ));
        }
        response_opt = Some(resp);
        break;
    }

    let mut resp = response_opt.ok_or_else(|| {
        CliError::runtime(
            "download_error",
            format!("model \"{}\" download failed to settle", spec.id),
        )
    })?;

    if let Some(len_hdr) = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        if len_hdr > spec.max_bytes {
            return Err(CliError::runtime(
                "size_limit_exceeded",
                format!(
                    "model \"{}\" Content-Length {len_hdr} exceeds maximum allowed {} bytes",
                    spec.id, spec.max_bytes
                ),
            ));
        }
        if spec.expected_bytes > 0 && len_hdr != spec.expected_bytes {
            return Err(CliError::runtime(
                "size_mismatch",
                format!(
                    "model \"{}\" Content-Length {len_hdr} does not match expected {} bytes",
                    spec.id, spec.expected_bytes
                ),
            ));
        }
    }

    let seq = VISION_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let staging_path = resolved_dir.join(format!(
        ".{}.staging.{}.{seq}",
        spec.filename,
        std::process::id()
    ));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut staging_file = opts.open(&staging_path).map_err(|err| {
        CliError::runtime(
            "io_error",
            format!(
                "failed to create staging file {}: {err}",
                staging_path.display()
            ),
        )
    })?;

    let stream_res = (|| -> Result<(u64, String), CliError> {
        let mut reader = resp.body_mut().as_reader();
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 32 * 1024].into_boxed_slice();
        let mut total: u64 = 0;
        loop {
            let n = reader.read(&mut buf).map_err(|err| {
                CliError::runtime(
                    "download_error",
                    format!("failed reading model \"{}\" body: {err}", spec.id),
                )
            })?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n as u64);
            if total > spec.max_bytes {
                return Err(CliError::runtime(
                    "size_limit_exceeded",
                    format!(
                        "model \"{}\" download exceeded maximum allowed {} bytes",
                        spec.id, spec.max_bytes
                    ),
                ));
            }
            hasher.update(&buf[..n]);
            staging_file.write_all(&buf[..n]).map_err(|err| {
                CliError::runtime("io_error", format!("failed writing staging file: {err}"))
            })?;
        }
        staging_file.sync_all().map_err(|err| {
            CliError::runtime("io_error", format!("failed syncing staging file: {err}"))
        })?;
        let digest = hex_lower(&hasher.finalize());
        Ok((total, digest))
    })();

    drop(staging_file);
    let (bytes_written, actual_sha) = match stream_res {
        Ok(pair) => pair,
        Err(err) => {
            let _ = fs::remove_file(&staging_path);
            return Err(err);
        }
    };

    if spec.expected_bytes > 0 && bytes_written != spec.expected_bytes {
        let _ = fs::remove_file(&staging_path);
        return Err(CliError::runtime(
            "size_mismatch",
            format!(
                "model \"{}\" downloaded {} bytes, expected {} bytes",
                spec.id, bytes_written, spec.expected_bytes
            ),
        ));
    }

    if actual_sha != spec.sha256 {
        let _ = fs::remove_file(&staging_path);
        return Err(CliError::runtime(
            "checksum_mismatch",
            format!(
                "SHA-256 verification failed for model \"{}\" (expected={}, actual={actual_sha}); staging file removed",
                spec.id, spec.sha256
            ),
        ));
    }

    if let Err(err) = check_not_symlink(&dest_path, "vision model file") {
        let _ = fs::remove_file(&staging_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&staging_path, &dest_path) {
        let _ = fs::remove_file(&staging_path);
        return Err(CliError::runtime(
            "io_error",
            format!(
                "failed to atomically install model to {}: {err}",
                dest_path.display()
            ),
        ));
    }

    Ok(VisionModelInstallItem {
        id: spec.id.clone(),
        name: spec.name.clone(),
        license: spec.license.clone(),
        url: spec.url.clone(),
        path: dest_path.to_string_lossy().into_owned(),
        action: "installed".to_string(),
        bytes: bytes_written,
        sha256: actual_sha,
    })
}

/// Runs all available local zero-key vision backends on `png_bytes` and fuses detections
/// into `ax_screen`.
///
/// # Errors
///
/// Returns [`CliError`] if `png_bytes` cannot be decoded as a valid PNG image, if `cache_dir`
/// fails path safety validation, if any installed cached ONNX model fails pre-inference integrity
/// verification, or if a configured ONNX worker fails.
pub fn run_local_hybrid_vision(
    ax_screen: RawScreen,
    png_bytes: &[u8],
    cache_dir: &Path,
) -> Result<HybridVisionResult, CliError> {
    let onnx_runner = discover_onnx_runner_bin();
    let onnx_dylib = discover_onnx_runtime_dylib(cache_dir);
    let tesseract = find_executable_on_path("tesseract");
    run_local_hybrid_vision_internal(
        ax_screen,
        png_bytes,
        cache_dir,
        VISION_MODEL_REGISTRY,
        onnx_runner.as_deref(),
        onnx_dylib.as_deref(),
        tesseract.as_deref(),
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_local_hybrid_vision_internal(
    ax_screen: RawScreen,
    png_bytes: &[u8],
    cache_dir: &Path,
    registry: &[VisionModelSpec],
    onnx_runner: Option<&Path>,
    onnx_dylib: Option<&Path>,
    tesseract_bin: Option<&Path>,
    precomputed_ocr: Option<(&str, Vec<VisionBox>)>,
) -> Result<HybridVisionResult, CliError> {
    check_no_parent_dir_components(cache_dir, "vision cache directory")?;
    let image = decode_png_rgba(png_bytes)?;
    let image_size = (image.width, image.height);
    let mut detections: Vec<VisionBox> = Vec::new();
    let mut backends_used: Vec<String> = Vec::new();

    let verified_onnx = if onnx_runner.is_some() {
        Some(collect_verified_onnx_models_for_specs(cache_dir, registry)?)
    } else {
        None
    };

    let mut ocr_succeeded = false;

    if let Some((source_name, boxes)) = precomputed_ocr {
        backends_used.push(source_name.to_string());
        if !boxes.is_empty() {
            ocr_succeeded = true;
            detections.extend(boxes);
        }
    }

    #[cfg(target_os = "macos")]
    if !ocr_succeeded {
        if let Ok(boxes) = run_apple_vision_ocr(png_bytes, image.width, image.height, cache_dir) {
            backends_used.push("apple-vision".to_string());
            if !boxes.is_empty() {
                ocr_succeeded = true;
                detections.extend(boxes);
            }
        }
    }

    if !ocr_succeeded {
        if let (Some(runner), Some(models)) = (onnx_runner, verified_onnx.as_ref()) {
            if models.has_ocr() {
                let ocr_models = models.ocr_only();
                let boxes = run_onnx_helper_backend(
                    runner,
                    png_bytes,
                    cache_dir,
                    &ocr_models,
                    onnx_dylib,
                    image.width,
                    image.height,
                )?;
                backends_used.push("onnx-runtime".to_string());
                if !boxes.is_empty() {
                    ocr_succeeded = true;
                    detections.extend(boxes);
                }
            }
        }
    }

    if !ocr_succeeded {
        if let Some(tesseract) = tesseract_bin {
            if let Ok(boxes) = run_tesseract_tsv_ocr(tesseract, png_bytes, cache_dir) {
                backends_used.push("tesseract".to_string());
                if !boxes.is_empty() {
                    detections.extend(boxes);
                }
            }
        }
    }

    // Run optional ONNX UI element detection independently of OCR so Apple Vision / tesseract
    // OCR success never suppresses visual UI detection.
    if let (Some(runner), Some(models)) = (onnx_runner, verified_onnx.as_ref()) {
        if models.has_ui() {
            let ui_models = models.ui_only();
            let boxes = run_onnx_helper_backend(
                runner,
                png_bytes,
                cache_dir,
                &ui_models,
                onnx_dylib,
                image.width,
                image.height,
            )?;
            backends_used.push("onnx-ui-detector".to_string());
            detections.extend(boxes);
        }
    }

    let ui_boxes = detect_contrast_ui_boxes(&image);
    backends_used.push("contrast-ui-box".to_string());
    detections.extend(ui_boxes);

    let fusion = fuse_ax_and_vision_with_image(
        ax_screen,
        &detections,
        image_size,
        DEFAULT_FUSION_IOU_THRESHOLD,
        Some(&image),
    );

    Ok(HybridVisionResult {
        fusion,
        backends_used,
        image_size,
    })
}

/// Source of the macOS `Apple Vision` (`VNRecognizeTextRequest`) helper script.
///
/// Invoked strictly with fixed argv `[script_path, png_path]` from a `0700` private directory
/// with `0600` file permissions and zero shell interpolation.
pub const APPLE_VISION_SWIFT_HELPER: &str = r#"import Foundation
import Vision
import ImageIO

guard CommandLine.arguments.count == 2 else {
    fputs("expected single png path argument\n", stderr)
    exit(2)
}
let path = CommandLine.arguments[1]
let url = URL(fileURLWithPath: path)
guard let source = CGImageSourceCreateWithURL(url as CFURL, nil),
      let cgImage = CGImageSourceCreateImageAtIndex(source, 0, nil) else {
    fputs("failed to decode image\n", stderr)
    exit(1)
}
let width = Double(cgImage.width)
let height = Double(cgImage.height)
var items: [[String: Any]] = []
let request = VNRecognizeTextRequest { req, _ in
    guard let observations = req.results as? [VNRecognizedTextObservation] else { return }
    for obs in observations {
        guard let top = obs.topCandidates(1).first else { continue }
        let text = top.string.trimmingCharacters(in: .whitespacesAndNewlines)
        if text.isEmpty { continue }
        let b = obs.boundingBox
        let x = Int((b.origin.x * width).rounded())
        let y = Int(((1.0 - b.origin.y - b.size.height) * height).rounded())
        let w = max(1, Int((b.size.width * width).rounded()))
        let h = max(1, Int((b.size.height * height).rounded()))
        items.append([
            "text": text,
            "confidence": Double(top.confidence),
            "x": x,
            "y": y,
            "width": w,
            "height": h
        ])
    }
}
request.recognitionLevel = .accurate
request.usesLanguageCorrection = true
let handler = VNImageRequestHandler(cgImage: cgImage, options: [:])
do {
    try handler.perform([request])
    let data = try JSONSerialization.data(withJSONObject: items, options: [])
    FileHandle.standardOutput.write(data)
} catch {
    fputs("vision error: \(error)\n", stderr)
    exit(1)
}
"#;

#[cfg(target_os = "macos")]
fn run_apple_vision_ocr(
    png_bytes: &[u8],
    img_w: u32,
    img_h: u32,
    cache_dir: &Path,
) -> Result<Vec<VisionBox>, CliError> {
    let swift = if Path::new("/usr/bin/swift").is_file() {
        PathBuf::from("/usr/bin/swift")
    } else {
        find_executable_on_path("swift").ok_or_else(|| {
            CliError::runtime("vision_unavailable", "swift runtime not found on macOS")
        })?
    };

    let helper_dir = resolve_dir_path(cache_dir).join("helpers");
    ensure_private_dir(&helper_dir, "vision helper directory")?;
    let script_path = helper_dir.join("apple_vision_ocr.swift");
    write_private_regular_file(&script_path, APPLE_VISION_SWIFT_HELPER.as_bytes())?;

    let tmp_png = PrivateTempFile::write_in(&helper_dir, "frame", "png", png_bytes)?;
    let args = vec![
        script_path.to_string_lossy().into_owned(),
        tmp_png.path.to_string_lossy().into_owned(),
    ];
    let out = run_command_bounded(
        &swift,
        &args,
        VISION_TOOL_TIMEOUT,
        MAX_VISION_STDOUT_BYTES,
        MAX_VISION_STDERR_BYTES,
    )?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(CliError::runtime(
            "vision_error",
            format!("apple-vision helper failed: {}", stderr.trim()),
        ));
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    parse_vision_json_detections(&raw, "apple-vision", img_w, img_h)
}

pub(crate) fn run_onnx_helper_backend(
    runner_bin: &Path,
    png_bytes: &[u8],
    cache_dir: &Path,
    models: &VerifiedOnnxModels,
    ort_dylib: Option<&Path>,
    img_w: u32,
    img_h: u32,
) -> Result<Vec<VisionBox>, CliError> {
    if !models.has_any() {
        return Err(CliError::runtime(
            "vision_error",
            "refusing to invoke ONNX worker without verified model file paths",
        ));
    }
    let helper_dir = resolve_dir_path(cache_dir).join("tmp");
    ensure_private_dir(&helper_dir, "vision temp directory")?;
    let tmp_png = PrivateTempFile::write_in(&helper_dir, "onnx-frame", "png", png_bytes)?;
    let mut args = vec![
        "--image".to_string(),
        tmp_png.path.to_string_lossy().into_owned(),
    ];
    if let Some(det) = &models.ocr_det {
        args.push("--model-det".to_string());
        args.push(det.to_string_lossy().into_owned());
    }
    if let Some(rec) = &models.ocr_rec {
        args.push("--model-rec".to_string());
        args.push(rec.to_string_lossy().into_owned());
    }
    if let Some(keys) = &models.ocr_keys {
        args.push("--model-keys".to_string());
        args.push(keys.to_string_lossy().into_owned());
    }
    if let Some(ui) = &models.ui_det {
        args.push("--model-ui".to_string());
        args.push(ui.to_string_lossy().into_owned());
    }
    if let Some(dylib) = ort_dylib {
        args.push("--ort-dylib".to_string());
        args.push(dylib.to_string_lossy().into_owned());
    }
    let out = run_command_bounded(
        runner_bin,
        &args,
        VISION_TOOL_TIMEOUT,
        MAX_VISION_STDOUT_BYTES,
        MAX_VISION_STDERR_BYTES,
    )?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(CliError::runtime(
            "vision_error",
            format!("onnx-runtime helper failed: {}", stderr.trim()),
        ));
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    parse_vision_json_detections(&raw, "onnx-runtime", img_w, img_h)
}

/// Parses structured JSON detections emitted by the `apple-vision` or `onnx-runtime` backend.
///
/// Accepts either top-left pixel fields (`x`, `y`, `width`, `height`) or normalized bottom-left
/// Vision coordinates (`normX`, `normY`, `normWidth`, `normHeight`).
///
/// # Errors
///
/// Returns [`CliError`] if `raw` is not valid JSON or not an array of detection objects.
#[allow(clippy::too_many_lines)]
pub fn parse_vision_json_detections(
    raw: &str,
    default_source: &str,
    img_w: u32,
    img_h: u32,
) -> Result<Vec<VisionBox>, CliError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let parsed: Value = serde_json::from_str(trimmed).map_err(|err| {
        CliError::runtime(
            "vision_parse_error",
            format!("invalid {default_source} JSON output: {err}"),
        )
    })?;
    let Some(arr) = parsed.as_array() else {
        return Err(CliError::runtime(
            "vision_parse_error",
            format!("expected JSON array from {default_source}"),
        ));
    };

    let max_w = i32::try_from(img_w).unwrap_or(i32::MAX);
    let max_h = i32::try_from(img_h).unwrap_or(i32::MAX);
    let mut out = Vec::with_capacity(arr.len());

    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let bounds = if let (Some(x), Some(y), Some(w), Some(h)) = (
            obj.get("x").and_then(Value::as_f64),
            obj.get("y").and_then(Value::as_f64),
            obj.get("width").and_then(Value::as_f64),
            obj.get("height").and_then(Value::as_f64),
        ) {
            clamp_f64_box(x, y, w, h, max_w, max_h)
        } else if let (Some(nx), Some(ny), Some(nw), Some(nh)) = (
            obj.get("normX").and_then(Value::as_f64),
            obj.get("normY").and_then(Value::as_f64),
            obj.get("normWidth").and_then(Value::as_f64),
            obj.get("normHeight").and_then(Value::as_f64),
        ) {
            let wf = f64::from(img_w);
            let hf = f64::from(img_h);
            clamp_f64_box(
                nx * wf,
                (1.0 - ny - nh) * hf,
                nw * wf,
                nh * hf,
                max_w,
                max_h,
            )
        } else {
            None
        };
        let Some(bounds) = bounds else {
            continue;
        };

        let text = obj
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let label = obj
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let role = obj
            .get("role")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(
                || {
                    if text.is_some() {
                        "text".to_string()
                    } else {
                        "control".to_string()
                    }
                },
                str::to_ascii_lowercase,
            );
        #[allow(clippy::cast_possible_truncation)]
        let confidence = obj
            .get("confidence")
            .and_then(Value::as_f64)
            .map_or(0.85_f32, |v| (v.clamp(0.0, 1.0)) as f32);
        let source = obj
            .get("source")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_source)
            .to_string();

        out.push(VisionBox {
            text,
            label,
            role,
            bounds,
            confidence,
            source,
        });
    }
    Ok(out)
}

fn clamp_f64_box(x: f64, y: f64, w: f64, h: f64, max_w: i32, max_h: i32) -> Option<Frame> {
    if !x.is_finite() || !y.is_finite() || !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0
    {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)]
    let x1 = (x.round() as i32).clamp(0, max_w);
    #[allow(clippy::cast_possible_truncation)]
    let y1 = (y.round() as i32).clamp(0, max_h);
    #[allow(clippy::cast_possible_truncation)]
    let x2 = ((x + w).round() as i32).clamp(0, max_w);
    #[allow(clippy::cast_possible_truncation)]
    let y2 = ((y + h).round() as i32).clamp(0, max_h);
    let cw = x2.saturating_sub(x1);
    let ch = y2.saturating_sub(y1);
    (cw > 0 && ch > 0).then_some([x1, y1, cw, ch])
}

fn run_tesseract_tsv_ocr(
    tesseract_bin: &Path,
    png_bytes: &[u8],
    cache_dir: &Path,
) -> Result<Vec<VisionBox>, CliError> {
    let tmp_dir = resolve_dir_path(cache_dir).join("tmp");
    ensure_private_dir(&tmp_dir, "vision temp directory")?;
    let tmp_png = PrivateTempFile::write_in(&tmp_dir, "tess-frame", "png", png_bytes)?;
    let args = vec![
        tmp_png.path.to_string_lossy().into_owned(),
        "stdout".to_string(),
        "--psm".to_string(),
        "6".to_string(),
        "tsv".to_string(),
    ];
    let out = run_command_bounded(
        tesseract_bin,
        &args,
        VISION_TOOL_TIMEOUT,
        MAX_VISION_STDOUT_BYTES,
        MAX_VISION_STDERR_BYTES,
    )?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(CliError::runtime(
            "vision_error",
            format!("tesseract failed: {}", stderr.trim()),
        ));
    }
    let tsv = String::from_utf8_lossy(&out.stdout);
    Ok(parse_tesseract_tsv(&tsv))
}

/// Parses `tesseract ... tsv` word rows into line/phrase-grouped [`VisionBox`] regions.
///
/// Words on the same `(block_num, par_num, line_num)` with confidence `>= 40` are merged into one
/// phrase box unless separated by a wide horizontal gap (`> 2.5 * height`), keeping side-by-side
/// buttons separate.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn parse_tesseract_tsv(tsv: &str) -> Vec<VisionBox> {
    #[derive(Debug)]
    struct WordRow {
        left: i32,
        top: i32,
        width: i32,
        height: i32,
        conf: f32,
        text: String,
    }

    let mut groups: BTreeMap<(i32, i32, i32), Vec<WordRow>> = BTreeMap::new();
    for (idx, line) in tsv.lines().enumerate() {
        if idx == 0 && line.starts_with("level\t") {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 12 {
            continue;
        }
        let Ok(level) = cols[0].trim().parse::<i32>() else {
            continue;
        };
        if level != 5 {
            continue;
        }
        let Ok(block) = cols[2].trim().parse::<i32>() else {
            continue;
        };
        let Ok(par) = cols[3].trim().parse::<i32>() else {
            continue;
        };
        let Ok(line_num) = cols[4].trim().parse::<i32>() else {
            continue;
        };
        let Ok(left) = cols[6].trim().parse::<i32>() else {
            continue;
        };
        let Ok(top) = cols[7].trim().parse::<i32>() else {
            continue;
        };
        let Ok(width) = cols[8].trim().parse::<i32>() else {
            continue;
        };
        let Ok(height) = cols[9].trim().parse::<i32>() else {
            continue;
        };
        let Ok(conf) = cols[10].trim().parse::<f32>() else {
            continue;
        };
        let text = cols[11..].join("\t").trim().to_string();
        if width <= 0 || height <= 0 || !conf.is_finite() || conf < 40.0 || text.is_empty() {
            continue;
        }
        groups
            .entry((block, par, line_num))
            .or_default()
            .push(WordRow {
                left,
                top,
                width,
                height,
                conf: (conf / 100.0).clamp(0.0, 1.0),
                text,
            });
    }

    let mut out = Vec::new();
    for mut words in groups.into_values() {
        words.sort_by_key(|w| (w.left, w.top));
        let mut cur_text = String::new();
        let mut cur_left = 0i32;
        let mut cur_top = 0i32;
        let mut cur_right = 0i32;
        let mut cur_bottom = 0i32;
        let mut cur_conf_sum = 0.0_f32;
        let mut cur_count = 0usize;

        let flush = |out: &mut Vec<VisionBox>,
                     text: &mut String,
                     left: i32,
                     top: i32,
                     right: i32,
                     bottom: i32,
                     conf_sum: f32,
                     count: usize| {
            if count == 0 || text.is_empty() {
                return;
            }
            #[allow(clippy::cast_precision_loss)]
            let avg_conf = (conf_sum / count as f32).clamp(0.0, 1.0);
            out.push(VisionBox {
                text: Some(std::mem::take(text)),
                label: None,
                role: "text".to_string(),
                bounds: [
                    left,
                    top,
                    right.saturating_sub(left),
                    bottom.saturating_sub(top),
                ],
                confidence: avg_conf,
                source: "tesseract".to_string(),
            });
        };

        for w in words {
            let word_right = w.left.saturating_add(w.width);
            let word_bottom = w.top.saturating_add(w.height);
            if cur_count == 0 {
                cur_text.push_str(&w.text);
                cur_left = w.left;
                cur_top = w.top;
                cur_right = word_right;
                cur_bottom = word_bottom;
                cur_conf_sum = w.conf;
                cur_count = 1;
                continue;
            }
            let line_h = cur_bottom.saturating_sub(cur_top).max(w.height).max(8);
            let gap = w.left.saturating_sub(cur_right);
            if gap > (line_h * 5) / 2 {
                flush(
                    &mut out,
                    &mut cur_text,
                    cur_left,
                    cur_top,
                    cur_right,
                    cur_bottom,
                    cur_conf_sum,
                    cur_count,
                );
                cur_text.push_str(&w.text);
                cur_left = w.left;
                cur_top = w.top;
                cur_right = word_right;
                cur_bottom = word_bottom;
                cur_conf_sum = w.conf;
                cur_count = 1;
            } else {
                cur_text.push(' ');
                cur_text.push_str(&w.text);
                cur_left = cur_left.min(w.left);
                cur_top = cur_top.min(w.top);
                cur_right = cur_right.max(word_right);
                cur_bottom = cur_bottom.max(word_bottom);
                cur_conf_sum += w.conf;
                cur_count += 1;
            }
        }
        flush(
            &mut out,
            &mut cur_text,
            cur_left,
            cur_top,
            cur_right,
            cur_bottom,
            cur_conf_sum,
            cur_count,
        );
    }
    out
}

/// Built-in pure-Rust PNG contrast and connected-component UI box detector.
///
/// Identifies visually distinct icons, buttons, cards, and game/canvas targets directly from an
/// [`RgbaImage`] with zero external dependencies and zero API keys.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn detect_contrast_ui_boxes(img: &RgbaImage) -> Vec<VisionBox> {
    if img.width < 16
        || img.height < 16
        || img.pixels.len() < (img.width as usize) * (img.height as usize) * 4
    {
        return Vec::new();
    }

    let step = (img.width.max(img.height) / 360).max(1);
    let gw = (img.width / step).max(1) as usize;
    let gh = (img.height / step).max(1) as usize;
    if gw < 8 || gh < 8 {
        return Vec::new();
    }

    let mut grid_rgb = vec![[0u8; 3]; gw * gh];
    for gy in 0..gh {
        let sy = u32::try_from(gy)
            .unwrap_or(u32::MAX)
            .saturating_mul(step)
            .min(img.height - 1) as usize;
        for gx in 0..gw {
            let sx = u32::try_from(gx)
                .unwrap_or(u32::MAX)
                .saturating_mul(step)
                .min(img.width - 1) as usize;
            let idx = (sy * (img.width as usize) + sx) * 4;
            grid_rgb[gy * gw + gx] = [img.pixels[idx], img.pixels[idx + 1], img.pixels[idx + 2]];
        }
    }

    let mut edge_strength = vec![0u16; gw * gh];
    let mut edge_mask = vec![false; gw * gh];
    let edge_threshold: u16 = 44;

    for gy in 0..gh {
        for gx in 0..gw {
            let p = grid_rgb[gy * gw + gx];
            let mut max_diff: u16 = 0;
            if gx + 1 < gw {
                let r = grid_rgb[gy * gw + gx + 1];
                let d = rgb_l1_diff(p, r);
                max_diff = max_diff.max(d);
            }
            if gy + 1 < gh {
                let b = grid_rgb[(gy + 1) * gw + gx];
                let d = rgb_l1_diff(p, b);
                max_diff = max_diff.max(d);
            }
            if max_diff >= edge_threshold {
                edge_mask[gy * gw + gx] = true;
                edge_strength[gy * gw + gx] = max_diff;
            }
        }
    }

    let dilate_r: usize = if gw >= 160 { 2 } else { 1 };
    let mut dilated = vec![false; gw * gh];
    for gy in 0..gh {
        let y0 = gy.saturating_sub(dilate_r);
        let y1 = (gy + dilate_r).min(gh - 1);
        for gx in 0..gw {
            if !edge_mask[gy * gw + gx] {
                continue;
            }
            let x0 = gx.saturating_sub(dilate_r);
            let x1 = (gx + dilate_r).min(gw - 1);
            for dy in y0..=y1 {
                let row = dy * gw;
                for dx in x0..=x1 {
                    dilated[row + dx] = true;
                }
            }
        }
    }

    let mut visited = vec![false; gw * gh];
    let mut queue: VecDeque<(usize, usize)> = VecDeque::new();
    let mut raw_candidates: Vec<(Frame, f32, String)> = Vec::new();
    let img_area = f64::from(img.width) * f64::from(img.height);
    let min_box_px = if img.width.min(img.height) < 120 {
        10
    } else {
        16
    };

    for sy in 0..gh {
        for sx in 0..gw {
            let start_idx = sy * gw + sx;
            if !dilated[start_idx] || visited[start_idx] {
                continue;
            }
            visited[start_idx] = true;
            queue.push_back((sx, sy));

            let mut min_x = sx;
            let mut max_x = sx;
            let mut min_y = sy;
            let mut max_y = sy;
            let mut edge_pixels = 0usize;
            let mut strength_sum = 0u64;

            while let Some((cx, cy)) = queue.pop_front() {
                min_x = min_x.min(cx);
                max_x = max_x.max(cx);
                min_y = min_y.min(cy);
                max_y = max_y.max(cy);
                let cidx = cy * gw + cx;
                if edge_mask[cidx] {
                    edge_pixels += 1;
                    strength_sum += u64::from(edge_strength[cidx]);
                }

                let neighbors = [
                    (cx.wrapping_sub(1), cy, cx > 0),
                    (cx + 1, cy, cx + 1 < gw),
                    (cx, cy.wrapping_sub(1), cy > 0),
                    (cx, cy + 1, cy + 1 < gh),
                ];
                for (nx, ny, ok) in neighbors {
                    if !ok {
                        continue;
                    }
                    let nidx = ny * gw + nx;
                    if dilated[nidx] && !visited[nidx] {
                        visited[nidx] = true;
                        queue.push_back((nx, ny));
                    }
                }
            }

            if edge_pixels < 6 {
                continue;
            }

            let tight_left = min_x.saturating_add(dilate_r).min(max_x);
            let tight_top = min_y.saturating_add(dilate_r).min(max_y);
            let tight_right = max_x.saturating_sub(dilate_r).max(tight_left);
            let tight_bottom = max_y.saturating_sub(dilate_r).max(tight_top);

            let box_left = i32::try_from(
                u32::try_from(tight_left)
                    .unwrap_or(u32::MAX)
                    .saturating_mul(step),
            )
            .unwrap_or(0);
            let box_top = i32::try_from(
                u32::try_from(tight_top)
                    .unwrap_or(u32::MAX)
                    .saturating_mul(step),
            )
            .unwrap_or(0);
            let box_right = i32::try_from(
                u32::try_from(tight_right + 1)
                    .unwrap_or(u32::MAX)
                    .saturating_mul(step)
                    .min(img.width),
            )
            .unwrap_or(box_left);
            let box_bottom = i32::try_from(
                u32::try_from(tight_bottom + 1)
                    .unwrap_or(u32::MAX)
                    .saturating_mul(step)
                    .min(img.height),
            )
            .unwrap_or(box_top);

            let bw = box_right.saturating_sub(box_left);
            let bh = box_bottom.saturating_sub(box_top);
            if bw < min_box_px || bh < min_box_px {
                continue;
            }

            let area = f64::from(bw) * f64::from(bh);
            let w_ratio = f64::from(bw) / f64::from(img.width);
            let h_ratio = f64::from(bh) / f64::from(img.height);
            if area / img_area > 0.55 || (w_ratio > 0.90 && h_ratio > 0.70) {
                continue;
            }
            let aspect = (f64::from(bw) / f64::from(bh)).max(f64::from(bh) / f64::from(bw));
            if aspect > 14.0 {
                continue;
            }

            #[allow(clippy::cast_precision_loss)]
            let avg_strength = (strength_sum as f64) / (edge_pixels as f64);
            #[allow(clippy::cast_possible_truncation)]
            let confidence = (0.50 + (avg_strength / 765.0) * 0.38).clamp(0.50, 0.88) as f32;

            let role = if w_ratio <= 0.28 && h_ratio <= 0.18 && aspect <= 1.6 {
                "icon"
            } else if aspect > 1.6 && h_ratio <= 0.22 {
                "button"
            } else {
                "control"
            };
            raw_candidates.push(([box_left, box_top, bw, bh], confidence, role.to_string()));
        }
    }

    raw_candidates.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| (a.0[1] / READING_BAND_PX).cmp(&(b.0[1] / READING_BAND_PX)))
            .then_with(|| a.0[0].cmp(&b.0[0]))
    });

    let mut kept: Vec<(Frame, f32, String)> = Vec::new();
    for cand in raw_candidates {
        let redundant = kept.iter().any(|existing| {
            box_iou(cand.0, existing.0) >= 0.55 || is_strongly_contained(cand.0, existing.0, 0.85)
        });
        if !redundant {
            kept.push(cand);
            if kept.len() >= MAX_CONTRAST_BOXES {
                break;
            }
        }
    }

    kept.into_iter()
        .map(|(bounds, confidence, role)| {
            let label = format!("unlabeled {role}");
            VisionBox {
                text: None,
                label: Some(label),
                role,
                bounds,
                confidence,
                source: "contrast-ui-box".to_string(),
            }
        })
        .collect()
}

fn rgb_l1_diff(a: [u8; 3], b: [u8; 3]) -> u16 {
    u16::from(a[0].abs_diff(b[0])) + u16::from(a[1].abs_diff(b[1])) + u16::from(a[2].abs_diff(b[2]))
}

/// Computes axis-aligned bounding-box Intersection over Union (`IoU`) in `0.0..=1.0`.
#[must_use]
pub fn box_iou(a: Frame, b: Frame) -> f64 {
    let [ax, ay, aw, ah] = a;
    let [bx, by, bw, bh] = b;
    if aw <= 0 || ah <= 0 || bw <= 0 || bh <= 0 {
        return 0.0;
    }
    let ax2 = i64::from(ax) + i64::from(aw);
    let ay2 = i64::from(ay) + i64::from(ah);
    let bx2 = i64::from(bx) + i64::from(bw);
    let by2 = i64::from(by) + i64::from(bh);

    let ix1 = i64::from(ax).max(i64::from(bx));
    let iy1 = i64::from(ay).max(i64::from(by));
    let ix2 = ax2.min(bx2);
    let iy2 = ay2.min(by2);
    if ix2 <= ix1 || iy2 <= iy1 {
        return 0.0;
    }

    #[allow(clippy::cast_precision_loss)]
    let inter = ((ix2 - ix1) * (iy2 - iy1)) as f64;
    #[allow(clippy::cast_precision_loss)]
    let area_a = (i64::from(aw) * i64::from(ah)) as f64;
    #[allow(clippy::cast_precision_loss)]
    let area_b = (i64::from(bw) * i64::from(bh)) as f64;
    let union = area_a + area_b - inter;
    if union <= 0.0 {
        0.0
    } else {
        (inter / union).clamp(0.0, 1.0)
    }
}

fn is_strongly_contained(inner: Frame, outer: Frame, min_ratio: f64) -> bool {
    let [ix, iy, iw, ih] = inner;
    let [ox, oy, ow, oh] = outer;
    if iw <= 0 || ih <= 0 || ow <= 0 || oh <= 0 {
        return false;
    }
    let x1 = i64::from(ix).max(i64::from(ox));
    let y1 = i64::from(iy).max(i64::from(oy));
    let x2 = (i64::from(ix) + i64::from(iw)).min(i64::from(ox) + i64::from(ow));
    let y2 = (i64::from(iy) + i64::from(ih)).min(i64::from(oy) + i64::from(oh));
    if x2 <= x1 || y2 <= y1 {
        return false;
    }
    #[allow(clippy::cast_precision_loss)]
    let overlap_area = ((x2 - x1) * (y2 - y1)) as f64;
    #[allow(clippy::cast_precision_loss)]
    let inner_area = (i64::from(iw) * i64::from(ih)) as f64;
    #[allow(clippy::cast_precision_loss)]
    let outer_area = (i64::from(ow) * i64::from(oh)) as f64;
    inner_area > 0.0 && (overlap_area / inner_area) >= min_ratio && outer_area <= inner_area * 12.0
}

fn center_inside(inner: Frame, outer: Frame) -> bool {
    let [ix, iy, iw, ih] = inner;
    let [ox, oy, ow, oh] = outer;
    if iw <= 0 || ih <= 0 || ow <= 0 || oh <= 0 {
        return false;
    }
    let cx = i64::from(ix) + i64::from(iw) / 2;
    let cy = i64::from(iy) + i64::from(ih) / 2;
    cx >= i64::from(ox)
        && cx <= i64::from(ox) + i64::from(ow)
        && cy >= i64::from(oy)
        && cy <= i64::from(oy) + i64::from(oh)
}

fn normalize_vision_text(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn scale_frame_to_screen(frame: Frame, img_size: (u32, u32), target: ScreenSize) -> Option<Frame> {
    let [x, y, w, h] = frame;
    if w <= 0
        || h <= 0
        || img_size.0 == 0
        || img_size.1 == 0
        || target.width == 0
        || target.height == 0
    {
        return None;
    }
    let max_w = i32::try_from(target.width).unwrap_or(i32::MAX);
    let max_h = i32::try_from(target.height).unwrap_or(i32::MAX);
    if img_size.0 == target.width && img_size.1 == target.height {
        let x1 = x.clamp(0, max_w);
        let y1 = y.clamp(0, max_h);
        let x2 = x.saturating_add(w).clamp(0, max_w);
        let y2 = y.saturating_add(h).clamp(0, max_h);
        let cw = x2.saturating_sub(x1);
        let ch = y2.saturating_sub(y1);
        return (cw > 0 && ch > 0).then_some([x1, y1, cw, ch]);
    }
    let sx = f64::from(target.width) / f64::from(img_size.0);
    let sy = f64::from(target.height) / f64::from(img_size.1);
    clamp_f64_box(
        f64::from(x) * sx,
        f64::from(y) * sy,
        f64::from(w) * sx,
        f64::from(h) * sy,
        max_w,
        max_h,
    )
}

fn vision_source_priority(vb: &VisionBox) -> u8 {
    let has_text = vb.text.as_deref().is_some_and(|t| !t.trim().is_empty());
    match (vb.source.as_str(), has_text) {
        ("apple-vision", true) => 4,
        ("onnx-runtime", true) => 3,
        (_, true) => 2,
        ("onnx-runtime", false) => 1,
        _ => 0,
    }
}

/// Fuses an accessibility `RawScreen` with local vision detections.
///
/// Computes a deterministic 64-bit perceptual visual hash (`vh:<16-hex>`) over `bounds` in
/// `image` so unlabeled visual refs carry visual identity across snapshot continuity checks.
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
pub fn compute_visual_box_hash(
    image: &RgbaImage,
    bounds: Frame,
    screen_size: ScreenSize,
) -> Option<String> {
    // 7x8 grayscale grid -> 48-bit horizontal dHash in upper bits + 16-bit coarse color/contrast
    // signature in lower bits so both spatial shape changes and uniform color swaps invalidate.
    const COLS: usize = 7;
    const ROWS: usize = 8;

    if image.width == 0
        || image.height == 0
        || screen_size.width == 0
        || screen_size.height == 0
        || bounds[2] <= 0
        || bounds[3] <= 0
    {
        return None;
    }
    let img_w = image.width as usize;
    let img_h = image.height as usize;
    if image.pixels.len() < img_w.saturating_mul(img_h).saturating_mul(4) {
        return None;
    }

    let max_x = i64::from(image.width);
    let max_y = i64::from(image.height);
    let scale_x = f64::from(image.width) / f64::from(screen_size.width);
    let scale_y = f64::from(image.height) / f64::from(screen_size.height);

    let x0_i64 = ((f64::from(bounds[0]) * scale_x).floor() as i64).clamp(0, max_x - 1);
    let y0_i64 = ((f64::from(bounds[1]) * scale_y).floor() as i64).clamp(0, max_y - 1);
    let x1_i64 = (((f64::from(bounds[0]) + f64::from(bounds[2])) * scale_x).ceil() as i64)
        .clamp(x0_i64 + 1, max_x);
    let y1_i64 = (((f64::from(bounds[1]) + f64::from(bounds[3])) * scale_y).ceil() as i64)
        .clamp(y0_i64 + 1, max_y);
    let (x0, y0, x1, y1) = (
        x0_i64 as usize,
        y0_i64 as usize,
        x1_i64 as usize,
        y1_i64 as usize,
    );
    let (bw, bh) = (x1.saturating_sub(x0), y1.saturating_sub(y0));
    if bw == 0 || bh == 0 {
        return None;
    }

    let mut grid = [[0u16; COLS]; ROWS];
    let (mut sum_r, mut sum_g, mut sum_b, mut total_px) = (0u64, 0u64, 0u64, 0u64);
    let (mut min_luma, mut max_luma) = (255u8, 0u8);

    for (r_idx, row_cells) in grid.iter_mut().enumerate() {
        let cy0 = y0 + (r_idx * bh) / ROWS;
        let cy1 = (y0 + ((r_idx + 1) * bh) / ROWS).max(cy0 + 1).min(y1);
        for (c_idx, cell) in row_cells.iter_mut().enumerate() {
            let cx0 = x0 + (c_idx * bw) / COLS;
            let cx1 = (x0 + ((c_idx + 1) * bw) / COLS).max(cx0 + 1).min(x1);
            let (mut luma_acc, mut cell_px) = (0u64, 0u64);
            for py in cy0..cy1 {
                let row_off = py * img_w * 4;
                for px in cx0..cx1 {
                    let off = row_off + px * 4;
                    let (r, g, b) = (
                        u64::from(image.pixels[off]),
                        u64::from(image.pixels[off + 1]),
                        u64::from(image.pixels[off + 2]),
                    );
                    let luma = ((77 * r + 150 * g + 29 * b) >> 8) as u8;
                    min_luma = min_luma.min(luma);
                    max_luma = max_luma.max(luma);
                    luma_acc += u64::from(luma);
                    sum_r += r;
                    sum_g += g;
                    sum_b += b;
                    cell_px += 1;
                    total_px += 1;
                }
            }
            *cell = if cell_px > 0 {
                (luma_acc / cell_px) as u16
            } else {
                0
            };
        }
    }

    let mut dhash: u64 = 0;
    let mut bit_idx = 0u32;
    for row_cells in &grid {
        for c_idx in 0..(COLS - 1) {
            if row_cells[c_idx] > row_cells[c_idx + 1] {
                dhash |= 1u64 << bit_idx;
            }
            bit_idx += 1;
        }
    }

    let denom = total_px.max(1);
    let color_bits: u64 = (u64::from(((sum_r / denom) as u8) >> 4) << 12)
        | (u64::from(((sum_g / denom) as u8) >> 4) << 8)
        | (u64::from(((sum_b / denom) as u8) >> 4) << 4)
        | u64::from(max_luma.saturating_sub(min_luma) >> 4);
    Some(format!("vh:{:016x}", (dhash << 16) | color_bits))
}

/// Real AX nodes always keep priority and remain first in `elements`. Vision detections that
/// duplicate an AX node (`IoU >= iou_threshold` or overlapping normalized text match) are dropped,
/// and remaining unlabeled visual/OCR targets are sorted deterministically top-to-bottom then
/// left-to-right and appended so `InteractEngine` stamps them as generational `e0..eN` refs.
#[must_use]
pub fn fuse_ax_and_vision(
    ax_screen: RawScreen,
    detections: &[VisionBox],
    img_size: (u32, u32),
    iou_threshold: f64,
) -> FusionResult {
    fuse_ax_and_vision_with_image(ax_screen, detections, img_size, iou_threshold, None)
}

/// Fuses `detections` into `ax_screen`, additionally stamping a deterministic 64-bit perceptual
/// visual hash (`vh:<16-hex>`) into `value` for unlabeled visual controls when `image` is given.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn fuse_ax_and_vision_with_image(
    mut ax_screen: RawScreen,
    detections: &[VisionBox],
    img_size: (u32, u32),
    iou_threshold: f64,
    image: Option<&RgbaImage>,
) -> FusionResult {
    let ax_count = ax_screen.elements.len();
    let target_size = ax_screen
        .size
        .filter(|s| s.width > 0 && s.height > 0)
        .unwrap_or_else(|| ScreenSize::new(img_size.0, img_size.1));
    ax_screen.size = Some(target_size);

    let mut scaled_candidates: Vec<VisionBox> = Vec::with_capacity(detections.len());
    for det in detections {
        if let Some(scaled) = scale_frame_to_screen(det.bounds, img_size, target_size) {
            let mut copy = det.clone();
            copy.bounds = scaled;
            copy.text = copy
                .text
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            copy.label = copy
                .label
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            scaled_candidates.push(copy);
        }
    }

    let vision_input_count = scaled_candidates.len();
    scaled_candidates.sort_by(|a, b| {
        vision_source_priority(b)
            .cmp(&vision_source_priority(a))
            .then_with(|| b.confidence.total_cmp(&a.confidence))
            .then_with(|| (a.bounds[1] / READING_BAND_PX).cmp(&(b.bounds[1] / READING_BAND_PX)))
            .then_with(|| a.bounds[0].cmp(&b.bounds[0]))
    });

    let mut accepted: Vec<VisionBox> = Vec::new();
    let mut deduplicated_count = 0usize;

    for cand in scaled_candidates {
        let cand_norm = cand.text.as_deref().map(normalize_vision_text);

        let duplicates_ax = ax_screen.elements.iter().any(|ax| {
            if box_iou(cand.bounds, ax.frame) >= iou_threshold {
                return true;
            }
            if let Some(want) = cand_norm.as_deref().filter(|s| !s.is_empty()) {
                let text_matches = ax
                    .text
                    .as_deref()
                    .is_some_and(|t| normalize_vision_text(t) == want)
                    || ax
                        .desc
                        .as_deref()
                        .is_some_and(|d| normalize_vision_text(d) == want);
                if text_matches
                    && (box_iou(cand.bounds, ax.frame) >= 0.15
                        || center_inside(cand.bounds, ax.frame)
                        || center_inside(ax.frame, cand.bounds))
                {
                    return true;
                }
            }
            false
        });
        if duplicates_ax {
            deduplicated_count += 1;
            continue;
        }

        if cand.text.is_none() {
            if let Some(existing_ocr) = accepted.iter_mut().find(|acc| {
                acc.text.is_some()
                    && (box_iou(cand.bounds, acc.bounds) >= 0.30
                        || (center_inside(acc.bounds, cand.bounds)
                            && is_strongly_contained(acc.bounds, cand.bounds, 0.70)))
            }) {
                if existing_ocr.role == "text" {
                    existing_ocr.role = "button".to_string();
                }
                deduplicated_count += 1;
                continue;
            }
        }

        let duplicates_vision = accepted.iter().any(|acc| {
            if box_iou(cand.bounds, acc.bounds) >= iou_threshold {
                return true;
            }
            if let Some(want) = cand_norm.as_deref().filter(|s| !s.is_empty()) {
                if acc
                    .text
                    .as_deref()
                    .is_some_and(|t| normalize_vision_text(t) == want)
                    && (box_iou(cand.bounds, acc.bounds) >= 0.15
                        || center_inside(cand.bounds, acc.bounds)
                        || center_inside(acc.bounds, cand.bounds))
                {
                    return true;
                }
            }
            false
        });
        if duplicates_vision {
            deduplicated_count += 1;
            continue;
        }

        accepted.push(cand);
    }

    accepted.sort_by(|a, b| {
        (a.bounds[1] / READING_BAND_PX)
            .cmp(&(b.bounds[1] / READING_BAND_PX))
            .then_with(|| a.bounds[0].cmp(&b.bounds[0]))
            .then_with(|| a.bounds[1].cmp(&b.bounds[1]))
            .then_with(|| a.bounds[2].cmp(&b.bounds[2]))
            .then_with(|| a.bounds[3].cmp(&b.bounds[3]))
            .then_with(|| a.text.cmp(&b.text))
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.role.cmp(&b.role))
            .then_with(|| a.source.cmp(&b.source))
    });

    let added_count = accepted.len();
    for vb in accepted {
        let class = match vb.role.as_str() {
            "button" => "VisionButton",
            "icon" => "VisionIconButton",
            "text" => "VisionText",
            _ => "VisionControlButton",
        };
        let desc = if vb.text.is_none() {
            Some(
                vb.label
                    .clone()
                    .unwrap_or_else(|| format!("unlabeled {} (vision)", vb.role)),
            )
        } else {
            vb.label.clone()
        };
        let visual_hash = if vb.text.is_none() {
            image.and_then(|img| compute_visual_box_hash(img, vb.bounds, target_size))
        } else {
            None
        };
        ax_screen.elements.push(InteractElement {
            r#ref: None,
            frame: vb.bounds,
            text: vb.text,
            desc,
            id: Some(format!("vision:{}", vb.source)),
            class: class.to_string(),
            value: visual_hash,
            range: None,
            checked: None,
            selected: None,
            disabled: None,
            focused: None,
            clickable: false,
        });
    }

    if added_count > 0 {
        ax_screen.formatted = None;
    }

    FusionResult {
        screen: ax_screen,
        ax_count,
        vision_input_count,
        added_count,
        deduplicated_count,
    }
}

/// Returns `true` when `screen` contains one or more fused local-vision elements.
#[must_use]
pub fn snapshot_has_vision_elements(screen: &SnapshotScreen) -> bool {
    screen.elements.iter().any(|el| {
        el.id.as_deref().is_some_and(|id| id.starts_with("vision:"))
            || el.class.starts_with("Vision")
    })
}

const CRC32_TABLE: [u32; 256] = make_crc32_table();

const fn make_crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut n = 0usize;
    while n < 256 {
        #[allow(clippy::cast_possible_truncation)]
        let mut c = n as u32;
        let mut k = 0;
        while k < 8 {
            if (c & 1) != 0 {
                c = 0xedb8_8320 ^ (c >> 1);
            } else {
                c >>= 1;
            }
            k += 1;
        }
        table[n] = c;
        n += 1;
    }
    table
}

fn crc32_slices(parts: &[&[u8]]) -> u32 {
    let mut crc = 0xffff_ffff_u32;
    for part in parts {
        for &b in *part {
            let idx = ((crc ^ u32::from(b)) & 0xff) as usize;
            crc = CRC32_TABLE[idx] ^ (crc >> 8);
        }
    }
    !crc
}

/// Decodes a standard RFC 2083 PNG byte buffer into an 8-bit [`RgbaImage`].
///
/// Supports color types 0 (grayscale), 2 (RGB), 3 (indexed palette), 4 (grayscale + alpha), and
/// 6 (RGBA), bit depths 1/2/4/8/16, `PLTE`/`tRNS`, all 5 scanline filters, and non-interlaced or
/// Adam7 interlaced streams.
///
/// # Errors
///
/// Returns [`CliError`] if `bytes` is truncated, corrupt, exceeds safety bounds, or fails CRC-32.
#[allow(clippy::too_many_lines)]
pub fn decode_png_rgba(bytes: &[u8]) -> Result<RgbaImage, CliError> {
    if bytes.len() < 33 || bytes.len() > MAX_PNG_BYTES || bytes[..8] != PNG_SIGNATURE {
        return Err(CliError::runtime(
            "invalid_png",
            "input is not a valid PNG image",
        ));
    }

    let mut pos = 8usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut bit_depth = 0u8;
    let mut color_type = 0u8;
    let mut interlace = 0u8;
    let mut saw_ihdr = false;
    let mut saw_iend = false;
    let mut palette: Vec<[u8; 3]> = Vec::new();
    let mut trns: Vec<u8> = Vec::new();
    let mut idat: Vec<u8> = Vec::new();

    while pos + 12 <= bytes.len() {
        let len = u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
            as usize;
        let chunk_type = &bytes[pos + 4..pos + 8];
        let data_start = pos + 8;
        let Some(data_end) = data_start.checked_add(len) else {
            return Err(CliError::runtime(
                "invalid_png",
                "PNG chunk length overflow",
            ));
        };
        let Some(crc_end) = data_end.checked_add(4) else {
            return Err(CliError::runtime("invalid_png", "PNG chunk CRC overflow"));
        };
        if crc_end > bytes.len() {
            return Err(CliError::runtime("invalid_png", "truncated PNG chunk"));
        }
        let data = &bytes[data_start..data_end];
        let expected_crc = u32::from_be_bytes([
            bytes[data_end],
            bytes[data_end + 1],
            bytes[data_end + 2],
            bytes[data_end + 3],
        ]);
        let actual_crc = crc32_slices(&[chunk_type, data]);
        if actual_crc != expected_crc {
            return Err(CliError::runtime(
                "invalid_png",
                "PNG chunk CRC-32 check failed",
            ));
        }

        match chunk_type {
            b"IHDR" => {
                if saw_ihdr || len != 13 {
                    return Err(CliError::runtime("invalid_png", "malformed PNG IHDR chunk"));
                }
                width = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                height = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
                bit_depth = data[8];
                color_type = data[9];
                let compression = data[10];
                let filter = data[11];
                interlace = data[12];
                let rgba_bytes = (width as usize)
                    .checked_mul(height as usize)
                    .and_then(|px| px.checked_mul(4));
                if width == 0
                    || height == 0
                    || width > MAX_PNG_DIM
                    || height > MAX_PNG_DIM
                    || (width as usize).saturating_mul(height as usize) > MAX_PNG_PIXELS
                    || rgba_bytes.is_none_or(|b| b > MAX_PNG_RGBA_BYTES)
                {
                    return Err(CliError::runtime(
                        "invalid_png",
                        format!(
                            "PNG dimensions {width}x{height} exceed decoded RGBA memory bound ({MAX_PNG_RGBA_BYTES} bytes)"
                        ),
                    ));
                }
                if compression != 0 || filter != 0 || interlace > 1 {
                    return Err(CliError::runtime(
                        "invalid_png",
                        "unsupported PNG compression, filter, or interlace method",
                    ));
                }
                let valid_depth = match color_type {
                    0 => matches!(bit_depth, 1 | 2 | 4 | 8 | 16),
                    2 | 4 | 6 => matches!(bit_depth, 8 | 16),
                    3 => matches!(bit_depth, 1 | 2 | 4 | 8),
                    _ => false,
                };
                if !valid_depth {
                    return Err(CliError::runtime(
                        "invalid_png",
                        format!("unsupported PNG color_type={color_type} bit_depth={bit_depth}"),
                    ));
                }
                saw_ihdr = true;
            }
            b"PLTE" => {
                if len == 0 || !len.is_multiple_of(3) || len / 3 > 256 {
                    return Err(CliError::runtime("invalid_png", "malformed PNG PLTE chunk"));
                }
                palette.clear();
                for rgb in data.chunks_exact(3) {
                    palette.push([rgb[0], rgb[1], rgb[2]]);
                }
            }
            b"tRNS" => {
                trns.clear();
                trns.extend_from_slice(data);
            }
            b"IDAT" => {
                if !saw_ihdr {
                    return Err(CliError::runtime(
                        "invalid_png",
                        "PNG IDAT appeared before IHDR",
                    ));
                }
                if idat.len().saturating_add(data.len()) > MAX_PNG_BYTES {
                    return Err(CliError::runtime(
                        "invalid_png",
                        "PNG compressed stream exceeds size bound",
                    ));
                }
                idat.extend_from_slice(data);
            }
            b"IEND" => {
                saw_iend = true;
                break;
            }
            _ => {}
        }
        pos = crc_end;
    }

    if !saw_ihdr || !saw_iend || idat.is_empty() {
        return Err(CliError::runtime(
            "invalid_png",
            "PNG missing required IHDR, IDAT, or IEND chunks",
        ));
    }
    if color_type == 3 && palette.is_empty() {
        return Err(CliError::runtime(
            "invalid_png",
            "indexed PNG missing PLTE palette chunk",
        ));
    }

    let channels: usize = match color_type {
        0 | 3 => 1,
        2 => 3,
        4 => 2,
        6 => 4,
        _ => unreachable!(),
    };
    let bits_per_pixel = channels * usize::from(bit_depth);
    let bpp_bytes = bits_per_pixel.div_ceil(8).max(1);

    let expected_raw = if interlace == 0 {
        let row_bytes = (width as usize * bits_per_pixel).div_ceil(8);
        (row_bytes + 1).saturating_mul(height as usize)
    } else {
        adam7_expected_raw_len(width as usize, height as usize, bits_per_pixel)
    };
    if expected_raw > MAX_PNG_RAW_BYTES {
        return Err(CliError::runtime(
            "invalid_png",
            format!(
                "PNG inflated scanline size ({expected_raw} bytes) exceeds memory bound ({MAX_PNG_RAW_BYTES} bytes)"
            ),
        ));
    }

    let mut decoder = ZlibDecoder::new(&idat[..]).take((expected_raw as u64).saturating_add(1));
    let mut raw = Vec::with_capacity(expected_raw.min(4 * 1024 * 1024));
    decoder.read_to_end(&mut raw).map_err(|err| {
        CliError::runtime("invalid_png", format!("PNG zlib decode failed: {err}"))
    })?;
    if raw.len() < expected_raw {
        return Err(CliError::runtime(
            "invalid_png",
            "PNG decompressed image data is truncated",
        ));
    }
    if raw.len() > expected_raw {
        return Err(CliError::runtime(
            "invalid_png",
            format!(
                "PNG decompressed image data has excess trailing bytes (expected {expected_raw} bytes)"
            ),
        ));
    }

    let rgba_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .filter(|&b| b <= MAX_PNG_RGBA_BYTES)
        .ok_or_else(|| {
            CliError::runtime(
                "invalid_png",
                format!("PNG decoded RGBA buffer exceeds {MAX_PNG_RGBA_BYTES} bytes"),
            )
        })?;
    let mut pixels = vec![0u8; rgba_len];
    if interlace == 0 {
        decode_png_pass(
            &raw,
            width as usize,
            height as usize,
            0,
            0,
            1,
            1,
            width as usize,
            color_type,
            bit_depth,
            bits_per_pixel,
            bpp_bytes,
            &palette,
            &trns,
            &mut pixels,
        )?;
    } else {
        const X_START: [usize; 7] = [0, 4, 0, 2, 0, 1, 0];
        const Y_START: [usize; 7] = [0, 0, 4, 0, 2, 0, 1];
        const X_STEP: [usize; 7] = [8, 8, 4, 4, 2, 2, 1];
        const Y_STEP: [usize; 7] = [8, 8, 8, 4, 4, 2, 2];
        let mut offset = 0usize;
        for pass in 0..7 {
            let pw = (width as usize)
                .saturating_sub(X_START[pass])
                .div_ceil(X_STEP[pass]);
            let ph = (height as usize)
                .saturating_sub(Y_START[pass])
                .div_ceil(Y_STEP[pass]);
            if pw == 0 || ph == 0 {
                continue;
            }
            let consumed = decode_png_pass(
                &raw[offset..],
                pw,
                ph,
                X_START[pass],
                Y_START[pass],
                X_STEP[pass],
                Y_STEP[pass],
                width as usize,
                color_type,
                bit_depth,
                bits_per_pixel,
                bpp_bytes,
                &palette,
                &trns,
                &mut pixels,
            )?;
            offset += consumed;
        }
    }

    Ok(RgbaImage {
        width,
        height,
        pixels,
    })
}

fn adam7_expected_raw_len(width: usize, height: usize, bits_per_pixel: usize) -> usize {
    const X_START: [usize; 7] = [0, 4, 0, 2, 0, 1, 0];
    const Y_START: [usize; 7] = [0, 0, 4, 0, 2, 0, 1];
    const X_STEP: [usize; 7] = [8, 8, 4, 4, 2, 2, 1];
    const Y_STEP: [usize; 7] = [8, 8, 8, 4, 4, 2, 2];
    let mut total = 0usize;
    for pass in 0..7 {
        let pw = width.saturating_sub(X_START[pass]).div_ceil(X_STEP[pass]);
        let ph = height.saturating_sub(Y_START[pass]).div_ceil(Y_STEP[pass]);
        if pw > 0 && ph > 0 {
            let row_bytes = (pw * bits_per_pixel).div_ceil(8);
            total = total.saturating_add((row_bytes + 1).saturating_mul(ph));
        }
    }
    total
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn decode_png_pass(
    raw: &[u8],
    pass_w: usize,
    pass_h: usize,
    x_start: usize,
    y_start: usize,
    x_step: usize,
    y_step: usize,
    full_w: usize,
    color_type: u8,
    bit_depth: u8,
    bits_per_pixel: usize,
    bpp_bytes: usize,
    palette: &[[u8; 3]],
    trns: &[u8],
    out_rgba: &mut [u8],
) -> Result<usize, CliError> {
    let row_bytes = (pass_w * bits_per_pixel).div_ceil(8);
    let stride = row_bytes + 1;
    let needed = stride.saturating_mul(pass_h);
    if raw.len() < needed {
        return Err(CliError::runtime(
            "invalid_png",
            "PNG scanline data shorter than expected",
        ));
    }

    let mut prev = vec![0u8; row_bytes];
    let mut curr = vec![0u8; row_bytes];

    for y in 0..pass_h {
        let row_slice = &raw[y * stride..(y + 1) * stride];
        let filter = row_slice[0];
        let filtered = &row_slice[1..];
        unfilter_scanline(filter, filtered, &prev, &mut curr, bpp_bytes)?;

        let dst_y = y_start + y * y_step;
        for x in 0..pass_w {
            let dst_x = x_start + x * x_step;
            let rgba = decode_pixel(&curr, x, color_type, bit_depth, palette, trns)?;
            let off = (dst_y * full_w + dst_x) * 4;
            out_rgba[off..off + 4].copy_from_slice(&rgba);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    Ok(needed)
}

fn unfilter_scanline(
    filter: u8,
    filtered: &[u8],
    prev: &[u8],
    curr: &mut [u8],
    bpp: usize,
) -> Result<(), CliError> {
    match filter {
        0 => curr.copy_from_slice(filtered),
        1 => {
            for i in 0..filtered.len() {
                let left = if i >= bpp { curr[i - bpp] } else { 0 };
                curr[i] = filtered[i].wrapping_add(left);
            }
        }
        2 => {
            for i in 0..filtered.len() {
                curr[i] = filtered[i].wrapping_add(prev[i]);
            }
        }
        3 => {
            for i in 0..filtered.len() {
                let left = if i >= bpp { curr[i - bpp] } else { 0 };
                let up = prev[i];
                #[allow(clippy::cast_possible_truncation)]
                let avg = ((u16::from(left) + u16::from(up)) >> 1) as u8;
                curr[i] = filtered[i].wrapping_add(avg);
            }
        }
        4 => {
            for i in 0..filtered.len() {
                let a = if i >= bpp { curr[i - bpp] } else { 0 };
                let b = prev[i];
                let c = if i >= bpp { prev[i - bpp] } else { 0 };
                curr[i] = filtered[i].wrapping_add(paeth_predictor(a, b, c));
            }
        }
        other => {
            return Err(CliError::runtime(
                "invalid_png",
                format!("unsupported PNG scanline filter type {other}"),
            ));
        }
    }
    Ok(())
}

fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let ai = i32::from(a);
    let bi = i32::from(b);
    let ci = i32::from(c);
    let p = ai + bi - ci;
    let pa = (p - ai).abs();
    let pb = (p - bi).abs();
    let pc = (p - ci).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn read_packed_sample(row: &[u8], x: usize, bit_depth: u8) -> u8 {
    let bits = usize::from(bit_depth);
    let bit_offset = x * bits;
    let byte = row[bit_offset / 8];
    let shift = 8 - bits - (bit_offset % 8);
    #[allow(clippy::cast_possible_truncation)]
    let mask = ((1u16 << bits) - 1) as u8;
    (byte >> shift) & mask
}

fn scale_gray_sample(sample: u8, bit_depth: u8) -> u8 {
    match bit_depth {
        1 => {
            if sample == 0 {
                0
            } else {
                255
            }
        }
        2 => sample * 85,
        4 => sample * 17,
        _ => sample,
    }
}

fn decode_pixel(
    row: &[u8],
    col: usize,
    color_type: u8,
    bit_depth: u8,
    palette: &[[u8; 3]],
    trns: &[u8],
) -> Result<[u8; 4], CliError> {
    match (color_type, bit_depth) {
        (0, 1 | 2 | 4) => {
            let sample = read_packed_sample(row, col, bit_depth);
            let gray = scale_gray_sample(sample, bit_depth);
            let alpha =
                if trns.len() >= 2 && u16::from_be_bytes([trns[0], trns[1]]) == u16::from(sample) {
                    0
                } else {
                    255
                };
            Ok([gray, gray, gray, alpha])
        }
        (0, 8) => {
            let gray = row[col];
            let alpha =
                if trns.len() >= 2 && u16::from_be_bytes([trns[0], trns[1]]) == u16::from(gray) {
                    0
                } else {
                    255
                };
            Ok([gray, gray, gray, alpha])
        }
        (0, 16) => {
            let off = col * 2;
            let raw_g = u16::from_be_bytes([row[off], row[off + 1]]);
            let gray = row[off];
            let alpha = if trns.len() >= 2 && u16::from_be_bytes([trns[0], trns[1]]) == raw_g {
                0
            } else {
                255
            };
            Ok([gray, gray, gray, alpha])
        }
        (2, 8) => {
            let off = col * 3;
            let (red, green, blue) = (row[off], row[off + 1], row[off + 2]);
            let alpha = if trns.len() >= 6
                && u16::from_be_bytes([trns[0], trns[1]]) == u16::from(red)
                && u16::from_be_bytes([trns[2], trns[3]]) == u16::from(green)
                && u16::from_be_bytes([trns[4], trns[5]]) == u16::from(blue)
            {
                0
            } else {
                255
            };
            Ok([red, green, blue, alpha])
        }
        (2, 16) => {
            let off = col * 6;
            let r16 = u16::from_be_bytes([row[off], row[off + 1]]);
            let g16 = u16::from_be_bytes([row[off + 2], row[off + 3]]);
            let b16 = u16::from_be_bytes([row[off + 4], row[off + 5]]);
            let alpha = if trns.len() >= 6
                && u16::from_be_bytes([trns[0], trns[1]]) == r16
                && u16::from_be_bytes([trns[2], trns[3]]) == g16
                && u16::from_be_bytes([trns[4], trns[5]]) == b16
            {
                0
            } else {
                255
            };
            Ok([row[off], row[off + 2], row[off + 4], alpha])
        }
        (3, 1 | 2 | 4 | 8) => {
            let idx = usize::from(if bit_depth == 8 {
                row[col]
            } else {
                read_packed_sample(row, col, bit_depth)
            });
            let rgb = palette.get(idx).ok_or_else(|| {
                CliError::runtime("invalid_png", "PNG palette index out of bounds")
            })?;
            let alpha = trns.get(idx).copied().unwrap_or(255);
            Ok([rgb[0], rgb[1], rgb[2], alpha])
        }
        (4, 8) => {
            let off = col * 2;
            let gray = row[off];
            Ok([gray, gray, gray, row[off + 1]])
        }
        (4, 16) => {
            let off = col * 4;
            let gray = row[off];
            Ok([gray, gray, gray, row[off + 2]])
        }
        (6, 8) => {
            let off = col * 4;
            Ok([row[off], row[off + 1], row[off + 2], row[off + 3]])
        }
        (6, 16) => {
            let off = col * 8;
            Ok([row[off], row[off + 2], row[off + 4], row[off + 6]])
        }
        _ => Err(CliError::runtime(
            "invalid_png",
            "unsupported PNG pixel layout",
        )),
    }
}

/// Encodes an 8-bit [`RgbaImage`] into a valid RFC 2083 PNG byte buffer.
///
/// # Errors
///
/// Returns [`CliError`] if image dimensions or pixel buffer length are invalid or zlib encoding fails.
pub fn encode_png_rgba(img: &RgbaImage) -> Result<Vec<u8>, CliError> {
    let expected = (img.width as usize)
        .checked_mul(img.height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| CliError::runtime("invalid_png", "PNG dimensions overflow"))?;
    if img.width == 0 || img.height == 0 || img.pixels.len() != expected {
        return Err(CliError::runtime(
            "invalid_png",
            "RGBA pixel buffer does not match dimensions",
        ));
    }

    let row_bytes = (img.width as usize) * 4;
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    let mut filtered_row = vec![0u8; row_bytes + 1];
    filtered_row[0] = 1; // Sub filter for compact fast encoding.

    for y in 0..(img.height as usize) {
        let src = &img.pixels[y * row_bytes..(y + 1) * row_bytes];
        for i in 0..row_bytes {
            let left = if i >= 4 { src[i - 4] } else { 0 };
            filtered_row[i + 1] = src[i].wrapping_sub(left);
        }
        encoder.write_all(&filtered_row).map_err(|err| {
            CliError::runtime("png_encode_error", format!("PNG zlib encode failed: {err}"))
        })?;
    }
    let idat = encoder.finish().map_err(|err| {
        CliError::runtime("png_encode_error", format!("PNG zlib finish failed: {err}"))
    })?;

    let mut out = Vec::with_capacity(64 + idat.len());
    out.extend_from_slice(&PNG_SIGNATURE);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&img.width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&img.height.to_be_bytes());
    ihdr[8] = 8; // bit depth 8
    ihdr[9] = 6; // color type RGBA
    ihdr[10] = 0; // deflate
    ihdr[11] = 0; // adaptive filter
    ihdr[12] = 0; // no interlace
    write_png_chunk(&mut out, *b"IHDR", &ihdr);
    write_png_chunk(&mut out, *b"IDAT", &idat);
    write_png_chunk(&mut out, *b"IEND", &[]);
    Ok(out)
}

fn write_png_chunk(out: &mut Vec<u8>, chunk_type: [u8; 4], data: &[u8]) {
    #[allow(clippy::cast_possible_truncation)]
    let len = data.len() as u32;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&chunk_type);
    out.extend_from_slice(data);
    let crc = crc32_slices(&[&chunk_type, data]);
    out.extend_from_slice(&crc.to_be_bytes());
}

const SOM_PALETTE: [[u8; 3]; 8] = [
    [220, 38, 38],  // crimson
    [37, 99, 235],  // royal blue
    [5, 150, 105],  // emerald
    [217, 119, 6],  // amber
    [124, 58, 237], // violet
    [8, 145, 178],  // teal
    [219, 39, 119], // magenta
    [234, 88, 12],  // orange
];

/// Renders high-contrast Set-of-Mark (`SoM`) bounding boxes and numbered `e0..eN` bitmap-font
/// badges onto `png_bytes` and re-encodes the result as a valid PNG image.
///
/// # Errors
///
/// Returns [`CliError`] if `png_bytes` is not a valid PNG or re-encoding fails.
pub fn render_som_overlay(png_bytes: &[u8], screen: &SnapshotScreen) -> Result<Vec<u8>, CliError> {
    let mut img = decode_png_rgba(png_bytes)?;
    let img_w = i32::try_from(img.width).unwrap_or(i32::MAX);
    let img_h = i32::try_from(img.height).unwrap_or(i32::MAX);

    let (src_w, src_h) = screen
        .size
        .filter(|s| s.width > 0 && s.height > 0)
        .map_or((f64::from(img.width), f64::from(img.height)), |s| {
            (f64::from(s.width), f64::from(s.height))
        });
    let sx = f64::from(img.width) / src_w;
    let sy = f64::from(img.height) / src_h;

    let font_scale: i32 = if img.width >= 900 || img.height >= 1400 {
        2
    } else {
        1
    };
    let stroke: i32 = if font_scale >= 2 { 3 } else { 2 };

    for (idx, el) in screen.elements.iter().enumerate() {
        let [fx, fy, fw, fh] = el.frame;
        if fw <= 0 || fh <= 0 {
            continue;
        }
        let Some([x, y, w, h]) = clamp_f64_box(
            f64::from(fx) * sx,
            f64::from(fy) * sy,
            f64::from(fw) * sx,
            f64::from(fh) * sy,
            img_w,
            img_h,
        ) else {
            continue;
        };

        let color = SOM_PALETTE[idx % SOM_PALETTE.len()];
        let outline = [12u8, 12, 16];
        draw_rect_outline(
            &mut img,
            x.saturating_sub(1),
            y.saturating_sub(1),
            w.saturating_add(2),
            h.saturating_add(2),
            1,
            outline,
        );
        draw_rect_outline(&mut img, x, y, w, h, stroke, color);

        let fallback = format!("e{idx}");
        let label = el.r#ref.as_deref().unwrap_or(&fallback);
        draw_som_badge(&mut img, x, y, label, font_scale, color);
    }

    encode_png_rgba(&img)
}

fn set_pixel(img: &mut RgbaImage, x: i32, y: i32, rgb: [u8; 3]) {
    if x < 0 || y < 0 {
        return;
    }
    let Ok(ux) = u32::try_from(x) else {
        return;
    };
    let Ok(uy) = u32::try_from(y) else {
        return;
    };
    if ux >= img.width || uy >= img.height {
        return;
    }
    let off = ((uy as usize) * (img.width as usize) + (ux as usize)) * 4;
    img.pixels[off] = rgb[0];
    img.pixels[off + 1] = rgb[1];
    img.pixels[off + 2] = rgb[2];
    img.pixels[off + 3] = 255;
}

fn fill_rect(img: &mut RgbaImage, x: i32, y: i32, w: i32, h: i32, rgb: [u8; 3]) {
    if w <= 0 || h <= 0 {
        return;
    }
    let x1 = x.max(0);
    let y1 = y.max(0);
    let x2 = x
        .saturating_add(w)
        .min(i32::try_from(img.width).unwrap_or(i32::MAX));
    let y2 = y
        .saturating_add(h)
        .min(i32::try_from(img.height).unwrap_or(i32::MAX));
    for py in y1..y2 {
        for px in x1..x2 {
            set_pixel(img, px, py, rgb);
        }
    }
}

fn draw_rect_outline(
    img: &mut RgbaImage,
    left: i32,
    top: i32,
    width: i32,
    height: i32,
    thickness: i32,
    rgb: [u8; 3],
) {
    if width <= 0 || height <= 0 || thickness <= 0 {
        return;
    }
    let stroke = thickness.min(width).min(height);
    fill_rect(img, left, top, width, stroke, rgb);
    fill_rect(
        img,
        left,
        top.saturating_add(height).saturating_sub(stroke),
        width,
        stroke,
        rgb,
    );
    fill_rect(img, left, top, stroke, height, rgb);
    fill_rect(
        img,
        left.saturating_add(width).saturating_sub(stroke),
        top,
        stroke,
        height,
        rgb,
    );
}

fn draw_som_badge(
    img: &mut RgbaImage,
    anchor_x: i32,
    anchor_y: i32,
    label: &str,
    scale: i32,
    bg: [u8; 3],
) {
    let char_count = i32::try_from(label.chars().count()).unwrap_or(0);
    if char_count == 0 {
        return;
    }
    let pad_x = 3 * scale;
    let pad_y = 2 * scale;
    let glyph_w = 5 * scale;
    let glyph_h = 7 * scale;
    let gap = scale;
    let badge_w = pad_x * 2 + char_count * glyph_w + (char_count - 1).max(0) * gap;
    let badge_h = pad_y * 2 + glyph_h;

    let max_x = i32::try_from(img.width)
        .unwrap_or(0)
        .saturating_sub(badge_w)
        .max(0);
    let max_y = i32::try_from(img.height)
        .unwrap_or(0)
        .saturating_sub(badge_h)
        .max(0);
    let bx = anchor_x.clamp(0, max_x);
    let by = anchor_y.clamp(0, max_y);

    fill_rect(
        img,
        bx.saturating_sub(1),
        by.saturating_sub(1),
        badge_w + 2,
        badge_h + 2,
        [12, 12, 16],
    );
    fill_rect(img, bx, by, badge_w, badge_h, bg);

    let mut cursor_x = bx + pad_x;
    let cursor_y = by + pad_y;
    for ch in label.chars() {
        let rows = glyph_5x7(ch);
        for (ry, bits) in rows.iter().enumerate() {
            for rx in 0..5_i32 {
                if (bits >> (4 - rx)) & 1 == 1 {
                    let gx = cursor_x + rx * scale;
                    let gy = cursor_y + i32::try_from(ry).unwrap_or(0) * scale;
                    fill_rect(img, gx, gy, scale, scale, [255, 255, 255]);
                }
            }
        }
        cursor_x += glyph_w + gap;
    }
}

/// 5x7 monochrome bitmap font for `SoM` badge characters (`e`, `E`, `0`..`9`, `?`).
const fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        'e' => [
            0b00000, 0b01110, 0b10001, 0b11111, 0b10000, 0b01110, 0b00000,
        ],
        'E' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
        ],
        '0' => [
            0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        '1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        '2' => [
            0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
        ],
        '3' => [
            0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        '4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        '5' => [
            0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
        ],
        '6' => [
            0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
        ],
        '7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        '8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        '9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100,
        ],
        _ => [
            0b01110, 0b10001, 0b00010, 0b00100, 0b00100, 0b00000, 0b00100,
        ],
    }
}

/// Writes `som_png` using strict no-clobber semantics (`0600` regular file, refusing symlinks)
/// and attaches Set-of-Mark metadata to a snapshot [`CommandOutput`].
///
/// # Errors
///
/// Returns [`CliError`] on symlink violations, pre-existing `--som-out` file (`already_exists`),
/// or filesystem write failure.
pub fn attach_som_overlay(
    output: &mut CommandOutput,
    seq: u64,
    som_png: &[u8],
    out_path: Option<&str>,
    include_base64: bool,
) -> Result<(), CliError> {
    attach_som_overlay_in_dir(
        output,
        seq,
        som_png,
        out_path,
        include_base64,
        Path::new("."),
    )
}

pub(crate) fn attach_som_overlay_in_dir(
    output: &mut CommandOutput,
    seq: u64,
    som_png: &[u8],
    out_path: Option<&str>,
    include_base64: bool,
    auto_dir: &Path,
) -> Result<(), CliError> {
    let written_path = if let Some(dest) = out_path {
        write_private_file_no_clobber(Path::new(dest), som_png)?;
        Some(dest.to_string())
    } else if !include_base64 {
        let stem = format!("som-seq-{seq}");
        let created = write_private_file_auto_named(auto_dir, &stem, "png", som_png)?;
        Some(created.to_string_lossy().into_owned())
    } else {
        None
    };

    let b64 = include_base64.then(|| encode_base64(som_png));
    let dims = crate::backend::png_dimensions(som_png);

    if let Some(path) = &written_path {
        let _ = write!(output.text, "\nsom: {path} ({} bytes)", som_png.len());
    } else {
        let _ = write!(output.text, "\nsom: {} bytes (base64)", som_png.len());
    }
    if let Some(encoded) = &b64 {
        let _ = write!(output.text, "\nsom_base64: {encoded}");
    }

    let mut som_obj = serde_json::Map::new();
    if let Some(path) = written_path {
        som_obj.insert("path".to_string(), json!(path));
    }
    som_obj.insert("mimeType".to_string(), json!("image/png"));
    som_obj.insert("bytes".to_string(), json!(som_png.len()));
    if let Some((w, h)) = dims {
        som_obj.insert("width".to_string(), json!(w));
        som_obj.insert("height".to_string(), json!(h));
    }
    if let Some(encoded) = b64 {
        som_obj.insert("base64".to_string(), json!(encoded));
    }

    if let Value::Object(map) = &mut output.json {
        map.insert("som".to_string(), Value::Object(som_obj));
    }
    Ok(())
}

/// Atomically creates a new `0600` file at `path` without clobbering any existing file and
/// refusing symlinks along ancestor components or at the target path.
///
/// # Errors
///
/// Returns [`CliError`] with code `"already_exists"`, `"unsafe_path"`, or `"io_error"`.
pub fn write_private_file_no_clobber(path: &Path, bytes: &[u8]) -> Result<(), CliError> {
    let resolved = resolve_dir_path(path);
    check_no_symlink_components(&resolved, "SoM output file")?;
    let parent = resolved
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            CliError::bad_request(
                "unsafe_path",
                format!(
                    "output file has no parent directory: {}",
                    resolved.display()
                ),
            )
        })?;
    if let Some(meta) = check_not_symlink(parent, "SoM output directory")? {
        if !meta.is_dir() {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!(
                    "output parent path is not a directory: {}",
                    parent.display()
                ),
            ));
        }
    } else {
        fs::create_dir_all(parent).map_err(|err| {
            CliError::runtime(
                "io_error",
                format!("failed to create directory {}: {err}", parent.display()),
            )
        })?;
        check_no_symlink_components(&resolved, "SoM output file")?;
    }

    if check_not_symlink(&resolved, "SoM output file")?.is_some() {
        return Err(CliError::bad_request(
            "already_exists",
            format!(
                "refusing to overwrite existing SoM output file: {}",
                path.display()
            ),
        ));
    }

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&resolved).map_err(|err| {
        if err.kind() == io::ErrorKind::AlreadyExists {
            CliError::bad_request(
                "already_exists",
                format!(
                    "refusing to overwrite existing SoM output file: {}",
                    path.display()
                ),
            )
        } else {
            CliError::runtime(
                "io_error",
                format!("failed to create {}: {err}", resolved.display()),
            )
        }
    })?;
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&resolved);
        return Err(CliError::runtime(
            "io_error",
            format!("failed to write {}: {err}", resolved.display()),
        ));
    }
    Ok(())
}

struct PrivateTempFile {
    path: PathBuf,
}

impl PrivateTempFile {
    fn write_in(dir: &Path, stem: &str, ext: &str, bytes: &[u8]) -> Result<Self, CliError> {
        ensure_private_dir(dir, "vision temp directory")?;
        let seq = VISION_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(".{stem}.{}.{seq}.{ext}", std::process::id()));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&path).map_err(|err| {
            CliError::runtime(
                "io_error",
                format!("failed to create temp vision file: {err}"),
            )
        })?;
        if let Err(err) = file.write_all(bytes).and_then(|()| file.flush()) {
            drop(file);
            let _ = fs::remove_file(&path);
            return Err(CliError::runtime(
                "io_error",
                format!("failed to write temp vision file: {err}"),
            ));
        }
        Ok(Self { path })
    }
}

impl Drop for PrivateTempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(target_os = "macos")]
fn write_private_regular_file(path: &Path, bytes: &[u8]) -> Result<(), CliError> {
    if let Some(meta) = check_not_symlink(path, "vision helper file")? {
        if !meta.is_file() {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!("helper path is not a regular file: {}", path.display()),
            ));
        }
        if fs::read(path).is_ok_and(|existing| existing == bytes) {
            return Ok(());
        }
    }
    let parent = path.parent().ok_or_else(|| {
        CliError::bad_request("unsafe_path", "vision helper has no parent directory")
    })?;
    let seq = VISION_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".helper.tmp.{}.{seq}", std::process::id()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp).map_err(|err| {
        CliError::runtime("io_error", format!("failed creating helper file: {err}"))
    })?;
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(CliError::runtime(
            "io_error",
            format!("failed writing helper file: {err}"),
        ));
    }
    drop(file);
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(CliError::runtime(
            "io_error",
            format!("failed installing helper file: {err}"),
        ));
    }
    Ok(())
}

fn resolve_dir_path(raw: &Path) -> PathBuf {
    if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| raw.to_path_buf(), |cwd| cwd.join(raw))
    }
}

fn is_macos_system_symlink(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        let expected = match path.to_str() {
            Some("/var") => "private/var",
            Some("/tmp") => "private/tmp",
            Some("/etc") => "private/etc",
            _ => return false,
        };
        fs::read_link(path).is_ok_and(|target| {
            let s = target.to_string_lossy();
            s == expected || s == format!("/{expected}")
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        false
    }
}

fn check_not_symlink(path: &Path, label: &str) -> Result<Option<fs::Metadata>, CliError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(CliError::bad_request(
                    "unsafe_path",
                    format!("refusing symbolic link at {label}: {}", path.display()),
                ));
            }
            Ok(Some(meta))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(CliError::runtime(
            "io_error",
            format!("failed to inspect {label}: {err}"),
        )),
    }
}

fn check_no_parent_dir_components(path: &Path, label: &str) -> Result<(), CliError> {
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(CliError::bad_request(
            "unsafe_path",
            format!(
                "refusing parent-directory (`..`) component in {label}: {}",
                path.display()
            ),
        ));
    }
    Ok(())
}

fn check_no_symlink_components(path: &Path, label: &str) -> Result<(), CliError> {
    check_no_parent_dir_components(path, label)?;
    let mut cur = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => cur.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(CliError::bad_request(
                    "unsafe_path",
                    format!(
                        "refusing parent-directory (`..`) component in {label}: {}",
                        path.display()
                    ),
                ));
            }
            Component::Normal(part) => {
                cur.push(part);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() && !is_macos_system_symlink(&cur) {
                            return Err(CliError::bad_request(
                                "unsafe_path",
                                format!("refusing symbolic link at {label}: {}", cur.display()),
                            ));
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => break,
                    Err(err) => {
                        return Err(CliError::runtime(
                            "io_error",
                            format!("failed to inspect {label}: {err}"),
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

fn set_private_dir_mode(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

fn ensure_private_dir(dir: &Path, label: &str) -> Result<(), CliError> {
    let resolved = resolve_dir_path(dir);
    check_no_symlink_components(&resolved, label)?;
    let mut ancestors = Vec::new();
    let mut cur = resolved.clone();
    while !cur.exists() {
        ancestors.push(cur.clone());
        if !cur.pop() {
            break;
        }
    }
    if let Some(meta) = check_not_symlink(&cur, label)? {
        if !meta.is_dir() {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!("{label} ancestor is not a directory: {}", cur.display()),
            ));
        }
    }
    for to_create in ancestors.into_iter().rev() {
        check_not_symlink(&to_create, label)?;
        if let Err(err) = fs::create_dir(&to_create) {
            if err.kind() != io::ErrorKind::AlreadyExists {
                return Err(CliError::runtime(
                    "io_error",
                    format!("failed to create {}: {err}", to_create.display()),
                ));
            }
        }
        set_private_dir_mode(&to_create).map_err(|err| {
            CliError::runtime(
                "io_error",
                format!("failed to set 0700 on {}: {err}", to_create.display()),
            )
        })?;
    }
    if let Some(meta) = check_not_symlink(&resolved, label)? {
        if !meta.is_dir() {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!("{label} is not a directory: {}", resolved.display()),
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let my_uid = current_effective_uid().ok_or_else(|| {
                CliError::runtime(
                    "integrity_error",
                    format!(
                        "unable to determine current user UID to verify ownership of {label}: {}",
                        resolved.display()
                    ),
                )
            })?;
            if meta.uid() != my_uid {
                return Err(CliError::runtime(
                    "integrity_error",
                    format!(
                        "{label} is owned by uid {} (expected {}): {}",
                        meta.uid(),
                        my_uid,
                        resolved.display()
                    ),
                ));
            }
        }
        set_private_dir_mode(&resolved).map_err(|err| {
            CliError::runtime(
                "io_error",
                format!("failed to set 0700 on {}: {err}", resolved.display()),
            )
        })?;
    }
    Ok(())
}

fn sha256_file_hex(path: &Path) -> Result<String, CliError> {
    let mut file = File::open(path).map_err(|err| {
        CliError::runtime(
            "io_error",
            format!("failed to open {} for SHA-256 check: {err}", path.display()),
        )
    })?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 32 * 1024].into_boxed_slice();
    loop {
        let n = file.read(&mut buf).map_err(|err| {
            CliError::runtime(
                "io_error",
                format!("failed to read {} for SHA-256 check: {err}", path.display()),
            )
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

/// Computes lowercase hex `SHA-256` digest of an in-memory byte slice.
#[must_use]
pub fn sha256_bytes_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_lower(&hasher.finalize())
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

struct BoundedOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn read_bounded_pipe<R: io::Read + Send + 'static>(
    mut reader: R,
    limit: usize,
) -> (mpsc::Receiver<Vec<u8>>, thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let rem = limit.saturating_sub(buf.len());
                    if rem > 0 {
                        buf.extend_from_slice(&chunk[..n.min(rem)]);
                    }
                }
            }
        }
        let _ = tx.send(buf);
    });
    (rx, handle)
}

fn run_command_bounded(
    bin: &Path,
    args: &[String],
    timeout: Duration,
    max_stdout: usize,
    max_stderr: usize,
) -> Result<BoundedOutput, CliError> {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| {
            CliError::runtime(
                "vision_error",
                format!("failed to spawn {}: {err}", bin.display()),
            )
        })?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_reader = stdout_pipe.map(|p| read_bounded_pipe(p, max_stdout));
    let stderr_reader = stderr_pipe.map(|p| read_bounded_pipe(p, max_stderr));

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(CliError::runtime(
                        "vision_timeout",
                        format!("{} timed out after {}s", bin.display(), timeout.as_secs()),
                    ));
                }
                thread::sleep(CHILD_POLL_INTERVAL);
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(CliError::runtime(
                    "vision_error",
                    format!("failed waiting on {}: {err}", bin.display()),
                ));
            }
        }
    };

    let collect = |pair: Option<(mpsc::Receiver<Vec<u8>>, thread::JoinHandle<()>)>| -> Vec<u8> {
        let Some((rx, handle)) = pair else {
            return Vec::new();
        };
        let data = rx.recv_timeout(Duration::from_secs(2)).unwrap_or_default();
        let _ = handle.join();
        data
    };

    Ok(BoundedOutput {
        status,
        stdout: collect(stdout_reader),
        stderr: collect(stderr_reader),
    })
}
