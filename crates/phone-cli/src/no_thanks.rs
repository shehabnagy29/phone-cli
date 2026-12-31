//! Dedicated `phone no-thanks` command to uninstall Claude (`com.anthropic.claude`)
//! from a connected iPhone or Android device.
//!
//! Default mode runs the visible on-screen uninstall flow (Android Settings App Info
//! or iOS `SpringBoard` hold) using language-independent resource IDs, accessibility
//! identifiers, and verified localized labels while enforcing strict target-match
//! and verification stop conditions. Explicit `--direct` (alias `--confirm`) runs
//! direct platform uninstallation with the same presence check and post-removal
//! verification.

use std::collections::HashSet;
use std::io::Write;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use lusor_drivers::interact::{InteractElement, Point, RawScreen};
use lusor_drivers::uiautomator::ScreenSize;
use lusor_drivers::wda::{parse_wda_a11y_tree, WdaClient, WdaError};
use serde_json::json;

use crate::backend::{resolve_local_target_for_no_thanks, LocalAdbBackend, ResolvedLocalTarget};
use crate::cli::{GlobalOptions, TargetPlatform};
use crate::device_aliases::canonical_device_key;
use crate::ios_native::{IosNativeBackend, NativeIosDriver, WdaIosAdapter};
use crate::lease::{enforce_default_device_lease, precheck_explicit_device_lease};
use crate::output::{CliError, CommandOutput};
use crate::session::{default_session_key, default_sessions_dir, SessionLockGuard};
use crate::vphone::VphoneBackend;
use crate::wda::list_booted_simulators;

/// Hardcoded bundle/package identifier removed by `phone no-thanks`.
pub const CLAUDE_APP_ID: &str = "com.anthropic.claude";

/// Locked stdout line printed when `com.anthropic.claude` is uninstalled and verified gone.
pub const UNINSTALLED_STDOUT: &str = "ok: uninstalled Claude (com.anthropic.claude)";

/// Locked stdout line printed when `com.anthropic.claude` is not installed.
pub const NOT_INSTALLED_STDOUT: &str = "ok: Claude (com.anthropic.claude) is not installed";

const IOS_HOLD_DURATION_MS: u32 = 1_200;
const IOS_HOME_SWIPE_DURATION_MS: u32 = 300;
const MAX_IOS_HOME_SWIPES: usize = 8;
const DEFAULT_SETTLE_DELAY: Duration = Duration::from_millis(600);
const DEFAULT_VERIFY_POLL_DELAY: Duration = Duration::from_millis(500);
const DEFAULT_VERIFY_ATTEMPTS: usize = 8;
const DEFAULT_SNAPSHOT_RETRIES: usize = 3;

/// Verified localized Android "Uninstall" labels (never relies on generic `button2` alone).
const ANDROID_UNINSTALL_LABELS: &[&str] = &[
    "uninstall",
    "제거",
    "설치 제거",
    "アンインストール",
    "卸载",
    "解除安裝",
    "desinstalar",
    "désinstaller",
    "deinstallieren",
    "disinstalla",
    "verwijderen",
    "de-installeren",
    "удалить",
    "odinstaluj",
    "kaldır",
    "إلغاء التثبيت",
    "अनइंस्टॉल करें",
    "अनइंस्टॉल",
    "hapus instalan",
    "uninstal",
    "copot pemasangan",
    "nyahpasang",
    "gỡ cài đặt",
    "ถอนการติดตั้ง",
    "avinstallera",
    "avinstaller",
    "afinstaller",
    "poista",
    "poista asennus",
    "odinstalovat",
    "odinštalovať",
    "deinstaliraj",
    "eltávolítás",
    "dezinstalare",
    "dezinstalează",
    "видалити",
    "κατάργηση εγκατάστασης",
    "απεγκατάσταση",
    "הסר התקנה",
    "הסרת התקנה",
];

/// Verified localized Android positive dialog confirm labels (used only inside a dialog
/// that positively names Claude).
const ANDROID_CONFIRM_OK_LABELS: &[&str] = &[
    "ok",
    "확인",
    "はい",
    "确定",
    "確定",
    "aceptar",
    "oui",
    "ja",
    "sim",
    "sì",
    "да",
    "ок",
    "tak",
    "tamam",
    "موافق",
    "حسنًا",
    "ठीक है",
    "ya",
    "oke",
    "ตกลง",
    "ano",
    "u redu",
    "igen",
    "da",
    "так",
    "ναι",
    "אישור",
];

/// Verified localized Cancel labels explicitly rejected on every confirm step.
const CANCEL_LABELS: &[&str] = &[
    "cancel",
    "취소",
    "キャンセル",
    "取消",
    "cancelar",
    "annuler",
    "abbrechen",
    "annulla",
    "annuleren",
    "отмена",
    "anuluj",
    "iptal",
    "i\u{0307}ptal",
    "إلغاء",
    "रद्द करें",
    "batal",
    "hủy",
    "ยกเลิก",
    "avbryt",
    "annuller",
    "peru",
    "peruuta",
    "zrušit",
    "zrušiť",
    "odustani",
    "mégse",
    "anulare",
    "anulează",
    "скасувати",
    "ακύρωση",
    "ביטול",
];

/// Verified localized iOS `SpringBoard` context-menu "Remove App" / "Delete App" labels.
const IOS_REMOVE_APP_LABELS: &[&str] = &[
    "remove app",
    "delete app",
    "앱 제거",
    "앱 삭제",
    "アプリを削除",
    "appを削除",
    "移除 app",
    "移除app",
    "删除 app",
    "删除app",
    "移除應用程式",
    "刪除應用程式",
    "eliminar app",
    "eliminar aplicación",
    "supprimer l'app",
    "supprimer l'application",
    "app entfernen",
    "app löschen",
    "remover app",
    "apagar app",
    "rimuovi app",
    "elimina app",
    "verwijder app",
    "удалить приложение",
    "usuń aplikację",
    "uygulamayı sil",
    "uygulamayı kaldır",
    "إزالة التطبيق",
    "حذف التطبيق",
    "ऐप हटाएँ",
    "ऐप हटाएं",
    "ऐप डिलीट करें",
    "hapus app",
    "hapus aplikasi",
    "xóa ứng dụng",
    "เอาแอปออก",
    "ลบแอป",
    "ta bort app",
    "radera app",
    "fjern app",
    "slet app",
    "poista appi",
    "odstranit aplikaci",
    "smazat aplikaci",
    "видалити програму",
    "αφαίρεση εφαρμογής",
    "הסרת היישום",
];

/// Verified localized iOS "Delete App" sheet button labels (strictly excluding "Remove from Home Screen").
const IOS_DELETE_APP_LABELS: &[&str] = &[
    "delete app",
    "앱 삭제",
    "アプリを削除",
    "appを削除",
    "删除 app",
    "删除app",
    "刪除應用程式",
    "eliminar app",
    "eliminar aplicación",
    "supprimer l'app",
    "supprimer l'application",
    "app löschen",
    "apagar app",
    "elimina app",
    "verwijder app",
    "удалить приложение",
    "usuń aplikację",
    "uygulamayı sil",
    "حذف التطبيق",
    "ऐप डिलीट करें",
    "hapus app",
    "hapus aplikasi",
    "xóa ứng dụng",
    "ลบแอป",
    "radera app",
    "slett app",
    "slet app",
    "poista appi",
    "smazat aplikaci",
    "видалити програму",
    "διαγραφή εφαρμογής",
    "מחיקת היישום",
];

/// Verified localized iOS final confirmation "Delete" button labels.
const IOS_CONFIRM_DELETE_LABELS: &[&str] = &[
    "delete",
    "삭제",
    "削除",
    "删除",
    "刪除",
    "eliminar",
    "supprimer",
    "löschen",
    "apagar",
    "elimina",
    "verwijder",
    "verwijderen",
    "удалить",
    "usuń",
    "sil",
    "حذف",
    "हटाएँ",
    "हटाएं",
    "डिलीट करें",
    "hapus",
    "xóa",
    "ลบ",
    "radera",
    "slett",
    "slet",
    "poista",
    "smazat",
    "видалити",
    "διαγραφή",
    "מחיקה",
];

/// Labels that only hide an app from the iOS Home Screen without uninstalling it.
const IOS_HIDE_ONLY_PHRASES: &[&str] = &[
    "remove from home screen",
    "홈 화면에서 제거",
    "ホーム画面から取り除く",
    "从主屏幕移除",
    "從主畫面移除",
    "eliminar de la pantalla de inicio",
    "supprimer de l'écran d'accueil",
    "vom home-bildschirm entfernen",
    "remover da tela de início",
    "rimuovi dalla schermata home",
    "verwijder van beginscherm",
    "удалить с экрана «домой»",
    "usuń z ekranu początkowego",
    "ana ekrandan kaldır",
    "إزالة من الشاشة الرئيسية",
    "होम स्क्रीन से हटाएँ",
    "hapus dari layar utama",
    "xóa khỏi màn hình chính",
    "เอาออกจากหน้าจอโฮม",
];

/// Timing parameters for on-screen UI flows (overridden to zero in unit tests).
#[derive(Debug, Clone, Copy)]
pub(crate) struct FlowTiming {
    pub settle_delay: Duration,
    pub verify_poll_delay: Duration,
    pub verify_attempts: usize,
    pub snapshot_retries: usize,
}

impl Default for FlowTiming {
    fn default() -> Self {
        Self {
            settle_delay: DEFAULT_SETTLE_DELAY,
            verify_poll_delay: DEFAULT_VERIFY_POLL_DELAY,
            verify_attempts: DEFAULT_VERIFY_ATTEMPTS,
            snapshot_retries: DEFAULT_SNAPSHOT_RETRIES,
        }
    }
}

/// Abstract Android device operations for `phone no-thanks` (testable with stubs).
pub(crate) trait NoThanksAndroidOps {
    fn device_id(&self) -> &str;
    fn is_claude_installed(&mut self) -> Result<bool, String>;
    fn open_claude_app_info(&mut self) -> Result<(), String>;
    fn snapshot(&mut self) -> Result<RawScreen, String>;
    fn tap(&mut self, point: Point) -> Result<(), String>;
    fn direct_uninstall_claude(&mut self) -> Result<(), String>;
}

/// Abstract iOS device operations for `phone no-thanks` (testable with stubs).
pub(crate) trait NoThanksIosOps {
    fn device_id(&self) -> &str;
    fn presence_method(&self) -> &'static str;
    fn direct_method(&self) -> &'static str;
    /// Returns `Ok(Some(true))` if installed, `Ok(Some(false))` if confirmed absent,
    /// or `Ok(None)` if this transport cannot query installed apps authoritatively.
    fn is_claude_installed(&mut self) -> Result<Option<bool>, String>;
    /// Verifies that no other installed bundle shares the `"Claude"` display name or
    /// contains `com.anthropic.claude` before starting the visible `SpringBoard` flow,
    /// returning whether a label-only icon match is safe or an exact bundle ID is required.
    fn verify_unique_claude_display_identity(&mut self) -> Result<IosClaudeIdentityPolicy, String>;
    fn press_home(&mut self) -> Result<(), String>;
    fn snapshot(&mut self) -> Result<RawScreen, String>;
    fn swipe(&mut self, start: Point, end: Point, duration_ms: u32) -> Result<(), String>;
    fn long_press(&mut self, point: Point, duration_ms: u32) -> Result<(), String>;
    fn tap(&mut self, point: Point) -> Result<(), String>;
    fn direct_uninstall_claude(&mut self) -> Result<(), String>;
}

fn not_installed_output(device: &str, method: &str) -> CommandOutput {
    CommandOutput::ok(
        NOT_INSTALLED_STDOUT,
        json!({
            "action": "no_thanks",
            "bundleId": CLAUDE_APP_ID,
            "status": "not_installed",
            "verified": true,
            "method": method,
            "device": device,
        }),
    )
}

fn uninstalled_output(device: &str, method: &str) -> CommandOutput {
    CommandOutput::ok(
        UNINSTALLED_STDOUT,
        json!({
            "action": "no_thanks",
            "bundleId": CLAUDE_APP_ID,
            "status": "uninstalled",
            "verified": true,
            "method": method,
            "device": device,
        }),
    )
}

fn sleep_if_nonzero(delay: Duration) {
    if !delay.is_zero() {
        thread::sleep(delay);
    }
}

fn normalize_label(raw: &str) -> String {
    let unified = raw.replace(['\u{2018}', '\u{2019}', '\u{02BC}'], "'");
    let mut out = String::with_capacity(unified.len());
    let mut prev_space = false;
    for ch in unified.trim().chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        }
    }
    out
}

fn contains_claude_name(raw: &str) -> bool {
    let lower = normalize_label(raw);
    if lower.contains(CLAUDE_APP_ID) {
        return true;
    }
    let bytes = lower.as_bytes();
    let needle = b"claude";
    let mut start = 0usize;
    while let Some(rel) = lower[start..].find("claude") {
        let pos = start + rel;
        let before_ok = pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric();
        let after = pos + needle.len();
        let after_ok = after >= bytes.len() || !bytes[after].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        start = after;
    }
    false
}

fn is_cancel_label(raw: &str) -> bool {
    let norm = normalize_label(raw);
    CANCEL_LABELS.contains(&norm.as_str())
}

fn is_hide_only_label(raw: &str) -> bool {
    let norm = normalize_label(raw);
    IOS_HIDE_ONLY_PHRASES.iter().any(|p| norm.contains(p))
}

fn element_labels(elem: &InteractElement) -> impl Iterator<Item = &str> {
    [elem.text.as_deref(), elem.desc.as_deref()]
        .into_iter()
        .flatten()
        .filter(|s| !s.trim().is_empty())
}

fn element_id_lower(elem: &InteractElement) -> Option<String> {
    elem.id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
}

fn is_android_app_title_id(id_lower: &str) -> bool {
    id_lower.ends_with(":id/entity_header_title")
        || id_lower.ends_with(":id/app_name")
        || id_lower.ends_with(":id/app_title")
        || id_lower.ends_with(":id/header_title")
}

/// Verifies that the Android App Info screen visibly shows Claude and not another app.
pub(crate) fn verify_android_app_info_screen(screen: &RawScreen) -> Result<(), String> {
    let mut found_claude = false;
    for elem in &screen.elements {
        if let Some(id_lower) = element_id_lower(elem) {
            if is_android_app_title_id(&id_lower) {
                let header_texts: Vec<&str> = element_labels(elem).collect();
                if !header_texts.is_empty() {
                    if header_texts.iter().any(|t| contains_claude_name(t)) {
                        found_claude = true;
                    } else {
                        return Err(format!(
                            "mismatched app on Settings screen (expected Claude / {CLAUDE_APP_ID}, found \"{}\")",
                            header_texts[0].trim()
                        ));
                    }
                }
            }
        }
        if element_labels(elem).any(contains_claude_name) {
            found_claude = true;
        }
    }
    if found_claude {
        Ok(())
    } else {
        Err(format!(
            "Settings screen does not visibly show Claude ({CLAUDE_APP_ID})"
        ))
    }
}

/// Positively locates the Android Uninstall button on App Info.
///
/// Requires either a resource ID containing `uninstall` or a verified localized Uninstall
/// label. Never accepts bare `com.android.settings:id/button2` without positive identification.
#[must_use]
pub(crate) fn find_android_uninstall_button(screen: &RawScreen) -> Option<Point> {
    let mut fallback_label_match: Option<Point> = None;

    for elem in &screen.elements {
        if elem.disabled == Some(true) {
            continue;
        }
        let Some(center) = elem.frame_center(screen.size) else {
            continue;
        };
        if element_labels(elem).any(is_cancel_label) {
            continue;
        }

        let id_has_uninstall = element_id_lower(elem)
            .as_deref()
            .is_some_and(|id| id.contains("uninstall"));
        if id_has_uninstall {
            return Some(center);
        }

        let label_is_uninstall = element_labels(elem).any(|lbl| {
            let norm = normalize_label(lbl);
            ANDROID_UNINSTALL_LABELS.contains(&norm.as_str())
        });
        if label_is_uninstall && fallback_label_match.is_none() {
            fallback_label_match = Some(center);
        }
    }

    fallback_label_match
}

fn is_android_dialog_text_id(id_lower: &str) -> bool {
    id_lower.ends_with(":id/alerttitle")
        || id_lower.ends_with(":id/message")
        || id_lower.ends_with(":id/dialog_title")
        || id_lower.ends_with(":id/dialog_message")
}

/// Verifies that the Android confirmation dialog is open and positively names Claude.
pub(crate) fn verify_android_confirm_dialog(screen: &RawScreen) -> Result<(), String> {
    let has_app_info_header = screen.elements.iter().any(|e| {
        element_id_lower(e)
            .as_deref()
            .is_some_and(is_android_app_title_id)
    });
    let has_standard_dialog_id = screen.elements.iter().any(|e| {
        element_id_lower(e).as_deref().is_some_and(|id| {
            id == "android:id/button1"
                || id == "android:id/button2"
                || is_android_dialog_text_id(id)
        })
    });
    let is_package_installer = screen.app.as_deref().is_some_and(|app| {
        let lower = app.to_ascii_lowercase();
        lower.contains("packageinstaller") || lower.contains("permissioncontroller")
    });

    if has_app_info_header && !has_standard_dialog_id && !is_package_installer {
        return Err(
            "uninstall confirmation dialog is not open (still on App Info or cancelled)"
                .to_string(),
        );
    }

    let mut explicit_dialog_texts: Vec<String> = Vec::new();
    let mut non_button_texts: Vec<String> = Vec::new();
    for elem in &screen.elements {
        let id_lower = element_id_lower(elem);
        let is_button = id_lower
            .as_deref()
            .is_some_and(|id| id == "android:id/button1" || id == "android:id/button2")
            || elem.class.to_ascii_lowercase().contains("button");
        if id_lower.as_deref().is_some_and(is_android_dialog_text_id) {
            for lbl in element_labels(elem) {
                explicit_dialog_texts.push(lbl.trim().to_string());
            }
        } else if !is_button {
            for lbl in element_labels(elem) {
                non_button_texts.push(lbl.trim().to_string());
            }
        }
    }

    let texts_to_check = if explicit_dialog_texts.is_empty() {
        &non_button_texts
    } else {
        &explicit_dialog_texts
    };

    if texts_to_check.iter().any(|t| contains_claude_name(t)) {
        Ok(())
    } else if let Some(first) = texts_to_check.first() {
        Err(format!(
            "confirmation dialog does not name Claude (found \"{first}\"); refusing to confirm"
        ))
    } else {
        Err("confirmation dialog is empty or closed; refusing to confirm".to_string())
    }
}

/// Positively locates the confirmation button inside a verified Android Claude uninstall dialog.
#[must_use]
pub(crate) fn find_android_confirm_button(screen: &RawScreen) -> Option<Point> {
    let mut standard_button1: Option<Point> = None;
    let mut positive_label_btn: Option<Point> = None;

    for elem in &screen.elements {
        if elem.disabled == Some(true) {
            continue;
        }
        let Some(center) = elem.frame_center(screen.size) else {
            continue;
        };
        if element_labels(elem).any(is_cancel_label) {
            continue;
        }

        let id_lower = element_id_lower(elem);
        if id_lower
            .as_deref()
            .is_some_and(|id| id.contains("uninstall") && !id.contains("cancel"))
        {
            return Some(center);
        }

        if id_lower.as_deref() == Some("android:id/button1") && standard_button1.is_none() {
            standard_button1 = Some(center);
            continue;
        }

        let is_button_class = elem.class.to_ascii_lowercase().contains("button");
        if is_button_class
            && element_labels(elem).any(|lbl| {
                let norm = normalize_label(lbl);
                ANDROID_UNINSTALL_LABELS.contains(&norm.as_str())
                    || ANDROID_CONFIRM_OK_LABELS.contains(&norm.as_str())
            })
            && positive_label_btn.is_none()
        {
            positive_label_btn = Some(center);
        }
    }

    standard_button1.or(positive_label_btn)
}

fn is_springboard_app(app: Option<&str>) -> bool {
    match app.map(str::trim).filter(|s| !s.is_empty()) {
        None => true,
        Some(name) => {
            name.eq_ignore_ascii_case("com.apple.springboard")
                || name.eq_ignore_ascii_case("springboard")
        }
    }
}

fn is_claude_display_name(raw: &str) -> bool {
    let norm = normalize_label(raw);
    norm == "claude" || norm.starts_with("claude,")
}

/// Minimal installed app identity record used for pre-UI uniqueness verification on iOS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InstalledAppIdentity {
    pub bundle_id: String,
    pub display_names: Vec<String>,
    pub display_names_known: bool,
}

/// `SpringBoard` icon matching policy returned by pre-UI installed-app identity verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IosClaudeIdentityPolicy {
    /// All other installed bundles have verified non-conflicting display-name metadata.
    AllowLabelOnly,
    /// Display-name uniqueness could not be proven across all other installed bundles,
    /// so the `SpringBoard` icon must carry exact `id == com.anthropic.claude`.
    RequireExactIconBundleId,
}

/// Refuses the visible iOS `SpringBoard` flow if any installed bundle other than exact
/// `com.anthropic.claude` has display name `"Claude"` (or `"Claude,..."`) or contains
/// `com.anthropic.claude` in its bundle ID.
///
/// When any other installed bundle lacks known display-name metadata (such as an ID-only
/// `vphone` `apps.list` entry), returns [`IosClaudeIdentityPolicy::RequireExactIconBundleId`]
/// so the visible flow requires exact `id == com.anthropic.claude` on the `SpringBoard` icon.
pub(crate) fn check_unique_claude_installed_apps(
    apps: &[InstalledAppIdentity],
) -> Result<IosClaudeIdentityPolicy, String> {
    let mut found_claude = false;
    let mut conflicts: Vec<String> = Vec::new();
    let mut unknown_other_display_names = false;
    for app in apps {
        let trimmed_id = app.bundle_id.trim();
        if trimmed_id.is_empty() {
            continue;
        }
        if trimmed_id == CLAUDE_APP_ID {
            found_claude = true;
            continue;
        }
        let id_lower = trimmed_id.to_ascii_lowercase();
        let bundle_conflicts = id_lower.contains(CLAUDE_APP_ID);
        let name_conflicts = app
            .display_names
            .iter()
            .any(|name| is_claude_display_name(name));
        if bundle_conflicts || name_conflicts {
            let owned = trimmed_id.to_string();
            if !conflicts.iter().any(|existing| existing == &owned) {
                conflicts.push(owned);
            }
        } else if !app.display_names_known {
            unknown_other_display_names = true;
        }
    }
    if !conflicts.is_empty() {
        conflicts.sort();
        return Err(format!(
            "ambiguous iOS Claude app identity: found conflicting installed bundle(s) {} alongside {CLAUDE_APP_ID}; refusing visible SpringBoard uninstall",
            conflicts.join(", ")
        ));
    }
    if !found_claude {
        return Err(format!(
            "installed apps list did not contain {CLAUDE_APP_ID}; cannot verify unique Claude display identity"
        ));
    }
    if unknown_other_display_names {
        Ok(IosClaudeIdentityPolicy::RequireExactIconBundleId)
    } else {
        Ok(IosClaudeIdentityPolicy::AllowLabelOnly)
    }
}

fn looks_like_other_bundle_id(id_lower: &str) -> bool {
    if id_lower == CLAUDE_APP_ID {
        return false;
    }
    if id_lower.contains(CLAUDE_APP_ID) {
        return true;
    }
    let prefixes = ["com.", "org.", "io.", "ai.", "net.", "app.", "me."];
    prefixes.iter().any(|p| id_lower.starts_with(p)) && id_lower.matches('.').count() >= 2
}

fn is_ios_icon_candidate_class(class_name: &str) -> bool {
    let lower = class_name.to_ascii_lowercase();
    !lower.contains("textfield")
        && !lower.contains("searchfield")
        && !lower.contains("keyboard")
        && lower != "key"
        && !lower.contains("navigationbar")
        && !lower.contains("statusbar")
        && !lower.contains("tabbar")
}

/// Matched iOS `SpringBoard` icon candidate for Claude.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MatchedIosClaudeIcon {
    pub point: Point,
    pub exact_bundle_id: bool,
}

/// Outcome of scanning one iOS `SpringBoard` page for the Claude app icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaudeIconMatch {
    Found(MatchedIosClaudeIcon),
    None,
    Ambiguous(usize),
}

/// Positively locates the `Claude` app icon on iOS `SpringBoard`.
///
/// Rejects sibling or prefixed bundle IDs (such as `com.anthropic.claude.beta`) and
/// returns [`ClaudeIconMatch::Ambiguous`] whenever more than one candidate icon on the
/// screen matches Claude.
#[must_use]
pub(crate) fn find_ios_claude_icon(screen: &RawScreen) -> ClaudeIconMatch {
    let mut candidates: Vec<MatchedIosClaudeIcon> = Vec::new();

    for elem in &screen.elements {
        if elem.disabled == Some(true) || !is_ios_icon_candidate_class(&elem.class) {
            continue;
        }
        let Some(center) = elem.frame_center(screen.size) else {
            continue;
        };
        let id_lower = element_id_lower(elem);
        if id_lower.as_deref().is_some_and(looks_like_other_bundle_id) {
            continue;
        }
        let exact_bundle_id = id_lower.as_deref() == Some(CLAUDE_APP_ID);
        let exact_claude_label = element_labels(elem).any(is_claude_display_name);
        if exact_bundle_id || exact_claude_label {
            candidates.push(MatchedIosClaudeIcon {
                point: center,
                exact_bundle_id,
            });
        }
    }

    match candidates.len() {
        0 => ClaudeIconMatch::None,
        1 => ClaudeIconMatch::Found(candidates[0]),
        count => ClaudeIconMatch::Ambiguous(count),
    }
}

/// Positively locates the iOS `SpringBoard` context-menu "Remove App" / "Delete App" item.
///
/// Never falls back to a blind last item or generic destructive trait alone.
#[must_use]
pub(crate) fn find_ios_remove_app_action(screen: &RawScreen) -> Option<Point> {
    let mut label_match: Option<Point> = None;

    for elem in &screen.elements {
        if elem.disabled == Some(true) {
            continue;
        }
        let Some(center) = elem.frame_center(screen.size) else {
            continue;
        };
        if element_labels(elem).any(|lbl| is_cancel_label(lbl) || is_hide_only_label(lbl)) {
            continue;
        }

        let id_lower = element_id_lower(elem);
        if id_lower.as_deref().is_some_and(|id| {
            !id.contains("cancel")
                && !id.contains("home-screen")
                && !id.contains("homescreen")
                && (id.contains("delete-app")
                    || id.contains("delete_app")
                    || id.contains("remove-app")
                    || id.contains("remove_app")
                    || id.contains("sbiconmenudeleteapp")
                    || id.contains("sbiconmenuremoveapp")
                    || id.contains("uninstall"))
        }) {
            return Some(center);
        }

        let matches_label = element_labels(elem).any(|lbl| {
            let norm = normalize_label(lbl);
            IOS_REMOVE_APP_LABELS.contains(&norm.as_str())
        });
        if matches_label && label_match.is_none() {
            label_match = Some(center);
        }
    }

    label_match
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IosAlertActionKind {
    /// Intermediate "Delete App" choice on the "Remove App" action sheet.
    DeleteAppSheet,
    /// Final "Delete" confirmation button on the confirmation alert.
    FinalDelete,
}

/// Checks whether an iOS confirmation sheet or alert positively names Claude.
fn ios_alert_mentions_claude(screen: &RawScreen) -> Result<bool, String> {
    let mut has_delete_or_cancel = false;
    let mut prompt_texts: Vec<String> = Vec::new();

    for elem in &screen.elements {
        let labels: Vec<&str> = element_labels(elem).collect();
        if labels.iter().any(|lbl| {
            let norm = normalize_label(lbl);
            is_cancel_label(lbl)
                || IOS_DELETE_APP_LABELS.contains(&norm.as_str())
                || IOS_CONFIRM_DELETE_LABELS.contains(&norm.as_str())
        }) {
            has_delete_or_cancel = true;
            continue;
        }
        let class_lower = elem.class.to_ascii_lowercase();
        let is_text_or_alert = class_lower.contains("statictext")
            || class_lower.contains("alert")
            || class_lower.contains("sheet")
            || class_lower.contains("text");
        if is_text_or_alert {
            for lbl in labels {
                let trimmed = lbl.trim();
                if !trimmed.is_empty() {
                    prompt_texts.push(trimmed.to_string());
                }
            }
        }
    }

    if !has_delete_or_cancel {
        return Ok(false);
    }

    let claude_in_prompt = prompt_texts.iter().any(|txt| {
        let norm = normalize_label(txt);
        contains_claude_name(&norm) && norm != "claude"
    });
    if claude_in_prompt {
        return Ok(true);
    }

    let summary = prompt_texts
        .first()
        .cloned()
        .unwrap_or_else(|| "unknown alert".to_string());
    Err(format!(
        "iOS confirmation alert does not positively name Claude (found \"{summary}\"); refusing to confirm"
    ))
}

/// Positively locates the "Delete App" or final "Delete" button inside a verified Claude alert.
#[must_use]
pub(crate) fn find_ios_alert_delete_button(
    screen: &RawScreen,
) -> Option<(Point, IosAlertActionKind)> {
    let mut final_delete: Option<Point> = None;

    for elem in &screen.elements {
        if elem.disabled == Some(true) {
            continue;
        }
        let Some(center) = elem.frame_center(screen.size) else {
            continue;
        };
        if element_labels(elem).any(|lbl| is_cancel_label(lbl) || is_hide_only_label(lbl)) {
            continue;
        }

        let id_lower = element_id_lower(elem);
        if id_lower.as_deref().is_some_and(|id| {
            !id.contains("cancel")
                && !id.contains("home-screen")
                && !id.contains("homescreen")
                && (id.contains("delete-app") || id.contains("delete_app"))
        }) {
            return Some((center, IosAlertActionKind::DeleteAppSheet));
        }

        if element_labels(elem).any(|lbl| {
            let norm = normalize_label(lbl);
            IOS_DELETE_APP_LABELS.contains(&norm.as_str())
        }) {
            return Some((center, IosAlertActionKind::DeleteAppSheet));
        }

        let id_is_final_delete = id_lower.as_deref().is_some_and(|id| {
            !id.contains("cancel")
                && !id.contains("home-screen")
                && !id.contains("homescreen")
                && (id == "delete" || id.ends_with("-delete") || id.ends_with("_delete"))
        });
        let label_is_final_delete = element_labels(elem).any(|lbl| {
            let norm = normalize_label(lbl);
            IOS_CONFIRM_DELETE_LABELS.contains(&norm.as_str())
        });
        if (id_is_final_delete || label_is_final_delete) && final_delete.is_none() {
            final_delete = Some(center);
        }
    }

    final_delete.map(|pt| (pt, IosAlertActionKind::FinalDelete))
}

fn find_android_uninstall_on_settings<D: NoThanksAndroidOps>(
    driver: &mut D,
    device: &str,
    timing: FlowTiming,
) -> Result<Point, CliError> {
    let mut last_err = String::new();
    let retries = timing.snapshot_retries.max(1);

    for _ in 0..retries {
        sleep_if_nonzero(timing.settle_delay);
        match driver.snapshot() {
            Ok(screen) => match verify_android_app_info_screen(&screen) {
                Ok(()) => {
                    if let Some(pt) = find_android_uninstall_button(&screen) {
                        return Ok(pt);
                    }
                    last_err = format!(
                        "Settings App Info opened for Claude ({CLAUDE_APP_ID}) on {device}, but the Uninstall button could not be positively identified"
                    );
                }
                Err(mismatch) if mismatch.starts_with("mismatched app") => {
                    return Err(CliError::runtime("app_mismatch", mismatch).with_hint(format!(
                        "Refusing to tap or silently uninstall. Verify {CLAUDE_APP_ID} on {device} or pass --direct to explicitly confirm direct uninstall."
                    )));
                }
                Err(err) => {
                    last_err = err;
                }
            },
            Err(err) => {
                last_err = format!("failed to read Settings UI tree on {device}: {err}");
            }
        }
    }

    Err(CliError::runtime("uninstall_control_not_found", last_err).with_hint(format!(
        "Finish uninstalling Claude on screen in Settings, or re-run with the same device and transport flags (--device/--platform/--ios-host/--wda-url/--vphone-*) plus --direct to explicitly confirm direct uninstall of {CLAUDE_APP_ID} on {device}."
    )))
}

/// Runs the Android `phone no-thanks` workflow against an abstract [`NoThanksAndroidOps`].
pub(crate) fn run_android_no_thanks<D: NoThanksAndroidOps>(
    driver: &mut D,
    direct: bool,
    timing: FlowTiming,
) -> Result<CommandOutput, CliError> {
    let device = driver.device_id().to_string();
    let installed = driver.is_claude_installed().map_err(|err| {
        CliError::runtime(
            "presence_check_failed",
            format!("failed to check whether {CLAUDE_APP_ID} is installed on {device}: {err}"),
        )
    })?;
    if !installed {
        return Ok(not_installed_output(&device, "pm_path"));
    }

    if direct {
        driver.direct_uninstall_claude().map_err(|err| {
            CliError::runtime(
                "uninstall_failed",
                format!("direct uninstall of {CLAUDE_APP_ID} failed on {device}: {err}"),
            )
        })?;
        return verify_android_removed(driver, &device, "adb_direct", timing);
    }

    // INVARIANT: default mode runs on-screen Settings flow only and never silently falls back to adb uninstall.
    driver.open_claude_app_info().map_err(|err| {
        CliError::runtime(
            "settings_open_failed",
            format!("failed to open Android App Info for {CLAUDE_APP_ID} on {device}: {err}"),
        )
        .with_hint(format!(
            "Pass --direct to explicitly confirm direct uninstall of {CLAUDE_APP_ID} on {device}."
        ))
    })?;

    let uninstall_pt = find_android_uninstall_on_settings(driver, &device, timing)?;
    driver.tap(uninstall_pt).map_err(|err| {
        CliError::runtime(
            "tap_failed",
            format!("failed to tap Uninstall on {device}: {err}"),
        )
    })?;

    sleep_if_nonzero(timing.settle_delay);
    let dialog_screen = driver.snapshot().map_err(|err| {
        CliError::runtime(
            "dialog_snapshot_failed",
            format!("failed to read uninstall confirmation dialog on {device}: {err}"),
        )
    })?;

    if let Err(err) = verify_android_confirm_dialog(&dialog_screen) {
        return Err(CliError::runtime("dialog_verification_failed", err).with_hint(format!(
            "Refusing to confirm or silently uninstall. Finish on screen or re-run with the same device and transport flags (--device/--platform/--ios-host/--wda-url/--vphone-*) plus --direct to explicitly confirm direct uninstall of {CLAUDE_APP_ID} on {device}."
        )));
    }

    let Some(confirm_pt) = find_android_confirm_button(&dialog_screen) else {
        return Err(CliError::runtime(
            "confirm_button_not_found",
            format!(
                "confirmation dialog for Claude ({CLAUDE_APP_ID}) appeared on {device}, but the positive confirmation button could not be positively identified"
            ),
        )
        .with_hint(format!(
            "Finish confirming on screen, or re-run with the same device and transport flags (--device/--platform/--ios-host/--wda-url/--vphone-*) plus --direct to explicitly confirm direct uninstall of {CLAUDE_APP_ID} on {device}."
        )));
    };

    driver.tap(confirm_pt).map_err(|err| {
        CliError::runtime(
            "tap_failed",
            format!("failed to tap uninstall confirmation on {device}: {err}"),
        )
    })?;

    verify_android_removed(driver, &device, "android_settings_ui", timing)
}

fn verify_android_removed<D: NoThanksAndroidOps>(
    driver: &mut D,
    device: &str,
    method: &str,
    timing: FlowTiming,
) -> Result<CommandOutput, CliError> {
    let attempts = timing.verify_attempts.max(1);
    let mut last_err: Option<String> = None;
    for attempt in 0..attempts {
        if attempt > 0 {
            sleep_if_nonzero(timing.verify_poll_delay);
        }
        match driver.is_claude_installed() {
            Ok(false) => return Ok(uninstalled_output(device, method)),
            Ok(true) => {
                last_err = None;
            }
            Err(err) => {
                last_err = Some(err);
            }
        }
    }
    if let Some(err) = last_err {
        return Err(CliError::runtime(
            "uninstall_unverified",
            format!("could not verify whether {CLAUDE_APP_ID} was removed from {device}: {err}"),
        ));
    }
    Err(CliError::runtime(
        "still_installed",
        format!(
            "Claude ({CLAUDE_APP_ID}) is still installed on {device} after uninstall attempt (cancelled or incomplete)"
        ),
    )
    .with_hint(format!(
        "Finish uninstalling on screen, or pass --direct to explicitly confirm direct uninstall of {CLAUDE_APP_ID} on {device}."
    )))
}

fn is_ios_page_indicator(elem: &InteractElement) -> bool {
    let class_lower = elem.class.to_ascii_lowercase();
    if class_lower.contains("pageindicator") {
        return true;
    }
    element_id_lower(elem)
        .as_deref()
        .is_some_and(|id| id == "page control" || id == "page-control" || id == "page_control")
}

fn ios_page_indicator_value(screen: &RawScreen) -> Option<String> {
    screen
        .elements
        .iter()
        .find(|e| is_ios_page_indicator(e))
        .map(|e| {
            e.value
                .as_deref()
                .or(e.text.as_deref())
                .or(e.desc.as_deref())
                .unwrap_or("")
                .trim()
                .to_string()
        })
}

fn is_ios_app_library_screen(screen: &RawScreen, had_page_indicator: bool) -> bool {
    if had_page_indicator && ios_page_indicator_value(screen).is_none() {
        return true;
    }
    screen.elements.iter().any(|elem| {
        let class_lower = elem.class.to_ascii_lowercase();
        if class_lower.contains("searchfield") || class_lower.contains("searchbar") {
            return true;
        }
        if element_id_lower(elem).as_deref().is_some_and(|id| {
            id.contains("dewey")
                || id.contains("app-library")
                || id.contains("app_library")
                || id.contains("applibrary")
        }) {
            return true;
        }
        let is_input_like = class_lower.contains("textfield") || class_lower.contains("search");
        is_input_like
            && element_labels(elem).any(|lbl| normalize_label(lbl).contains("app library"))
    })
}

fn ios_springboard_fingerprint(screen: &RawScreen) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(screen.elements.len().saturating_add(1));
    if let Some(page) = ios_page_indicator_value(screen) {
        parts.push(format!("page={}", normalize_label(&page)));
    }
    for elem in &screen.elements {
        if is_ios_page_indicator(elem) || !is_ios_icon_candidate_class(&elem.class) {
            continue;
        }
        let id = element_id_lower(elem).unwrap_or_default();
        let text = elem
            .text
            .as_deref()
            .map(normalize_label)
            .unwrap_or_default();
        let desc = elem
            .desc
            .as_deref()
            .map(normalize_label)
            .unwrap_or_default();
        if id.is_empty() && text.is_empty() && desc.is_empty() {
            continue;
        }
        parts.push(format!("{id}|{text}|{desc}"));
    }
    parts.sort();
    parts.join("\n")
}

fn ios_home_swipe_left_points(screen: &RawScreen) -> Option<(Point, Point)> {
    let size = screen.size.unwrap_or_else(|| {
        let mut max_w = 0u32;
        let mut max_h = 0u32;
        for elem in &screen.elements {
            if let Ok(right) = u32::try_from(elem.frame[0].saturating_add(elem.frame[2])) {
                max_w = max_w.max(right);
            }
            if let Ok(bottom) = u32::try_from(elem.frame[1].saturating_add(elem.frame[3])) {
                max_h = max_h.max(bottom);
            }
        }
        ScreenSize::new(max_w.max(390), max_h.max(844))
    });
    if size.width <= 1 || size.height == 0 {
        return None;
    }
    let max_x = i32::try_from(size.width - 1).ok()?;
    let start_x = i32::try_from((u64::from(size.width) * 85) / 100)
        .ok()?
        .clamp(1, max_x);
    let end_x = i32::try_from((u64::from(size.width) * 15) / 100)
        .ok()?
        .clamp(0, start_x.saturating_sub(1));
    let y = i32::try_from(size.height / 2).ok()?;
    Some((Point { x: start_x, y }, Point { x: end_x, y }))
}

fn ios_ambiguous_claude_icon_error(device: &str, count: usize) -> CliError {
    CliError::runtime(
        "ambiguous_claude_icon",
        format!(
            "found {count} candidate Claude icons on iOS Home screen on {device}; refusing to tap an ambiguous icon"
        ),
    )
    .with_hint(format!(
        "Remove Claude manually on screen, or re-run with the same device and transport flags (--device/--platform/--ios-host/--wda-url/--vphone-*) plus --direct to explicitly confirm direct uninstall of {CLAUDE_APP_ID} on {device}."
    ))
}

fn sweep_ios_springboard_forward<D: NoThanksIosOps>(
    driver: &mut D,
    device: &str,
    timing: FlowTiming,
    mut current: RawScreen,
    seen_fingerprints: &mut HashSet<String>,
) -> Result<Option<(RawScreen, MatchedIosClaudeIcon)>, CliError> {
    let mut current_fp = ios_springboard_fingerprint(&current);
    seen_fingerprints.insert(current_fp.clone());
    let mut had_page_indicator = ios_page_indicator_value(&current).is_some();

    if is_ios_app_library_screen(&current, false) {
        return Ok(None);
    }

    for _ in 0..MAX_IOS_HOME_SWIPES {
        let Some((start, end)) = ios_home_swipe_left_points(&current) else {
            break;
        };
        driver
            .swipe(start, end, IOS_HOME_SWIPE_DURATION_MS)
            .map_err(|err| {
                CliError::runtime(
                    "swipe_failed",
                    format!("failed to swipe iOS Home screen page on {device}: {err}"),
                )
            })?;
        sleep_if_nonzero(timing.settle_delay);

        let next = ios_snapshot(driver, device)?;
        if !is_springboard_app(next.app.as_deref()) {
            break;
        }
        // INVARIANT: detect App Library before scanning icons so we never act inside App Library.
        if is_ios_app_library_screen(&next, had_page_indicator) {
            break;
        }
        match find_ios_claude_icon(&next) {
            ClaudeIconMatch::Found(icon) => return Ok(Some((next, icon))),
            ClaudeIconMatch::Ambiguous(count) => {
                return Err(ios_ambiguous_claude_icon_error(device, count));
            }
            ClaudeIconMatch::None => {}
        }
        let next_fp = ios_springboard_fingerprint(&next);
        if next_fp == current_fp || seen_fingerprints.contains(&next_fp) {
            break;
        }
        had_page_indicator |= ios_page_indicator_value(&next).is_some();
        seen_fingerprints.insert(next_fp.clone());
        current_fp = next_fp;
        current = next;
    }

    Ok(None)
}

fn ios_snapshot<D: NoThanksIosOps>(driver: &mut D, device: &str) -> Result<RawScreen, CliError> {
    driver.snapshot().map_err(|err| {
        CliError::runtime(
            "snapshot_failed",
            format!("failed to read SpringBoard snapshot on {device}: {err}"),
        )
    })
}

fn press_ios_home_and_snapshot<D: NoThanksIosOps>(
    driver: &mut D,
    device: &str,
    timing: FlowTiming,
) -> Result<RawScreen, CliError> {
    driver.press_home().map_err(|err| {
        CliError::runtime(
            "home_failed",
            format!("failed to press Home on {device}: {err}"),
        )
    })?;
    sleep_if_nonzero(timing.settle_delay);
    ios_snapshot(driver, device)
}

fn ios_not_on_home_screen_error(device: &str, screen: &RawScreen) -> CliError {
    let fg = screen.app.as_deref().unwrap_or("unknown");
    CliError::runtime(
        "not_on_home_screen",
        format!(
            "expected iOS Home screen (SpringBoard) on {device}, but foreground app is \"{fg}\""
        ),
    )
    .with_hint(format!(
        "Navigate to the Home screen page showing Claude and retry, or pass --direct to explicitly confirm direct uninstall of {CLAUDE_APP_ID} on {device}."
    ))
}

fn capture_ios_springboard_claude_icon<D: NoThanksIosOps>(
    driver: &mut D,
    device: &str,
    timing: FlowTiming,
) -> Result<(RawScreen, MatchedIosClaudeIcon), CliError> {
    let initial = ios_snapshot(driver, device)?;

    let (home_screen, started_on_springboard) = if is_springboard_app(initial.app.as_deref()) {
        if !is_ios_app_library_screen(&initial, false) {
            match find_ios_claude_icon(&initial) {
                ClaudeIconMatch::Found(icon) => return Ok((initial, icon)),
                ClaudeIconMatch::Ambiguous(count) => {
                    return Err(ios_ambiguous_claude_icon_error(device, count));
                }
                ClaudeIconMatch::None => {}
            }
        }
        (initial, true)
    } else {
        let mut screen = press_ios_home_and_snapshot(driver, device, timing)?;
        if !is_springboard_app(screen.app.as_deref()) {
            screen = press_ios_home_and_snapshot(driver, device, timing)?;
        }
        if !is_springboard_app(screen.app.as_deref()) {
            return Err(ios_not_on_home_screen_error(device, &screen));
        }
        if !is_ios_app_library_screen(&screen, false) {
            match find_ios_claude_icon(&screen) {
                ClaudeIconMatch::Found(icon) => return Ok((screen, icon)),
                ClaudeIconMatch::Ambiguous(count) => {
                    return Err(ios_ambiguous_claude_icon_error(device, count));
                }
                ClaudeIconMatch::None => {}
            }
        }
        (screen, false)
    };

    let mut seen_fingerprints = HashSet::new();
    if let Some(found) =
        sweep_ios_springboard_forward(driver, device, timing, home_screen, &mut seen_fingerprints)?
    {
        return Ok(found);
    }

    if started_on_springboard {
        let page1 = press_ios_home_and_snapshot(driver, device, timing)?;
        if !is_springboard_app(page1.app.as_deref()) {
            return Err(ios_not_on_home_screen_error(device, &page1));
        }
        if !is_ios_app_library_screen(&page1, false) {
            match find_ios_claude_icon(&page1) {
                ClaudeIconMatch::Found(icon) => return Ok((page1, icon)),
                ClaudeIconMatch::Ambiguous(count) => {
                    return Err(ios_ambiguous_claude_icon_error(device, count));
                }
                ClaudeIconMatch::None => {}
            }
        }
        let page1_fp = ios_springboard_fingerprint(&page1);
        if !seen_fingerprints.contains(&page1_fp) {
            if let Some(found) = sweep_ios_springboard_forward(
                driver,
                device,
                timing,
                page1,
                &mut seen_fingerprints,
            )? {
                return Ok(found);
            }
        }
    }

    Err(CliError::runtime(
        "claude_icon_not_found",
        format!(
            "scanned iOS Home screen pages on {device}, but the Claude app icon was not found"
        ),
    )
    .with_hint(format!(
        "Swipe to the Home screen page showing Claude and retry, remove it on screen, or re-run with the same device and transport flags (--device/--platform/--ios-host/--wda-url/--vphone-*) plus --direct to explicitly confirm direct uninstall of {CLAUDE_APP_ID} on {device}."
    )))
}

fn confirm_ios_delete_alerts<D: NoThanksIosOps>(
    driver: &mut D,
    device: &str,
    timing: FlowTiming,
) -> Result<(), CliError> {
    for step in 0..2 {
        sleep_if_nonzero(timing.settle_delay);
        let alert_screen = driver.snapshot().map_err(|err| {
            CliError::runtime(
                "alert_snapshot_failed",
                format!("failed to read iOS delete confirmation alert on {device}: {err}"),
            )
        })?;

        let alert_ok = match ios_alert_mentions_claude(&alert_screen) {
            Ok(present) => present,
            Err(mismatch) => {
                return Err(CliError::runtime("alert_mismatch", mismatch).with_hint(format!(
                    "Refusing to tap or silently uninstall. Finish on screen or re-run with the same device and transport flags (--device/--platform/--ios-host/--wda-url/--vphone-*) plus --direct to explicitly confirm direct uninstall of {CLAUDE_APP_ID} on {device}."
                )));
            }
        };

        if !alert_ok {
            if step == 0 {
                return Err(CliError::runtime(
                    "confirmation_cancelled",
                    format!(
                        "expected iOS delete confirmation alert naming Claude on {device}, but none was shown (cancelled or dismissed)"
                    ),
                )
                .with_hint(format!(
                    "Finish removing Claude on screen, or re-run with the same device and transport flags (--device/--platform/--ios-host/--wda-url/--vphone-*) plus --direct to explicitly confirm direct uninstall of {CLAUDE_APP_ID} on {device}."
                )));
            }
            break;
        }

        let Some((btn_pt, kind)) = find_ios_alert_delete_button(&alert_screen) else {
            return Err(CliError::runtime(
                "delete_button_not_found",
                format!(
                    "confirmation alert for Claude appeared on {device}, but the Delete button could not be positively identified"
                ),
            )
            .with_hint(format!(
                "Finish confirming on screen, or re-run with the same device and transport flags (--device/--platform/--ios-host/--wda-url/--vphone-*) plus --direct to explicitly confirm direct uninstall of {CLAUDE_APP_ID} on {device}."
            )));
        };

        driver.tap(btn_pt).map_err(|err| {
            CliError::runtime(
                "tap_failed",
                format!("failed to tap Delete confirmation on {device}: {err}"),
            )
        })?;

        if kind == IosAlertActionKind::FinalDelete {
            break;
        }
    }
    Ok(())
}

/// Runs the iOS `phone no-thanks` workflow against an abstract [`NoThanksIosOps`].
pub(crate) fn run_ios_no_thanks<D: NoThanksIosOps>(
    driver: &mut D,
    direct: bool,
    timing: FlowTiming,
) -> Result<CommandOutput, CliError> {
    let device = driver.device_id().to_string();
    let presence_method = driver.presence_method();
    let installed = driver.is_claude_installed().map_err(|err| {
        CliError::runtime(
            "presence_check_failed",
            format!("failed to check whether {CLAUDE_APP_ID} is installed on {device}: {err}"),
        )
    })?;
    if installed == Some(false) {
        return Ok(not_installed_output(&device, presence_method));
    }

    if direct {
        if installed.is_none() {
            return Err(CliError::runtime(
                "presence_unverified",
                format!(
                    "cannot verify whether {CLAUDE_APP_ID} is installed on {device} via this transport"
                ),
            ));
        }
        driver.direct_uninstall_claude().map_err(|err| {
            CliError::runtime(
                "uninstall_failed",
                format!("direct uninstall of {CLAUDE_APP_ID} failed on {device}: {err}"),
            )
        })?;
        return verify_ios_removed(driver, &device, driver.direct_method(), timing);
    }

    // INVARIANT: default mode runs on-screen SpringBoard hold only and never silently falls back to direct uninstall.
    let identity_policy = driver
        .verify_unique_claude_display_identity()
        .map_err(|err| {
            CliError::runtime("ambiguous_claude_identity", err).with_hint(format!(
                "Remove Claude manually on screen, or re-run with the same device and transport flags (--device/--platform/--ios-host/--wda-url/--vphone-*) plus --direct to explicitly confirm direct uninstall of {CLAUDE_APP_ID} on {device}."
            ))
        })?;

    let (_home_screen, matched_icon) =
        capture_ios_springboard_claude_icon(driver, &device, timing)?;

    if identity_policy == IosClaudeIdentityPolicy::RequireExactIconBundleId
        && !matched_icon.exact_bundle_id
    {
        return Err(CliError::runtime(
            "ambiguous_claude_identity",
            format!(
                "cannot prove unique Claude display identity across installed apps on {device} and the matched Claude icon lacks exact bundle identifier {CLAUDE_APP_ID}; refusing visible uninstall"
            ),
        )
        .with_hint(format!(
            "Remove Claude manually on screen, or re-run with the same device and transport flags (--device/--platform/--ios-host/--wda-url/--vphone-*) plus --direct to explicitly confirm direct uninstall of {CLAUDE_APP_ID} on {device}."
        )));
    }

    driver
        .long_press(matched_icon.point, IOS_HOLD_DURATION_MS)
        .map_err(|err| {
            CliError::runtime(
                "long_press_failed",
                format!("failed to hold the Claude app icon on {device}: {err}"),
            )
        })?;
    sleep_if_nonzero(timing.settle_delay);

    let menu_screen = driver.snapshot().map_err(|err| {
        CliError::runtime(
            "menu_snapshot_failed",
            format!("failed to read SpringBoard context menu on {device}: {err}"),
        )
    })?;
    let Some(remove_pt) = find_ios_remove_app_action(&menu_screen) else {
        return Err(CliError::runtime(
            "remove_action_not_found",
            format!(
                "held the Claude app icon on {device}, but could not positively identify the Remove App / Delete App menu action"
            ),
        )
        .with_hint(format!(
            "Finish removing Claude on screen, or re-run with the same device and transport flags (--device/--platform/--ios-host/--wda-url/--vphone-*) plus --direct to explicitly confirm direct uninstall of {CLAUDE_APP_ID} on {device}."
        )));
    };

    driver.tap(remove_pt).map_err(|err| {
        CliError::runtime(
            "tap_failed",
            format!("failed to tap Remove App on {device}: {err}"),
        )
    })?;

    confirm_ios_delete_alerts(driver, &device, timing)?;
    verify_ios_removed(driver, &device, "ios_springboard_ui", timing)
}

fn verify_ios_removed<D: NoThanksIosOps>(
    driver: &mut D,
    device: &str,
    method: &str,
    timing: FlowTiming,
) -> Result<CommandOutput, CliError> {
    let attempts = timing.verify_attempts.max(1);
    let mut saw_inconclusive = false;
    let mut last_err: Option<String> = None;

    for attempt in 0..attempts {
        if attempt > 0 {
            sleep_if_nonzero(timing.verify_poll_delay);
        }
        match driver.is_claude_installed() {
            Ok(Some(false)) => return Ok(uninstalled_output(device, method)),
            Ok(Some(true)) => {
                saw_inconclusive = false;
                last_err = None;
            }
            Ok(None) => {
                saw_inconclusive = true;
                break;
            }
            Err(err) => {
                last_err = Some(err);
            }
        }
    }

    if let Some(err) = last_err {
        return Err(CliError::runtime(
            "uninstall_unverified",
            format!("could not verify whether {CLAUDE_APP_ID} was removed from {device}: {err}"),
        ));
    }
    if saw_inconclusive {
        return Err(CliError::runtime(
            "uninstall_unverified",
            format!(
                "cannot authoritatively verify whether {CLAUDE_APP_ID} was removed from {device} on this WDA server; refusing to claim success"
            ),
        ));
    }
    Err(CliError::runtime(
        "still_installed",
        format!(
            "Claude ({CLAUDE_APP_ID}) is still installed on {device} after uninstall attempt (cancelled or incomplete)"
        ),
    )
    .with_hint(format!(
        "Finish removing Claude on screen, or pass --direct to explicitly confirm direct uninstall of {CLAUDE_APP_ID} on {device}."
    )))
}

struct LiveAndroidNoThanks {
    device_id: String,
    backend: LocalAdbBackend,
}

impl NoThanksAndroidOps for LiveAndroidNoThanks {
    fn device_id(&self) -> &str {
        &self.device_id
    }

    fn is_claude_installed(&mut self) -> Result<bool, String> {
        self.backend.is_package_installed(CLAUDE_APP_ID)
    }

    fn open_claude_app_info(&mut self) -> Result<(), String> {
        self.backend.open_app_info(CLAUDE_APP_ID)
    }

    fn snapshot(&mut self) -> Result<RawScreen, String> {
        use lusor_drivers::interact::InteractBackend;
        self.backend.read_screen()
    }

    fn tap(&mut self, point: Point) -> Result<(), String> {
        use lusor_drivers::interact::InteractBackend;
        self.backend.tap(point)
    }

    fn direct_uninstall_claude(&mut self) -> Result<(), String> {
        self.backend.uninstall_package(CLAUDE_APP_ID)
    }
}

struct LiveIosNativeNoThanks {
    device_id: String,
    driver: NativeIosDriver,
}

impl NoThanksIosOps for LiveIosNativeNoThanks {
    fn device_id(&self) -> &str {
        &self.device_id
    }

    fn presence_method(&self) -> &'static str {
        "ios_installation_proxy"
    }

    fn direct_method(&self) -> &'static str {
        "ios_installation_proxy"
    }

    fn is_claude_installed(&mut self) -> Result<Option<bool>, String> {
        self.driver
            .is_app_installed(Some(&self.device_id), CLAUDE_APP_ID)
            .map(Some)
    }

    fn verify_unique_claude_display_identity(&mut self) -> Result<IosClaudeIdentityPolicy, String> {
        let apps = self.driver.list_installed_apps(Some(&self.device_id))?;
        let identities: Vec<InstalledAppIdentity> = apps
            .into_iter()
            .map(|app| InstalledAppIdentity {
                bundle_id: app.bundle_id,
                display_names: app.display_names,
                display_names_known: true,
            })
            .collect();
        check_unique_claude_installed_apps(&identities)
    }

    fn press_home(&mut self) -> Result<(), String> {
        self.driver.press_key(Some(&self.device_id), "home")
    }

    fn snapshot(&mut self) -> Result<RawScreen, String> {
        self.driver.snapshot(Some(&self.device_id))
    }

    fn swipe(&mut self, start: Point, end: Point, duration_ms: u32) -> Result<(), String> {
        self.driver
            .swipe(Some(&self.device_id), start, end, duration_ms)
    }

    fn long_press(&mut self, point: Point, duration_ms: u32) -> Result<(), String> {
        self.driver
            .long_press(Some(&self.device_id), point, duration_ms)
    }

    fn tap(&mut self, point: Point) -> Result<(), String> {
        self.driver.tap(Some(&self.device_id), point)
    }

    fn direct_uninstall_claude(&mut self) -> Result<(), String> {
        self.driver
            .uninstall_app(Some(&self.device_id), CLAUDE_APP_ID)
    }
}

struct LiveIosWdaNoThanks {
    device_id: String,
    simulator_udid: Option<String>,
    adapter: WdaIosAdapter,
    client: WdaClient,
}

impl LiveIosWdaNoThanks {
    fn new(device_id: String, adapter: WdaIosAdapter) -> Result<Self, CliError> {
        let client = WdaClient::new(adapter.url())
            .map_err(|err| CliError::runtime("wda_error", err.to_string()))?;
        let simulator_udid = resolve_booted_simulator_udid(&device_id, &client);
        Ok(Self {
            device_id,
            simulator_udid,
            adapter,
            client,
        })
    }
}

fn resolve_booted_simulator_udid(device_id: &str, client: &WdaClient) -> Option<String> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let booted = list_booted_simulators();
    if booted.is_empty() {
        return None;
    }
    if let Some(sim) = booted
        .iter()
        .find(|s| s.udid.eq_ignore_ascii_case(device_id))
    {
        return Some(sim.udid.clone());
    }
    if let Ok(status) = client.status() {
        if let Some(udid) = status.udid.as_deref() {
            if let Some(sim) = booted.iter().find(|s| s.udid.eq_ignore_ascii_case(udid)) {
                return Some(sim.udid.clone());
            }
        }
    }
    None
}

fn simctl_is_app_installed(udid: &str, bundle_id: &str) -> Result<bool, String> {
    let out = Command::new("xcrun")
        .args(["simctl", "get_app_container", udid, bundle_id])
        .output()
        .map_err(|err| format!("failed to run xcrun simctl: {err}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.success() && !stdout.trim().is_empty() {
        return Ok(true);
    }
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("no such file or directory")
        || lower.contains("not installed")
        || lower.contains("unable to lookup")
    {
        return Ok(false);
    }
    Err(format!(
        "xcrun simctl get_app_container failed: {}",
        stderr.trim()
    ))
}

fn parse_simctl_listapps_bytes(bytes: &[u8]) -> Result<Vec<InstalledAppIdentity>, String> {
    if let Ok(plist::Value::Dictionary(dict)) = plist::from_bytes::<plist::Value>(bytes) {
        let mut apps = Vec::with_capacity(dict.len());
        for (bundle_id, entry) in dict {
            let mut display_names = Vec::new();
            if let Some(app_dict) = entry.as_dictionary() {
                for key in ["CFBundleDisplayName", "CFBundleName"] {
                    if let Some(name) = app_dict.get(key).and_then(plist::Value::as_string) {
                        let trimmed = name.trim();
                        if !trimmed.is_empty() && !display_names.iter().any(|n| n == trimmed) {
                            display_names.push(trimmed.to_string());
                        }
                    }
                }
            }
            let display_names_known = entry.as_dictionary().is_some();
            apps.push(InstalledAppIdentity {
                bundle_id,
                display_names,
                display_names_known,
            });
        }
        return Ok(apps);
    }

    if let Ok(serde_json::Value::Object(map)) = serde_json::from_slice::<serde_json::Value>(bytes) {
        let mut apps = Vec::with_capacity(map.len());
        for (bundle_id, entry) in map {
            let mut display_names = Vec::new();
            if let Some(app_obj) = entry.as_object() {
                for key in ["CFBundleDisplayName", "CFBundleName"] {
                    if let Some(name) = app_obj.get(key).and_then(serde_json::Value::as_str) {
                        let trimmed = name.trim();
                        if !trimmed.is_empty() && !display_names.iter().any(|n| n == trimmed) {
                            display_names.push(trimmed.to_string());
                        }
                    }
                }
            }
            let display_names_known = entry.as_object().is_some();
            apps.push(InstalledAppIdentity {
                bundle_id,
                display_names,
                display_names_known,
            });
        }
        return Ok(apps);
    }

    Err("failed to parse xcrun simctl listapps output as plist or JSON dictionary".to_string())
}

fn simctl_list_installed_apps(udid: &str) -> Result<Vec<InstalledAppIdentity>, String> {
    let list_out = Command::new("xcrun")
        .args(["simctl", "listapps", udid])
        .output()
        .map_err(|err| format!("failed to run xcrun simctl listapps: {err}"))?;
    if !list_out.status.success() {
        let stderr = String::from_utf8_lossy(&list_out.stderr);
        return Err(format!("xcrun simctl listapps failed: {}", stderr.trim()));
    }

    let mut plutil = Command::new("plutil")
        .args(["-convert", "xml1", "-o", "-", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed to run plutil on simctl listapps output: {err}"))?;

    let mut stdin = plutil
        .stdin
        .take()
        .ok_or_else(|| "failed to open stdin pipe for plutil".to_string())?;
    let raw_plist = list_out.stdout;
    let writer = thread::spawn(move || stdin.write_all(&raw_plist));

    let converted = plutil
        .wait_with_output()
        .map_err(|err| format!("failed waiting for plutil: {err}"))?;
    let write_res = writer
        .join()
        .map_err(|_| "plutil stdin writer thread panicked".to_string())?;
    if !converted.status.success() {
        let stderr = String::from_utf8_lossy(&converted.stderr);
        return Err(format!(
            "plutil failed converting simctl listapps output: {}",
            stderr.trim()
        ));
    }
    if let Err(err) = write_res {
        return Err(format!("failed writing simctl listapps to plutil: {err}"));
    }

    parse_simctl_listapps_bytes(&converted.stdout)
}

fn simctl_uninstall_app(udid: &str, bundle_id: &str) -> Result<(), String> {
    let out = Command::new("xcrun")
        .args(["simctl", "uninstall", udid, bundle_id])
        .output()
        .map_err(|err| format!("failed to run xcrun simctl uninstall: {err}"))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    Err(format!("xcrun simctl uninstall failed: {}", stderr.trim()))
}

impl NoThanksIosOps for LiveIosWdaNoThanks {
    fn device_id(&self) -> &str {
        &self.device_id
    }

    fn presence_method(&self) -> &'static str {
        if self.simulator_udid.is_some() {
            "simctl"
        } else {
            "wda_app_state"
        }
    }

    fn direct_method(&self) -> &'static str {
        if self.simulator_udid.is_some() {
            "simctl_direct"
        } else {
            "wda_direct"
        }
    }

    fn is_claude_installed(&mut self) -> Result<Option<bool>, String> {
        if let Some(udid) = self.simulator_udid.as_deref() {
            return simctl_is_app_installed(udid, CLAUDE_APP_ID).map(Some);
        }
        match self.client.app_state(CLAUDE_APP_ID) {
            Ok(state) => Ok(Some(state > 0)),
            Err(WdaError::HttpStatus {
                status: 403 | 404 | 405 | 501,
                ..
            }) => Ok(None),
            Err(err) => Err(err.to_string()),
        }
    }

    fn verify_unique_claude_display_identity(&mut self) -> Result<IosClaudeIdentityPolicy, String> {
        if let Some(udid) = self.simulator_udid.as_deref() {
            let apps = simctl_list_installed_apps(udid)?;
            return check_unique_claude_installed_apps(&apps);
        }
        Ok(IosClaudeIdentityPolicy::RequireExactIconBundleId)
    }

    fn press_home(&mut self) -> Result<(), String> {
        self.adapter.press_key(Some(&self.device_id), "home")
    }

    fn snapshot(&mut self) -> Result<RawScreen, String> {
        let state = self.client.state().map_err(|e| e.to_string())?;
        let elements = parse_wda_a11y_tree(&state.a11y_tree);
        Ok(RawScreen {
            size: state.screen_bounds,
            app: state.app,
            elements,
            formatted: Some(state.a11y_tree),
        })
    }

    fn swipe(&mut self, start: Point, end: Point, duration_ms: u32) -> Result<(), String> {
        self.client
            .swipe(start.x, start.y, end.x, end.y, duration_ms)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn long_press(&mut self, point: Point, duration_ms: u32) -> Result<(), String> {
        self.client
            .long_press(point.x, point.y, duration_ms)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn tap(&mut self, point: Point) -> Result<(), String> {
        self.client
            .tap(point.x, point.y)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn direct_uninstall_claude(&mut self) -> Result<(), String> {
        if let Some(udid) = self.simulator_udid.as_deref() {
            return simctl_uninstall_app(udid, CLAUDE_APP_ID);
        }
        self.client
            .remove_app(CLAUDE_APP_ID)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

struct LiveIosVphoneNoThanks {
    device_id: String,
    backend: VphoneBackend,
}

impl NoThanksIosOps for LiveIosVphoneNoThanks {
    fn device_id(&self) -> &str {
        &self.device_id
    }

    fn presence_method(&self) -> &'static str {
        "vphone_apps_list"
    }

    fn direct_method(&self) -> &'static str {
        "vphone_direct"
    }

    fn is_claude_installed(&mut self) -> Result<Option<bool>, String> {
        self.backend.is_app_installed(CLAUDE_APP_ID).map(Some)
    }

    fn verify_unique_claude_display_identity(&mut self) -> Result<IosClaudeIdentityPolicy, String> {
        let apps = self.backend.list_installed_apps()?;
        let identities: Vec<InstalledAppIdentity> = apps
            .into_iter()
            .map(|app| InstalledAppIdentity {
                bundle_id: app.bundle_id,
                display_names: app.display_names,
                display_names_known: app.display_names_known,
            })
            .collect();
        check_unique_claude_installed_apps(&identities)
    }

    fn press_home(&mut self) -> Result<(), String> {
        use lusor_drivers::interact::InteractBackend;
        self.backend.home()
    }

    fn snapshot(&mut self) -> Result<RawScreen, String> {
        use lusor_drivers::interact::InteractBackend;
        self.backend.read_screen()
    }

    fn swipe(&mut self, start: Point, end: Point, duration_ms: u32) -> Result<(), String> {
        use lusor_drivers::interact::InteractBackend;
        self.backend.swipe(start, end, duration_ms)
    }

    fn long_press(&mut self, point: Point, duration_ms: u32) -> Result<(), String> {
        let secs = f64::from(duration_ms) / 1000.0;
        self.backend.long_press(point, secs)
    }

    fn tap(&mut self, point: Point) -> Result<(), String> {
        use lusor_drivers::interact::InteractBackend;
        self.backend.tap(point)
    }

    fn direct_uninstall_claude(&mut self) -> Result<(), String> {
        self.backend.uninstall_app(CLAUDE_APP_ID)
    }
}

/// Executes `phone no-thanks` against the resolved connected iPhone or Android device.
///
/// # Errors
///
/// Returns [`CliError`] on unsupported flags (`--cloud`, macOS desktop), device resolution
/// failures, safety stop conditions, or unverified uninstalls.
pub fn run_no_thanks(global: &GlobalOptions, direct: bool) -> Result<CommandOutput, CliError> {
    if global.cloud {
        return Err(CliError::bad_request(
            "unsupported_option",
            "no-thanks targets a connected local iPhone or Android phone and cannot be combined with --cloud",
        ));
    }
    if global.platform == Some(TargetPlatform::MacOs) {
        return Err(CliError::bad_request(
            "unsupported_platform",
            "no-thanks targets a connected iPhone or Android phone, not macOS desktop",
        ));
    }

    let prechecked_key = precheck_explicit_device_lease(global)?;
    let target = resolve_local_target_for_no_thanks(global)?;
    let platform = match &target {
        ResolvedLocalTarget::Android { .. } => TargetPlatform::Android,
        ResolvedLocalTarget::IosNative { .. }
        | ResolvedLocalTarget::IosWda { .. }
        | ResolvedLocalTarget::IosVphone { .. }
        | ResolvedLocalTarget::IosX86sim { .. } => TargetPlatform::Ios,
        ResolvedLocalTarget::MacOs { .. } => {
            return Err(CliError::bad_request(
                "unsupported_platform",
                "no-thanks targets a connected iPhone or Android phone, not macOS desktop",
            ));
        }
    };

    let device_id = match &target {
        ResolvedLocalTarget::Android { serial, .. } => serial.clone(),
        ResolvedLocalTarget::IosNative { device_id, .. }
        | ResolvedLocalTarget::IosWda { device_id, .. }
        | ResolvedLocalTarget::IosVphone { device_id, .. }
        | ResolvedLocalTarget::IosX86sim { device_id, .. } => device_id.clone(),
        ResolvedLocalTarget::MacOs { .. } => unreachable!(),
    };

    let resolved_key = canonical_device_key(&device_id);
    if prechecked_key.as_deref() != Some(resolved_key.as_str()) {
        enforce_default_device_lease(&device_id, global)?;
    }
    let session_key = global
        .session
        .clone()
        .unwrap_or_else(|| default_session_key(false, platform, &device_id));
    let sessions_dir = default_sessions_dir();
    let _lock = SessionLockGuard::acquire(&sessions_dir, &session_key)?;
    // INVARIANT: recheck lease after acquiring the session lock so waiters cannot act after transfer.
    enforce_default_device_lease(&device_id, global)?;

    let timing = FlowTiming::default();
    match target {
        ResolvedLocalTarget::Android { serial, direct_adb } => {
            let mut ops = LiveAndroidNoThanks {
                device_id: serial.clone(),
                backend: LocalAdbBackend::new_with_mode(serial, direct_adb),
            };
            run_android_no_thanks(&mut ops, direct, timing)
        }
        ResolvedLocalTarget::IosNative {
            device_id, driver, ..
        } => {
            let mut ops = LiveIosNativeNoThanks { device_id, driver };
            run_ios_no_thanks(&mut ops, direct, timing)
        }
        ResolvedLocalTarget::IosWda { device_id, adapter } => {
            let mut ops = LiveIosWdaNoThanks::new(device_id, adapter)?;
            run_ios_no_thanks(&mut ops, direct, timing)
        }
        ResolvedLocalTarget::IosVphone { device_id, backend } => {
            let mut ops = LiveIosVphoneNoThanks { device_id, backend };
            run_ios_no_thanks(&mut ops, direct, timing)
        }
        ResolvedLocalTarget::IosX86sim { device_id, .. } => Err(CliError::runtime(
            "unsupported_transport",
            format!(
                "no-thanks is not supported on x86sim device {device_id}; target a real iPhone, Android phone, iOS Simulator, or local vphone"
            ),
        )),
        ResolvedLocalTarget::MacOs { .. } => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    fn zero_timing() -> FlowTiming {
        FlowTiming {
            settle_delay: Duration::ZERO,
            verify_poll_delay: Duration::ZERO,
            verify_attempts: 2,
            snapshot_retries: 2,
        }
    }

    fn elem(
        id: Option<&str>,
        text: Option<&str>,
        desc: Option<&str>,
        class: &str,
        frame: [i32; 4],
    ) -> InteractElement {
        InteractElement {
            r#ref: None,
            frame,
            text: text.map(ToString::to_string),
            desc: desc.map(ToString::to_string),
            id: id.map(ToString::to_string),
            class: class.to_string(),
            value: None,
            range: None,
            checked: None,
            selected: None,
            disabled: None,
            focused: None,
            clickable: false,
        }
    }

    struct MockAndroid {
        device: String,
        installed_checks: VecDeque<Result<bool, String>>,
        snapshots: VecDeque<Result<RawScreen, String>>,
        opened_app_info: bool,
        taps: Vec<Point>,
        direct_uninstall_calls: usize,
        direct_uninstall_result: Result<(), String>,
    }

    impl MockAndroid {
        fn new(installed: Vec<Result<bool, String>>, snapshots: Vec<RawScreen>) -> Self {
            Self {
                device: "emulator-5554".to_string(),
                installed_checks: installed.into(),
                snapshots: snapshots.into_iter().map(Ok).collect(),
                opened_app_info: false,
                taps: Vec::new(),
                direct_uninstall_calls: 0,
                direct_uninstall_result: Ok(()),
            }
        }
    }

    impl NoThanksAndroidOps for MockAndroid {
        fn device_id(&self) -> &str {
            &self.device
        }

        fn is_claude_installed(&mut self) -> Result<bool, String> {
            self.installed_checks.pop_front().unwrap_or(Ok(false))
        }

        fn open_claude_app_info(&mut self) -> Result<(), String> {
            self.opened_app_info = true;
            Ok(())
        }

        fn snapshot(&mut self) -> Result<RawScreen, String> {
            self.snapshots
                .pop_front()
                .unwrap_or_else(|| Err("no more mock snapshots".to_string()))
        }

        fn tap(&mut self, point: Point) -> Result<(), String> {
            self.taps.push(point);
            Ok(())
        }

        fn direct_uninstall_claude(&mut self) -> Result<(), String> {
            self.direct_uninstall_calls += 1;
            self.direct_uninstall_result.clone()
        }
    }

    struct MockIos {
        device: String,
        installed_checks: VecDeque<Result<Option<bool>, String>>,
        installed_apps: Option<Vec<InstalledAppIdentity>>,
        unique_identity_result: Result<IosClaudeIdentityPolicy, String>,
        snapshots: VecDeque<Result<RawScreen, String>>,
        home_presses: usize,
        swipes: Vec<(Point, Point, u32)>,
        long_presses: Vec<(Point, u32)>,
        taps: Vec<Point>,
        direct_uninstall_calls: usize,
        direct_uninstall_result: Result<(), String>,
    }

    impl MockIos {
        fn new(installed: Vec<Result<Option<bool>, String>>, snapshots: Vec<RawScreen>) -> Self {
            Self {
                device: "00008140-0011223344556677".to_string(),
                installed_checks: installed.into(),
                installed_apps: None,
                unique_identity_result: Ok(IosClaudeIdentityPolicy::AllowLabelOnly),
                snapshots: snapshots.into_iter().map(Ok).collect(),
                home_presses: 0,
                swipes: Vec::new(),
                long_presses: Vec::new(),
                taps: Vec::new(),
                direct_uninstall_calls: 0,
                direct_uninstall_result: Ok(()),
            }
        }
    }

    impl NoThanksIosOps for MockIos {
        fn device_id(&self) -> &str {
            &self.device
        }

        fn presence_method(&self) -> &'static str {
            "ios_installation_proxy"
        }

        fn direct_method(&self) -> &'static str {
            "ios_installation_proxy"
        }

        fn is_claude_installed(&mut self) -> Result<Option<bool>, String> {
            self.installed_checks.pop_front().unwrap_or(Ok(Some(false)))
        }

        fn verify_unique_claude_display_identity(
            &mut self,
        ) -> Result<IosClaudeIdentityPolicy, String> {
            if let Some(apps) = self.installed_apps.as_deref() {
                return check_unique_claude_installed_apps(apps);
            }
            self.unique_identity_result.clone()
        }

        fn press_home(&mut self) -> Result<(), String> {
            self.home_presses += 1;
            Ok(())
        }

        fn snapshot(&mut self) -> Result<RawScreen, String> {
            self.snapshots
                .pop_front()
                .unwrap_or_else(|| Err("no more mock snapshots".to_string()))
        }

        fn swipe(&mut self, start: Point, end: Point, duration_ms: u32) -> Result<(), String> {
            self.swipes.push((start, end, duration_ms));
            Ok(())
        }

        fn long_press(&mut self, point: Point, duration_ms: u32) -> Result<(), String> {
            self.long_presses.push((point, duration_ms));
            Ok(())
        }

        fn tap(&mut self, point: Point) -> Result<(), String> {
            self.taps.push(point);
            Ok(())
        }

        fn direct_uninstall_claude(&mut self) -> Result<(), String> {
            self.direct_uninstall_calls += 1;
            self.direct_uninstall_result.clone()
        }
    }

    #[test]
    fn android_not_installed_exits_cleanly_with_locked_stdout_and_json() {
        let mut mock = MockAndroid::new(vec![Ok(false)], vec![]);
        let out = run_android_no_thanks(&mut mock, false, zero_timing()).expect("should succeed");
        assert_eq!(out.text, NOT_INSTALLED_STDOUT);
        let env = out.to_json_envelope();
        assert_eq!(env["ok"], true);
        assert_eq!(env["action"], "no_thanks");
        assert_eq!(env["bundleId"], CLAUDE_APP_ID);
        assert_eq!(env["status"], "not_installed");
        assert_eq!(env["verified"], true);
        assert_eq!(env["device"], "emulator-5554");
        assert!(!mock.opened_app_info);
        assert_eq!(mock.direct_uninstall_calls, 0);
    }

    #[test]
    fn android_primary_settings_flow_works_on_non_english_phone_and_verifies_gone() {
        let app_info = RawScreen {
            size: Some(ScreenSize::new(1080, 2400)),
            app: Some("com.android.settings".to_string()),
            elements: vec![
                elem(
                    Some("com.android.settings:id/entity_header_title"),
                    Some("Claude"),
                    None,
                    "android.widget.TextView",
                    [100, 200, 400, 80],
                ),
                elem(
                    Some("com.android.settings:id/button1"),
                    Some("열기"),
                    None,
                    "android.widget.Button",
                    [60, 400, 280, 120],
                ),
                elem(
                    Some("com.android.settings:id/button2"),
                    Some("제거"),
                    None,
                    "android.widget.Button",
                    [400, 400, 280, 120],
                ),
            ],
            formatted: None,
        };
        let confirm_dialog = RawScreen {
            size: Some(ScreenSize::new(1080, 2400)),
            app: Some("com.google.android.packageinstaller".to_string()),
            elements: vec![
                elem(
                    Some("android:id/alertTitle"),
                    Some("Claude"),
                    None,
                    "android.widget.TextView",
                    [120, 900, 800, 80],
                ),
                elem(
                    Some("android:id/message"),
                    Some("이 앱을 제거하시겠습니까?"),
                    None,
                    "android.widget.TextView",
                    [120, 1000, 800, 120],
                ),
                elem(
                    Some("android:id/button2"),
                    Some("취소"),
                    None,
                    "android.widget.Button",
                    [500, 1200, 200, 100],
                ),
                elem(
                    Some("android:id/button1"),
                    Some("확인"),
                    None,
                    "android.widget.Button",
                    [740, 1200, 200, 100],
                ),
            ],
            formatted: None,
        };

        let mut mock = MockAndroid::new(vec![Ok(true), Ok(false)], vec![app_info, confirm_dialog]);
        let out = run_android_no_thanks(&mut mock, false, zero_timing()).expect("should succeed");
        assert_eq!(out.text, UNINSTALLED_STDOUT);
        let env = out.to_json_envelope();
        assert_eq!(env["ok"], true);
        assert_eq!(env["action"], "no_thanks");
        assert_eq!(env["bundleId"], CLAUDE_APP_ID);
        assert_eq!(env["status"], "uninstalled");
        assert_eq!(env["verified"], true);
        assert_eq!(env["method"], "android_settings_ui");
        assert!(mock.opened_app_info);
        assert_eq!(mock.direct_uninstall_calls, 0);
        assert_eq!(
            mock.taps,
            vec![Point { x: 540, y: 460 }, Point { x: 840, y: 1250 }]
        );
    }

    #[test]
    fn android_refuses_bare_button2_without_positive_uninstall_id_or_label() {
        let app_info = RawScreen {
            size: Some(ScreenSize::new(1080, 2400)),
            app: Some("com.android.settings".to_string()),
            elements: vec![
                elem(
                    Some("com.android.settings:id/entity_header_title"),
                    Some("Claude"),
                    None,
                    "android.widget.TextView",
                    [100, 200, 400, 80],
                ),
                elem(
                    Some("com.android.settings:id/button2"),
                    Some("Force stop"),
                    None,
                    "android.widget.Button",
                    [400, 400, 280, 120],
                ),
            ],
            formatted: None,
        };

        let mut mock = MockAndroid::new(vec![Ok(true)], vec![app_info.clone(), app_info]);
        let err = run_android_no_thanks(&mut mock, false, zero_timing()).expect_err("must stop");
        assert_eq!(err.code, "uninstall_control_not_found");
        assert!(mock.taps.is_empty());
        assert_eq!(mock.direct_uninstall_calls, 0);
    }

    #[test]
    fn android_hard_stops_on_mismatched_app_and_never_silently_uninstalls() {
        let wrong_app_info = RawScreen {
            size: Some(ScreenSize::new(1080, 2400)),
            app: Some("com.android.settings".to_string()),
            elements: vec![
                elem(
                    Some("com.android.settings:id/entity_header_title"),
                    Some("Messages"),
                    None,
                    "android.widget.TextView",
                    [100, 200, 400, 80],
                ),
                elem(
                    Some("com.android.settings:id/uninstall_button"),
                    Some("Uninstall"),
                    None,
                    "android.widget.Button",
                    [400, 400, 280, 120],
                ),
            ],
            formatted: None,
        };

        let mut mock = MockAndroid::new(vec![Ok(true)], vec![wrong_app_info]);
        let err = run_android_no_thanks(&mut mock, false, zero_timing()).expect_err("must stop");
        assert_eq!(err.code, "app_mismatch");
        assert!(mock.taps.is_empty());
        assert_eq!(mock.direct_uninstall_calls, 0);
    }

    #[test]
    fn android_hard_stops_when_dialog_does_not_name_claude() {
        let app_info = RawScreen {
            size: Some(ScreenSize::new(1080, 2400)),
            app: Some("com.android.settings".to_string()),
            elements: vec![
                elem(
                    Some("com.android.settings:id/entity_header_title"),
                    Some("Claude"),
                    None,
                    "android.widget.TextView",
                    [100, 200, 400, 80],
                ),
                elem(
                    Some("com.vendor.settings:id/uninstall_btn"),
                    Some("X"),
                    None,
                    "android.widget.Button",
                    [400, 400, 280, 120],
                ),
            ],
            formatted: None,
        };
        let wrong_dialog = RawScreen {
            size: Some(ScreenSize::new(1080, 2400)),
            app: Some("com.google.android.packageinstaller".to_string()),
            elements: vec![
                elem(
                    Some("android:id/alertTitle"),
                    Some("Slack"),
                    None,
                    "android.widget.TextView",
                    [120, 900, 800, 80],
                ),
                elem(
                    Some("android:id/button1"),
                    Some("OK"),
                    None,
                    "android.widget.Button",
                    [740, 1200, 200, 100],
                ),
            ],
            formatted: None,
        };

        let mut mock = MockAndroid::new(vec![Ok(true)], vec![app_info, wrong_dialog]);
        let err = run_android_no_thanks(&mut mock, false, zero_timing()).expect_err("must stop");
        assert_eq!(err.code, "dialog_verification_failed");
        assert_eq!(mock.taps.len(), 1);
        assert_eq!(mock.direct_uninstall_calls, 0);
    }

    #[test]
    fn android_hard_stops_when_still_installed_after_ui_prompt() {
        let app_info = RawScreen {
            size: Some(ScreenSize::new(1080, 2400)),
            app: Some("com.android.settings".to_string()),
            elements: vec![
                elem(
                    Some("com.android.settings:id/entity_header_title"),
                    Some("Claude"),
                    None,
                    "android.widget.TextView",
                    [100, 200, 400, 80],
                ),
                elem(
                    Some("com.android.settings:id/uninstall"),
                    Some("Uninstall"),
                    None,
                    "android.widget.Button",
                    [400, 400, 280, 120],
                ),
            ],
            formatted: None,
        };
        let confirm_dialog = RawScreen {
            size: Some(ScreenSize::new(1080, 2400)),
            app: Some("com.google.android.packageinstaller".to_string()),
            elements: vec![
                elem(
                    Some("android:id/alertTitle"),
                    Some("Claude"),
                    None,
                    "android.widget.TextView",
                    [120, 900, 800, 80],
                ),
                elem(
                    Some("android:id/button1"),
                    Some("OK"),
                    None,
                    "android.widget.Button",
                    [740, 1200, 200, 100],
                ),
            ],
            formatted: None,
        };

        let mut mock = MockAndroid::new(
            vec![Ok(true), Ok(true), Ok(true)],
            vec![app_info, confirm_dialog],
        );
        let err = run_android_no_thanks(&mut mock, false, zero_timing()).expect_err("must fail");
        assert_eq!(err.code, "still_installed");
        assert_eq!(mock.direct_uninstall_calls, 0);
    }

    #[test]
    fn android_direct_opt_in_uninstalls_and_verifies_gone() {
        let mut mock = MockAndroid::new(vec![Ok(true), Ok(false)], vec![]);
        let out = run_android_no_thanks(&mut mock, true, zero_timing()).expect("should succeed");
        assert_eq!(out.text, UNINSTALLED_STDOUT);
        assert_eq!(out.to_json_envelope()["method"], "adb_direct");
        assert_eq!(mock.direct_uninstall_calls, 1);
        assert!(!mock.opened_app_info);
    }

    #[test]
    fn ios_not_installed_exits_cleanly_with_locked_stdout_and_json() {
        let mut mock = MockIos::new(vec![Ok(Some(false))], vec![]);
        let out = run_ios_no_thanks(&mut mock, false, zero_timing()).expect("should succeed");
        assert_eq!(out.text, NOT_INSTALLED_STDOUT);
        let env = out.to_json_envelope();
        assert_eq!(env["ok"], true);
        assert_eq!(env["action"], "no_thanks");
        assert_eq!(env["bundleId"], CLAUDE_APP_ID);
        assert_eq!(env["status"], "not_installed");
        assert_eq!(env["verified"], true);
        assert_eq!(mock.home_presses, 0);
        assert_eq!(mock.direct_uninstall_calls, 0);
    }

    fn ios_screen(elements: Vec<InteractElement>) -> RawScreen {
        RawScreen {
            size: Some(ScreenSize::new(390, 844)),
            app: Some("com.apple.springboard".to_string()),
            elements,
            formatted: None,
        }
    }

    fn ios_page_indicator(value: &str) -> InteractElement {
        let mut e = elem(
            Some("Page control"),
            None,
            None,
            "PageIndicator",
            [150, 740, 90, 20],
        );
        e.value = Some(value.to_string());
        e
    }

    fn ios_english_delete_sequence() -> Vec<RawScreen> {
        let context_menu = ios_screen(vec![
            elem(
                None,
                Some("Edit Home Screen"),
                None,
                "Button",
                [80, 220, 220, 44],
            ),
            elem(
                Some("remove-app"),
                Some("Remove App"),
                None,
                "Button",
                [80, 270, 220, 44],
            ),
        ]);
        let remove_sheet = ios_screen(vec![
            elem(
                None,
                Some("Remove “Claude”?"),
                None,
                "StaticText",
                [60, 320, 270, 40],
            ),
            elem(
                Some("remove-from-home-screen"),
                Some("Remove from Home Screen"),
                None,
                "Button",
                [60, 380, 270, 44],
            ),
            elem(
                Some("delete-app"),
                Some("Delete App"),
                None,
                "Button",
                [60, 430, 270, 44],
            ),
            elem(None, Some("Cancel"), None, "Button", [60, 480, 270, 44]),
        ]);
        let final_alert = ios_screen(vec![
            elem(
                None,
                Some("Delete “Claude”?"),
                None,
                "StaticText",
                [60, 320, 270, 40],
            ),
            elem(None, Some("Cancel"), None, "Button", [60, 430, 120, 44]),
            elem(None, Some("Delete"), None, "Button", [200, 430, 120, 44]),
        ]);
        vec![context_menu, remove_sheet, final_alert]
    }

    #[test]
    fn ios_primary_springboard_hold_flow_works_on_non_english_phone() {
        let home = ios_screen(vec![
            elem(
                Some("com.apple.mobilesafari"),
                Some("Safari"),
                None,
                "Icon",
                [30, 120, 60, 60],
            ),
            elem(
                Some("com.anthropic.claude"),
                Some("Claude"),
                None,
                "Icon",
                [120, 120, 60, 60],
            ),
        ]);
        let context_menu = ios_screen(vec![
            elem(
                None,
                Some("ホーム画面を編集"),
                None,
                "Button",
                [80, 220, 220, 44],
            ),
            elem(
                Some("delete-app"),
                Some("アプリを削除"),
                None,
                "Button",
                [80, 270, 220, 44],
            ),
        ]);
        let remove_sheet = ios_screen(vec![
            elem(
                None,
                Some("“Claude”を削除しますか?"),
                None,
                "StaticText",
                [60, 320, 270, 40],
            ),
            elem(
                None,
                Some("ホーム画面から取り除く"),
                None,
                "Button",
                [60, 380, 270, 44],
            ),
            elem(
                None,
                Some("アプリを削除"),
                None,
                "Button",
                [60, 430, 270, 44],
            ),
            elem(None, Some("キャンセル"), None, "Button", [60, 480, 270, 44]),
        ]);
        let final_alert = ios_screen(vec![
            elem(
                None,
                Some("“Claude”を削除しますか?"),
                None,
                "StaticText",
                [60, 320, 270, 40],
            ),
            elem(None, Some("キャンセル"), None, "Button", [60, 430, 120, 44]),
            elem(None, Some("削除"), None, "Button", [200, 430, 120, 44]),
        ]);

        let mut mock = MockIos::new(
            vec![Ok(Some(true)), Ok(Some(false))],
            vec![home, context_menu, remove_sheet, final_alert],
        );
        let out = run_ios_no_thanks(&mut mock, false, zero_timing()).expect("should succeed");
        assert_eq!(out.text, UNINSTALLED_STDOUT);
        let env = out.to_json_envelope();
        assert_eq!(env["method"], "ios_springboard_ui");
        assert_eq!(env["verified"], true);
        assert_eq!(mock.home_presses, 0);
        assert!(mock.swipes.is_empty());
        assert_eq!(mock.long_presses, vec![(Point { x: 150, y: 150 }, 1_200)]);
        assert_eq!(
            mock.taps,
            vec![
                Point { x: 190, y: 292 },
                Point { x: 195, y: 452 },
                Point { x: 260, y: 452 },
            ]
        );
        assert_eq!(mock.direct_uninstall_calls, 0);
    }

    #[test]
    fn ios_refuses_blind_last_menu_item_when_remove_action_unrecognized() {
        let home = RawScreen {
            size: Some(ScreenSize::new(390, 844)),
            app: Some("com.apple.springboard".to_string()),
            elements: vec![elem(None, Some("Claude"), None, "Icon", [120, 120, 60, 60])],
            formatted: None,
        };
        let unrecognized_menu = RawScreen {
            size: Some(ScreenSize::new(390, 844)),
            app: Some("com.apple.springboard".to_string()),
            elements: vec![
                elem(None, Some("Share App"), None, "Button", [80, 220, 220, 44]),
                elem(
                    None,
                    Some("Unknown Destructive Action"),
                    None,
                    "Button",
                    [80, 270, 220, 44],
                ),
            ],
            formatted: None,
        };

        let mut mock = MockIos::new(vec![Ok(Some(true))], vec![home, unrecognized_menu]);
        let err = run_ios_no_thanks(&mut mock, false, zero_timing()).expect_err("must stop");
        assert_eq!(err.code, "remove_action_not_found");
        assert!(mock.taps.is_empty());
        assert_eq!(mock.direct_uninstall_calls, 0);
    }

    #[test]
    fn ios_hard_stops_when_alert_names_different_app_and_never_taps_or_falls_back() {
        let home = RawScreen {
            size: Some(ScreenSize::new(390, 844)),
            app: Some("com.apple.springboard".to_string()),
            elements: vec![elem(None, Some("Claude"), None, "Icon", [120, 120, 60, 60])],
            formatted: None,
        };
        let menu = RawScreen {
            size: Some(ScreenSize::new(390, 844)),
            app: Some("com.apple.springboard".to_string()),
            elements: vec![elem(
                Some("remove-app"),
                Some("Remove App"),
                None,
                "Button",
                [80, 270, 220, 44],
            )],
            formatted: None,
        };
        let wrong_alert = RawScreen {
            size: Some(ScreenSize::new(390, 844)),
            app: Some("com.apple.springboard".to_string()),
            elements: vec![
                elem(
                    None,
                    Some("Delete “Safari”?"),
                    None,
                    "StaticText",
                    [60, 320, 270, 40],
                ),
                elem(None, Some("Delete"), None, "Button", [200, 430, 120, 44]),
                elem(None, Some("Cancel"), None, "Button", [60, 430, 120, 44]),
            ],
            formatted: None,
        };

        let mut mock = MockIos::new(vec![Ok(Some(true))], vec![home, menu, wrong_alert]);
        let err = run_ios_no_thanks(&mut mock, false, zero_timing()).expect_err("must stop");
        assert_eq!(err.code, "alert_mismatch");
        assert_eq!(mock.taps.len(), 1);
        assert_eq!(mock.direct_uninstall_calls, 0);
    }

    #[test]
    fn ios_direct_opt_in_uninstalls_and_verifies_gone() {
        let mut mock = MockIos::new(vec![Ok(Some(true)), Ok(Some(false))], vec![]);
        let out = run_ios_no_thanks(&mut mock, true, zero_timing()).expect("should succeed");
        assert_eq!(out.text, UNINSTALLED_STDOUT);
        assert_eq!(out.to_json_envelope()["method"], "ios_installation_proxy");
        assert_eq!(mock.direct_uninstall_calls, 1);
        assert_eq!(mock.home_presses, 0);
    }

    #[test]
    fn ios_hard_stops_when_verification_is_inconclusive() {
        let home = RawScreen {
            size: Some(ScreenSize::new(390, 844)),
            app: Some("com.apple.springboard".to_string()),
            elements: vec![elem(None, Some("Claude"), None, "Icon", [120, 120, 60, 60])],
            formatted: None,
        };
        let menu = RawScreen {
            size: Some(ScreenSize::new(390, 844)),
            app: Some("com.apple.springboard".to_string()),
            elements: vec![elem(
                Some("remove-app"),
                Some("Remove App"),
                None,
                "Button",
                [80, 270, 220, 44],
            )],
            formatted: None,
        };
        let alert = RawScreen {
            size: Some(ScreenSize::new(390, 844)),
            app: Some("com.apple.springboard".to_string()),
            elements: vec![
                elem(
                    None,
                    Some("Delete “Claude”?"),
                    None,
                    "StaticText",
                    [60, 320, 270, 40],
                ),
                elem(None, Some("Delete"), None, "Button", [200, 430, 120, 44]),
                elem(None, Some("Cancel"), None, "Button", [60, 430, 120, 44]),
            ],
            formatted: None,
        };

        let mut mock = MockIos::new(vec![Ok(None), Ok(None)], vec![home, menu, alert]);
        let err = run_ios_no_thanks(&mut mock, false, zero_timing()).expect_err("must stop");
        assert_eq!(err.code, "uninstall_unverified");
        assert_eq!(mock.direct_uninstall_calls, 0);
    }

    #[test]
    fn android_user_cancelled_dialog_hard_stops_without_tapping_open_button1() {
        let app_info = RawScreen {
            size: Some(ScreenSize::new(1080, 2400)),
            app: Some("com.android.settings".to_string()),
            elements: vec![
                elem(
                    Some("com.android.settings:id/entity_header_title"),
                    Some("Claude"),
                    None,
                    "android.widget.TextView",
                    [100, 200, 400, 80],
                ),
                elem(
                    Some("com.android.settings:id/button1"),
                    Some("Open"),
                    None,
                    "android.widget.Button",
                    [60, 400, 280, 120],
                ),
                elem(
                    Some("com.android.settings:id/button2"),
                    Some("Uninstall"),
                    None,
                    "android.widget.Button",
                    [400, 400, 280, 120],
                ),
            ],
            formatted: None,
        };

        let mut mock = MockAndroid::new(vec![Ok(true)], vec![app_info.clone(), app_info]);
        let err = run_android_no_thanks(&mut mock, false, zero_timing()).expect_err("must stop");
        assert_eq!(err.code, "dialog_verification_failed");
        assert_eq!(mock.taps.len(), 1);
        assert_eq!(mock.direct_uninstall_calls, 0);
    }

    #[test]
    fn android_direct_opt_in_fails_if_package_still_installed() {
        let mut mock = MockAndroid::new(vec![Ok(true), Ok(true), Ok(true)], vec![]);
        let err = run_android_no_thanks(&mut mock, true, zero_timing()).expect_err("must fail");
        assert_eq!(err.code, "still_installed");
        assert_eq!(mock.direct_uninstall_calls, 1);
    }

    #[test]
    fn ios_missing_claude_icon_on_home_screen_hard_stops_without_direct_fallback() {
        let home_without_claude = RawScreen {
            size: Some(ScreenSize::new(390, 844)),
            app: Some("com.apple.springboard".to_string()),
            elements: vec![
                elem(
                    Some("com.apple.mobilesafari"),
                    Some("Safari"),
                    None,
                    "Icon",
                    [30, 120, 60, 60],
                ),
                elem(
                    Some("com.example.claudetools"),
                    Some("Claude Tools"),
                    None,
                    "Icon",
                    [120, 120, 60, 60],
                ),
            ],
            formatted: None,
        };

        let mut mock = MockIos::new(
            vec![Ok(Some(true))],
            vec![
                home_without_claude.clone(),
                home_without_claude.clone(),
                home_without_claude,
            ],
        );
        let err = run_ios_no_thanks(&mut mock, false, zero_timing()).expect_err("must stop");
        assert_eq!(err.code, "claude_icon_not_found");
        assert!(mock.long_presses.is_empty());
        assert!(mock.taps.is_empty());
        assert_eq!(mock.direct_uninstall_calls, 0);
    }

    #[test]
    fn ios_never_selects_remove_from_home_screen_instead_of_delete_app() {
        let sheet_without_delete = RawScreen {
            size: Some(ScreenSize::new(390, 844)),
            app: Some("com.apple.springboard".to_string()),
            elements: vec![
                elem(
                    None,
                    Some("Remove “Claude”?"),
                    None,
                    "StaticText",
                    [60, 320, 270, 40],
                ),
                elem(
                    Some("remove-from-home-screen"),
                    Some("Remove from Home Screen"),
                    None,
                    "Button",
                    [60, 380, 270, 44],
                ),
                elem(None, Some("Cancel"), None, "Button", [60, 430, 270, 44]),
            ],
            formatted: None,
        };
        assert_eq!(find_ios_alert_delete_button(&sheet_without_delete), None);
    }

    #[test]
    fn ios_user_cancelled_alert_hard_stops_without_direct_fallback() {
        let home = RawScreen {
            size: Some(ScreenSize::new(390, 844)),
            app: Some("com.apple.springboard".to_string()),
            elements: vec![elem(None, Some("Claude"), None, "Icon", [120, 120, 60, 60])],
            formatted: None,
        };
        let menu = RawScreen {
            size: Some(ScreenSize::new(390, 844)),
            app: Some("com.apple.springboard".to_string()),
            elements: vec![elem(
                Some("remove-app"),
                Some("Remove App"),
                None,
                "Button",
                [80, 270, 220, 44],
            )],
            formatted: None,
        };

        let mut mock = MockIos::new(vec![Ok(Some(true))], vec![home.clone(), menu, home]);
        let err = run_ios_no_thanks(&mut mock, false, zero_timing()).expect_err("must stop");
        assert_eq!(err.code, "confirmation_cancelled");
        assert_eq!(mock.direct_uninstall_calls, 0);
    }

    #[test]
    fn ios_brazilian_portuguese_and_direct_delete_menu_labels() {
        let home = ios_screen(vec![elem(
            Some("com.anthropic.claude"),
            Some("Claude"),
            None,
            "Icon",
            [120, 120, 60, 60],
        )]);
        let context_menu = ios_screen(vec![
            elem(
                None,
                Some("Editar Tela de Início"),
                None,
                "Button",
                [80, 220, 220, 44],
            ),
            elem(
                None,
                Some("Remover App"),
                None,
                "Button",
                [80, 270, 220, 44],
            ),
        ]);
        let remove_sheet = ios_screen(vec![
            elem(
                None,
                Some("Remover “Claude”?"),
                None,
                "StaticText",
                [60, 320, 270, 40],
            ),
            elem(
                None,
                Some("Remover da Tela de Início"),
                None,
                "Button",
                [60, 380, 270, 44],
            ),
            elem(None, Some("Apagar App"), None, "Button", [60, 430, 270, 44]),
            elem(None, Some("Cancelar"), None, "Button", [60, 480, 270, 44]),
        ]);
        let final_alert = ios_screen(vec![
            elem(
                None,
                Some("Apagar “Claude”?"),
                None,
                "StaticText",
                [60, 320, 270, 40],
            ),
            elem(None, Some("Cancelar"), None, "Button", [60, 430, 120, 44]),
            elem(None, Some("Apagar"), None, "Button", [200, 430, 120, 44]),
        ]);

        let hide_only_sheet = ios_screen(vec![
            elem(
                None,
                Some("Remover “Claude”?"),
                None,
                "StaticText",
                [60, 320, 270, 40],
            ),
            elem(
                None,
                Some("Remover da Tela de Início"),
                None,
                "Button",
                [60, 380, 270, 44],
            ),
            elem(None, Some("Cancelar"), None, "Button", [60, 430, 270, 44]),
        ]);
        assert_eq!(find_ios_alert_delete_button(&hide_only_sheet), None);

        let mut mock = MockIos::new(
            vec![Ok(Some(true)), Ok(Some(false))],
            vec![home, context_menu, remove_sheet, final_alert],
        );
        let out = run_ios_no_thanks(&mut mock, false, zero_timing()).expect("should succeed");
        assert_eq!(out.text, UNINSTALLED_STDOUT);
        assert_eq!(
            mock.taps,
            vec![
                Point { x: 190, y: 292 },
                Point { x: 195, y: 452 },
                Point { x: 260, y: 452 },
            ]
        );
        assert_eq!(mock.direct_uninstall_calls, 0);

        for direct_label in ["Radera app", "Smazat aplikaci"] {
            let menu = ios_screen(vec![elem(
                None,
                Some(direct_label),
                None,
                "Button",
                [80, 270, 220, 44],
            )]);
            assert_eq!(
                find_ios_remove_app_action(&menu),
                Some(Point { x: 190, y: 292 }),
                "expected iOS menu label {direct_label:?} to match"
            );
        }
    }

    #[test]
    fn android_brazilian_portuguese_and_croatian_flows_reject_cancel_labels() {
        for (uninstall_lbl, ok_lbl, cancel_lbl) in [
            ("Desinstalar", "OK", "Cancelar"),
            ("Deinstaliraj", "U redu", "Odustani"),
        ] {
            let app_info = RawScreen {
                size: Some(ScreenSize::new(1080, 2400)),
                app: Some("com.android.settings".to_string()),
                elements: vec![
                    elem(
                        Some("com.android.settings:id/entity_header_title"),
                        Some("Claude"),
                        None,
                        "android.widget.TextView",
                        [100, 200, 400, 80],
                    ),
                    elem(
                        Some("com.android.settings:id/button2"),
                        Some(uninstall_lbl),
                        None,
                        "android.widget.Button",
                        [400, 400, 280, 120],
                    ),
                ],
                formatted: None,
            };
            let confirm_dialog = RawScreen {
                size: Some(ScreenSize::new(1080, 2400)),
                app: Some("com.google.android.packageinstaller".to_string()),
                elements: vec![
                    elem(
                        Some("android:id/alertTitle"),
                        Some("Claude"),
                        None,
                        "android.widget.TextView",
                        [120, 900, 800, 80],
                    ),
                    elem(
                        Some("android:id/button1"),
                        Some(cancel_lbl),
                        None,
                        "android.widget.Button",
                        [500, 1200, 200, 100],
                    ),
                    elem(
                        None,
                        Some(ok_lbl),
                        None,
                        "android.widget.Button",
                        [740, 1200, 200, 100],
                    ),
                ],
                formatted: None,
            };

            let mut mock =
                MockAndroid::new(vec![Ok(true), Ok(false)], vec![app_info, confirm_dialog]);
            let out =
                run_android_no_thanks(&mut mock, false, zero_timing()).expect("should succeed");
            assert_eq!(out.text, UNINSTALLED_STDOUT);
            assert_eq!(
                mock.taps,
                vec![Point { x: 540, y: 460 }, Point { x: 840, y: 1250 }],
                "unexpected tap sequence for ({uninstall_lbl}, {ok_lbl}, {cancel_lbl})"
            );
            assert_eq!(mock.direct_uninstall_calls, 0);
        }
    }

    #[test]
    fn android_aosp14_localized_labels_match_and_reject_cancel() {
        for uninstall_lbl in [
            "Deinstaliraj",
            "Poista",
            "Uninstal",
            "הסרת התקנה",
            "Dezinstalează",
            "Απεγκατάσταση",
        ] {
            let screen = RawScreen {
                size: Some(ScreenSize::new(1080, 2400)),
                app: Some("com.android.settings".to_string()),
                elements: vec![elem(
                    Some("com.android.settings:id/button2"),
                    Some(uninstall_lbl),
                    None,
                    "android.widget.Button",
                    [400, 400, 280, 120],
                )],
                formatted: None,
            };
            assert_eq!(
                find_android_uninstall_button(&screen),
                Some(Point { x: 540, y: 460 }),
                "expected Android uninstall label {uninstall_lbl:?} to match"
            );
        }

        for ok_lbl in ["U redu", "\u{041e}\u{041a}", "Oke", "حسنًا"] {
            let dialog = RawScreen {
                size: Some(ScreenSize::new(1080, 2400)),
                app: Some("com.google.android.packageinstaller".to_string()),
                elements: vec![
                    elem(
                        Some("android:id/alertTitle"),
                        Some("Claude"),
                        None,
                        "android.widget.TextView",
                        [120, 900, 800, 80],
                    ),
                    elem(
                        None,
                        Some(ok_lbl),
                        None,
                        "android.widget.Button",
                        [740, 1200, 200, 100],
                    ),
                ],
                formatted: None,
            };
            assert_eq!(
                find_android_confirm_button(&dialog),
                Some(Point { x: 840, y: 1250 }),
                "expected Android confirm label {ok_lbl:?} to match"
            );
        }

        for cancel_lbl in ["Odustani", "Peru", "Anulează", "Cancelar"] {
            let dialog = RawScreen {
                size: Some(ScreenSize::new(1080, 2400)),
                app: Some("com.google.android.packageinstaller".to_string()),
                elements: vec![
                    elem(
                        Some("android:id/alertTitle"),
                        Some("Claude"),
                        None,
                        "android.widget.TextView",
                        [120, 900, 800, 80],
                    ),
                    elem(
                        Some("android:id/button1"),
                        Some(cancel_lbl),
                        None,
                        "android.widget.Button",
                        [500, 1200, 200, 100],
                    ),
                ],
                formatted: None,
            };
            assert_eq!(
                find_android_confirm_button(&dialog),
                None,
                "expected Android cancel label {cancel_lbl:?} to be rejected"
            );
        }
    }

    #[test]
    fn ios_already_on_springboard_page2_with_claude_skips_press_home_and_succeeds() {
        let page2 = ios_screen(vec![
            ios_page_indicator("Page 2 of 2"),
            elem(
                Some("com.anthropic.claude"),
                Some("Claude"),
                None,
                "Icon",
                [120, 120, 60, 60],
            ),
        ]);
        let mut snapshots = vec![page2];
        snapshots.extend(ios_english_delete_sequence());

        let mut mock = MockIos::new(vec![Ok(Some(true)), Ok(Some(false))], snapshots);
        let out = run_ios_no_thanks(&mut mock, false, zero_timing()).expect("should succeed");
        assert_eq!(out.text, UNINSTALLED_STDOUT);
        assert_eq!(mock.home_presses, 0);
        assert!(mock.swipes.is_empty());
        assert_eq!(mock.long_presses, vec![(Point { x: 150, y: 150 }, 1_200)]);
        assert_eq!(
            mock.taps,
            vec![
                Point { x: 190, y: 292 },
                Point { x: 195, y: 452 },
                Point { x: 260, y: 452 },
            ]
        );
        assert_eq!(mock.direct_uninstall_calls, 0);
    }

    #[test]
    fn ios_from_other_app_presses_home_swipes_to_page2_and_completes_delete_flow() {
        let settings_app = RawScreen {
            size: Some(ScreenSize::new(390, 844)),
            app: Some("com.apple.Preferences".to_string()),
            elements: vec![elem(
                None,
                Some("Settings"),
                None,
                "StaticText",
                [20, 80, 200, 40],
            )],
            formatted: None,
        };
        let page1 = ios_screen(vec![
            ios_page_indicator("Page 1 of 2"),
            elem(
                Some("com.apple.mobilesafari"),
                Some("Safari"),
                None,
                "Icon",
                [30, 120, 60, 60],
            ),
        ]);
        let page2 = ios_screen(vec![
            ios_page_indicator("Page 2 of 2"),
            elem(
                Some("com.anthropic.claude"),
                Some("Claude"),
                None,
                "Icon",
                [120, 120, 60, 60],
            ),
        ]);
        let mut snapshots = vec![settings_app, page1, page2];
        snapshots.extend(ios_english_delete_sequence());

        let mut mock = MockIos::new(vec![Ok(Some(true)), Ok(Some(false))], snapshots);
        let out = run_ios_no_thanks(&mut mock, false, zero_timing()).expect("should succeed");
        assert_eq!(out.text, UNINSTALLED_STDOUT);
        assert_eq!(mock.home_presses, 1);
        assert_eq!(mock.swipes.len(), 1);
        let (start, end, duration_ms) = mock.swipes[0];
        assert!(start.x > end.x);
        assert_eq!(start.y, 422);
        assert_eq!(end.y, 422);
        assert_eq!(duration_ms, IOS_HOME_SWIPE_DURATION_MS);
        assert_eq!(mock.long_presses, vec![(Point { x: 150, y: 150 }, 1_200)]);
        assert_eq!(
            mock.taps,
            vec![
                Point { x: 190, y: 292 },
                Point { x: 195, y: 452 },
                Point { x: 260, y: 452 },
            ]
        );
        assert_eq!(mock.direct_uninstall_calls, 0);
    }

    #[test]
    fn ios_starting_on_page3_sweeps_end_then_homes_to_page1_and_finds_claude_on_page2() {
        let page3 = ios_screen(vec![
            ios_page_indicator("Page 3 of 3"),
            elem(
                Some("com.apple.Maps"),
                Some("Maps"),
                None,
                "Icon",
                [30, 120, 60, 60],
            ),
        ]);
        let app_library = ios_screen(vec![elem(
            Some("dewey-search-field"),
            Some("App Library"),
            None,
            "SearchField",
            [20, 60, 350, 36],
        )]);
        let page1 = ios_screen(vec![
            ios_page_indicator("Page 1 of 3"),
            elem(
                Some("com.apple.mobilesafari"),
                Some("Safari"),
                None,
                "Icon",
                [30, 120, 60, 60],
            ),
        ]);
        let page2 = ios_screen(vec![
            ios_page_indicator("Page 2 of 3"),
            elem(
                Some("com.anthropic.claude"),
                Some("Claude"),
                None,
                "Icon",
                [120, 120, 60, 60],
            ),
        ]);
        let mut snapshots = vec![page3, app_library, page1, page2];
        snapshots.extend(ios_english_delete_sequence());

        let mut mock = MockIos::new(vec![Ok(Some(true)), Ok(Some(false))], snapshots);
        let out = run_ios_no_thanks(&mut mock, false, zero_timing()).expect("should succeed");
        assert_eq!(out.text, UNINSTALLED_STDOUT);
        assert_eq!(mock.home_presses, 1);
        assert_eq!(mock.swipes.len(), 2);
        assert_eq!(mock.long_presses, vec![(Point { x: 150, y: 150 }, 1_200)]);
        assert_eq!(
            mock.taps,
            vec![
                Point { x: 190, y: 292 },
                Point { x: 195, y: 452 },
                Point { x: 260, y: 452 },
            ]
        );
        assert_eq!(mock.direct_uninstall_calls, 0);
    }

    #[test]
    fn ios_claude_absent_from_all_home_pages_stops_bounded_without_direct_fallback() {
        let page1 = ios_screen(vec![
            ios_page_indicator("Page 1 of 2"),
            elem(
                Some("com.apple.mobilesafari"),
                Some("Safari"),
                None,
                "Icon",
                [30, 120, 60, 60],
            ),
        ]);
        let page2 = ios_screen(vec![
            ios_page_indicator("Page 2 of 2"),
            elem(
                Some("com.apple.mobilenotes"),
                Some("Notes"),
                None,
                "Icon",
                [30, 120, 60, 60],
            ),
        ]);
        let app_library = ios_screen(vec![elem(
            Some("dewey-search-field"),
            Some("App Library"),
            None,
            "SearchField",
            [20, 60, 350, 36],
        )]);

        let mut mock = MockIos::new(
            vec![Ok(Some(true))],
            vec![page1.clone(), page2, app_library, page1],
        );
        let err = run_ios_no_thanks(&mut mock, false, zero_timing()).expect_err("must stop");
        assert_eq!(err.code, "claude_icon_not_found");
        assert_eq!(mock.home_presses, 1);
        assert_eq!(mock.swipes.len(), 2);
        assert!(mock.long_presses.is_empty());
        assert!(mock.taps.is_empty());
        assert_eq!(mock.direct_uninstall_calls, 0);

        let mut many_pages: Vec<RawScreen> = (1..=(MAX_IOS_HOME_SWIPES + 1))
            .map(|n| {
                ios_screen(vec![
                    ios_page_indicator(&format!("Page {n} of 12")),
                    elem(
                        Some(&format!("com.example.app{n}")),
                        Some(&format!("App {n}")),
                        None,
                        "Icon",
                        [30, 120, 60, 60],
                    ),
                ])
            })
            .collect();
        let first_page = many_pages[0].clone();
        many_pages.push(first_page);

        let mut bounded_mock = MockIos::new(vec![Ok(Some(true))], many_pages);
        let err =
            run_ios_no_thanks(&mut bounded_mock, false, zero_timing()).expect_err("must stop");
        assert_eq!(err.code, "claude_icon_not_found");
        assert_eq!(bounded_mock.swipes.len(), MAX_IOS_HOME_SWIPES);
        assert_eq!(bounded_mock.home_presses, 1);
        assert!(bounded_mock.long_presses.is_empty());
        assert!(bounded_mock.taps.is_empty());
        assert_eq!(bounded_mock.direct_uninstall_calls, 0);
    }

    #[test]
    fn turkish_dotted_iptal_is_recognized_as_cancel_and_rejected_on_confirm_steps() {
        assert!(is_cancel_label("\u{0130}ptal"));
        assert!(is_cancel_label("İptal"));
        assert!(is_cancel_label("iptal"));

        let android_cancel_only = RawScreen {
            size: Some(ScreenSize::new(1080, 2400)),
            app: Some("com.google.android.packageinstaller".to_string()),
            elements: vec![
                elem(
                    Some("android:id/alertTitle"),
                    Some("Claude"),
                    None,
                    "android.widget.TextView",
                    [120, 900, 800, 80],
                ),
                elem(
                    Some("android:id/button1"),
                    Some("\u{0130}ptal"),
                    None,
                    "android.widget.Button",
                    [500, 1200, 200, 100],
                ),
            ],
            formatted: None,
        };
        assert_eq!(find_android_confirm_button(&android_cancel_only), None);

        let android_with_tamam = RawScreen {
            size: Some(ScreenSize::new(1080, 2400)),
            app: Some("com.google.android.packageinstaller".to_string()),
            elements: vec![
                elem(
                    Some("android:id/alertTitle"),
                    Some("Claude"),
                    None,
                    "android.widget.TextView",
                    [120, 900, 800, 80],
                ),
                elem(
                    Some("android:id/button1"),
                    Some("\u{0130}ptal"),
                    None,
                    "android.widget.Button",
                    [500, 1200, 200, 100],
                ),
                elem(
                    None,
                    Some("Tamam"),
                    None,
                    "android.widget.Button",
                    [740, 1200, 200, 100],
                ),
            ],
            formatted: None,
        };
        assert_eq!(
            find_android_confirm_button(&android_with_tamam),
            Some(Point { x: 840, y: 1250 })
        );

        let ios_cancel_only = ios_screen(vec![
            elem(
                None,
                Some("“Claude” silinsin mi?"),
                None,
                "StaticText",
                [60, 320, 270, 40],
            ),
            elem(
                Some("delete"),
                Some("\u{0130}ptal"),
                None,
                "Button",
                [60, 430, 120, 44],
            ),
        ]);
        assert_eq!(find_ios_alert_delete_button(&ios_cancel_only), None);

        let ios_with_sil = ios_screen(vec![
            elem(
                None,
                Some("“Claude” silinsin mi?"),
                None,
                "StaticText",
                [60, 320, 270, 40],
            ),
            elem(
                Some("delete"),
                Some("\u{0130}ptal"),
                None,
                "Button",
                [60, 430, 120, 44],
            ),
            elem(None, Some("Sil"), None, "Button", [200, 430, 120, 44]),
        ]);
        assert_eq!(
            find_ios_alert_delete_button(&ios_with_sil),
            Some((Point { x: 260, y: 452 }, IosAlertActionKind::FinalDelete))
        );
    }

    #[test]
    fn cli_parses_no_thanks_and_rejects_other_app_ids_or_cloud() {
        use crate::cli::{parse_args, usage_for, Command};
        let s = |xs: &[&str]| xs.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();

        let parsed = parse_args(&s(&["no-thanks", "-d", "dev-1", "--json"])).expect("parse");
        assert_eq!(parsed.command, Command::NoThanks { direct: false });
        assert_eq!(parsed.global.device.as_deref(), Some("dev-1"));
        assert!(parsed.global.json);

        let direct = parse_args(&s(&["no-thanks", "--direct"])).expect("parse --direct");
        assert_eq!(direct.command, Command::NoThanks { direct: true });

        let confirm = parse_args(&s(&["no-thanks", "--confirm"])).expect("parse --confirm");
        assert_eq!(confirm.command, Command::NoThanks { direct: true });

        assert!(parse_args(&s(&["no-thanks", "--direct", "--confirm"])).is_err());
        assert!(parse_args(&s(&["no-thanks", "com.other.app"])).is_err());
        assert!(usage_for(Some("no-thanks")).contains("phone no-thanks"));
        assert!(usage_for(None).contains("no-thanks"));

        let cloud_parsed = parse_args(&s(&["--cloud", "no-thanks"])).expect("parse --cloud");
        let err = run_no_thanks(&cloud_parsed.global, false).expect_err("cloud must fail");
        assert_eq!(err.code, "unsupported_option");

        let mac_parsed =
            parse_args(&s(&["--platform", "macos", "no-thanks"])).expect("parse --platform macos");
        let err = run_no_thanks(&mac_parsed.global, false).expect_err("macos must fail");
        assert_eq!(err.code, "unsupported_platform");
    }

    #[test]
    fn ios_rejects_claude_prefix_and_substring_bundle_ids() {
        assert!(!looks_like_other_bundle_id(CLAUDE_APP_ID));
        assert!(looks_like_other_bundle_id("com.anthropic.claude.beta"));
        assert!(looks_like_other_bundle_id(
            "com.anthropic.claude.enterprise"
        ));
        assert!(looks_like_other_bundle_id("x.com.anthropic.claude"));
        assert!(looks_like_other_bundle_id("com.example.fakeclaude"));

        let beta_only = ios_screen(vec![elem(
            Some("com.anthropic.claude.beta"),
            Some("Claude"),
            None,
            "Icon",
            [120, 120, 60, 60],
        )]);
        assert_eq!(find_ios_claude_icon(&beta_only), ClaudeIconMatch::None);

        let exact_and_beta = ios_screen(vec![
            elem(
                Some("com.anthropic.claude.beta"),
                Some("Claude"),
                None,
                "Icon",
                [30, 120, 60, 60],
            ),
            elem(
                Some("com.anthropic.claude"),
                Some("Claude"),
                None,
                "Icon",
                [120, 120, 60, 60],
            ),
        ]);
        assert_eq!(
            find_ios_claude_icon(&exact_and_beta),
            ClaudeIconMatch::Found(MatchedIosClaudeIcon {
                point: Point { x: 150, y: 150 },
                exact_bundle_id: true,
            })
        );
    }

    #[test]
    fn ios_two_claude_icons_on_same_screen_refuse_ambiguously_with_zero_taps() {
        let two_label_icons = ios_screen(vec![
            elem(None, Some("Claude"), None, "Icon", [30, 120, 60, 60]),
            elem(None, Some("Claude"), None, "Icon", [120, 120, 60, 60]),
        ]);
        assert_eq!(
            find_ios_claude_icon(&two_label_icons),
            ClaudeIconMatch::Ambiguous(2)
        );

        let mut mock = MockIos::new(vec![Ok(Some(true))], vec![two_label_icons]);
        let err = run_ios_no_thanks(&mut mock, false, zero_timing()).expect_err("must refuse");
        assert_eq!(err.code, "ambiguous_claude_icon");
        assert!(mock.long_presses.is_empty());
        assert!(mock.taps.is_empty());
        assert_eq!(mock.direct_uninstall_calls, 0);

        let exact_plus_label = ios_screen(vec![
            elem(
                Some("com.anthropic.claude"),
                Some("Claude"),
                None,
                "Icon",
                [30, 120, 60, 60],
            ),
            elem(None, Some("Claude"), None, "Icon", [120, 120, 60, 60]),
        ]);
        assert_eq!(
            find_ios_claude_icon(&exact_plus_label),
            ClaudeIconMatch::Ambiguous(2)
        );
        let mut mock2 = MockIos::new(vec![Ok(Some(true))], vec![exact_plus_label]);
        let err2 = run_ios_no_thanks(&mut mock2, false, zero_timing()).expect_err("must refuse");
        assert_eq!(err2.code, "ambiguous_claude_icon");
        assert!(mock2.long_presses.is_empty());
        assert!(mock2.taps.is_empty());
        assert_eq!(mock2.direct_uninstall_calls, 0);
    }

    #[test]
    fn ios_pre_ui_uniqueness_refuses_duplicate_claude_name_and_allows_unique_label_only_icon() {
        let label_only_home = ios_screen(vec![elem(
            None,
            Some("Claude"),
            None,
            "Icon",
            [120, 120, 60, 60],
        )]);

        let mut conflicted = MockIos::new(vec![Ok(Some(true))], vec![label_only_home.clone()]);
        conflicted.installed_apps = Some(vec![
            InstalledAppIdentity {
                bundle_id: CLAUDE_APP_ID.to_string(),
                display_names: vec!["Claude".to_string()],
                display_names_known: true,
            },
            InstalledAppIdentity {
                bundle_id: "com.example.fakeclaude".to_string(),
                display_names: vec!["Claude".to_string()],
                display_names_known: true,
            },
        ]);
        let err = run_ios_no_thanks(&mut conflicted, false, zero_timing())
            .expect_err("conflicting display name must refuse visible UI flow");
        assert_eq!(err.code, "ambiguous_claude_identity");
        assert!(err.message.contains("com.example.fakeclaude"));
        assert_eq!(conflicted.home_presses, 0);
        assert!(conflicted.long_presses.is_empty());
        assert!(conflicted.taps.is_empty());
        assert_eq!(conflicted.direct_uninstall_calls, 0);

        let sibling_err = check_unique_claude_installed_apps(&[
            InstalledAppIdentity {
                bundle_id: CLAUDE_APP_ID.to_string(),
                display_names: vec!["Claude".to_string()],
                display_names_known: true,
            },
            InstalledAppIdentity {
                bundle_id: "com.anthropic.claude.beta".to_string(),
                display_names: vec!["Claude Beta".to_string()],
                display_names_known: true,
            },
        ])
        .expect_err("sibling com.anthropic.claude.* bundle must be rejected");
        assert!(sibling_err.contains("com.anthropic.claude.beta"));

        let mut snapshots = vec![label_only_home.clone()];
        snapshots.extend(ios_english_delete_sequence());
        let mut unique = MockIos::new(vec![Ok(Some(true)), Ok(Some(false))], snapshots);
        unique.installed_apps = Some(vec![
            InstalledAppIdentity {
                bundle_id: "com.apple.mobilesafari".to_string(),
                display_names: vec!["Safari".to_string()],
                display_names_known: true,
            },
            InstalledAppIdentity {
                bundle_id: CLAUDE_APP_ID.to_string(),
                display_names: vec!["Claude".to_string()],
                display_names_known: true,
            },
        ]);
        let out = run_ios_no_thanks(&mut unique, false, zero_timing())
            .expect("unique Claude installation should pass with label-only SpringBoard icon");
        assert_eq!(out.text, UNINSTALLED_STDOUT);
        assert_eq!(unique.long_presses, vec![(Point { x: 150, y: 150 }, 1_200)]);
        assert_eq!(unique.direct_uninstall_calls, 0);

        let mut wda_only = MockIos::new(vec![Ok(Some(true))], vec![label_only_home]);
        wda_only.unique_identity_result = Ok(IosClaudeIdentityPolicy::RequireExactIconBundleId);
        let wda_err = run_ios_no_thanks(&mut wda_only, false, zero_timing())
            .expect_err("WDA-only without exact bundle ID on icon must refuse");
        assert_eq!(wda_err.code, "ambiguous_claude_identity");
        assert!(wda_only.long_presses.is_empty());
        assert!(wda_only.taps.is_empty());
        assert_eq!(wda_only.direct_uninstall_calls, 0);

        let simctl_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>com.anthropic.claude</key>
  <dict>
    <key>CFBundleDisplayName</key>
    <string>Claude</string>
  </dict>
  <key>com.example.fakeclaude</key>
  <dict>
    <key>CFBundleName</key>
    <string>Claude</string>
  </dict>
</dict>
</plist>"#;
        let parsed_xml = parse_simctl_listapps_bytes(simctl_xml).expect("parse simctl xml");
        let xml_err = check_unique_claude_installed_apps(&parsed_xml)
            .expect_err("duplicate Claude in simctl plist must fail");
        assert!(xml_err.contains("com.example.fakeclaude"));

        let simctl_json = br#"{"com.anthropic.claude":{"CFBundleDisplayName":"Claude"},"com.apple.mobilesafari":{"CFBundleDisplayName":"Safari"}}"#;
        let parsed_json = parse_simctl_listapps_bytes(simctl_json).expect("parse simctl json");
        assert_eq!(
            check_unique_claude_installed_apps(&parsed_json),
            Ok(IosClaudeIdentityPolicy::AllowLabelOnly)
        );
    }

    #[test]
    fn ios_id_only_vphone_inventory_requires_exact_icon_bundle_id_and_refuses_label_only() {
        let to_identities = |payload: serde_json::Value| -> Vec<InstalledAppIdentity> {
            crate::vphone::parse_vphone_apps_list(&payload)
                .expect("parse vphone apps.list")
                .into_iter()
                .map(|app| InstalledAppIdentity {
                    bundle_id: app.bundle_id,
                    display_names: app.display_names,
                    display_names_known: app.display_names_known,
                })
                .collect()
        };

        let id_only_identities =
            to_identities(json!(["com.example.fakeclaude", "com.anthropic.claude"]));
        assert_eq!(
            check_unique_claude_installed_apps(&id_only_identities),
            Ok(IosClaudeIdentityPolicy::RequireExactIconBundleId)
        );

        let id_only_obj_identities = to_identities(json!({
            "apps": [
                { "bundle_id": "com.anthropic.claude", "name": "Claude" },
                { "bundle_id": "com.example.fakeclaude" }
            ]
        }));
        assert_eq!(
            check_unique_claude_installed_apps(&id_only_obj_identities),
            Ok(IosClaudeIdentityPolicy::RequireExactIconBundleId)
        );

        let id_only_sibling =
            to_identities(json!(["com.anthropic.claude", "com.anthropic.claude.beta"]));
        let sibling_err = check_unique_claude_installed_apps(&id_only_sibling)
            .expect_err("sibling bundle ID in ID-only vphone list must fail closed");
        assert!(sibling_err.contains("com.anthropic.claude.beta"));

        let label_only_home = ios_screen(vec![elem(
            None,
            Some("Claude"),
            None,
            "Icon",
            [120, 120, 60, 60],
        )]);
        let mut id_only_label_mock =
            MockIos::new(vec![Ok(Some(true))], vec![label_only_home.clone()]);
        id_only_label_mock.installed_apps = Some(id_only_identities.clone());
        let err = run_ios_no_thanks(&mut id_only_label_mock, false, zero_timing())
            .expect_err("ID-only vphone inventory must refuse label-only SpringBoard icon");
        assert_eq!(err.code, "ambiguous_claude_identity");
        assert!(id_only_label_mock.long_presses.is_empty());
        assert!(id_only_label_mock.taps.is_empty());
        assert_eq!(id_only_label_mock.direct_uninstall_calls, 0);

        let exact_id_home = ios_screen(vec![elem(
            Some(CLAUDE_APP_ID),
            Some("Claude"),
            None,
            "Icon",
            [120, 120, 60, 60],
        )]);
        let mut exact_snapshots = vec![exact_id_home];
        exact_snapshots.extend(ios_english_delete_sequence());
        let mut id_only_exact_mock =
            MockIos::new(vec![Ok(Some(true)), Ok(Some(false))], exact_snapshots);
        id_only_exact_mock.installed_apps = Some(id_only_identities);
        let out = run_ios_no_thanks(&mut id_only_exact_mock, false, zero_timing())
            .expect("ID-only vphone inventory should allow exact com.anthropic.claude icon");
        assert_eq!(out.text, UNINSTALLED_STDOUT);
        assert_eq!(
            id_only_exact_mock.long_presses,
            vec![(Point { x: 150, y: 150 }, 1_200)]
        );
        assert_eq!(id_only_exact_mock.direct_uninstall_calls, 0);

        let named_vphone = to_identities(json!({
            "apps": [
                { "bundle_id": "com.anthropic.claude", "name": "Claude" },
                { "bundle_id": "com.apple.mobilesafari", "name": "Safari" }
            ]
        }));
        assert_eq!(
            check_unique_claude_installed_apps(&named_vphone),
            Ok(IosClaudeIdentityPolicy::AllowLabelOnly)
        );
        let mut named_snapshots = vec![label_only_home];
        named_snapshots.extend(ios_english_delete_sequence());
        let mut named_mock = MockIos::new(vec![Ok(Some(true)), Ok(Some(false))], named_snapshots);
        named_mock.installed_apps = Some(named_vphone);
        let out = run_ios_no_thanks(&mut named_mock, false, zero_timing())
            .expect("named vphone inventory should allow unique label-only SpringBoard icon");
        assert_eq!(out.text, UNINSTALLED_STDOUT);
        assert_eq!(
            named_mock.long_presses,
            vec![(Point { x: 150, y: 150 }, 1_200)]
        );
        assert_eq!(named_mock.direct_uninstall_calls, 0);
    }

    #[test]
    fn ios_app_library_containing_claude_label_stops_before_tapping() {
        let page1 = ios_screen(vec![
            ios_page_indicator("Page 1 of 1"),
            elem(
                Some("com.apple.mobilesafari"),
                Some("Safari"),
                None,
                "Icon",
                [30, 120, 60, 60],
            ),
        ]);
        let app_library_with_claude = ios_screen(vec![
            elem(
                Some("dewey-search-field"),
                Some("App Library"),
                None,
                "SearchField",
                [20, 60, 350, 36],
            ),
            elem(None, Some("Claude"), None, "Icon", [120, 200, 60, 60]),
        ]);

        let mut sweep_mock = MockIos::new(
            vec![Ok(Some(true))],
            vec![page1.clone(), app_library_with_claude.clone(), page1],
        );
        let err = run_ios_no_thanks(&mut sweep_mock, false, zero_timing())
            .expect_err("must stop at App Library without tapping Claude inside it");
        assert_eq!(err.code, "claude_icon_not_found");
        assert!(sweep_mock.long_presses.is_empty());
        assert!(sweep_mock.taps.is_empty());
        assert_eq!(sweep_mock.direct_uninstall_calls, 0);

        let mut initial_mock = MockIos::new(
            vec![Ok(Some(true))],
            vec![app_library_with_claude.clone(), app_library_with_claude],
        );
        let err2 = run_ios_no_thanks(&mut initial_mock, false, zero_timing())
            .expect_err("starting on App Library must not tap Claude inside it");
        assert_eq!(err2.code, "claude_icon_not_found");
        assert!(initial_mock.long_presses.is_empty());
        assert!(initial_mock.taps.is_empty());
        assert_eq!(initial_mock.direct_uninstall_calls, 0);
    }

    #[test]
    fn refusal_hints_preserve_device_and_transport_flags() {
        let label_only_home = ios_screen(vec![
            ios_page_indicator("Page 1 of 1"),
            elem(None, Some("Claude"), None, "Icon", [120, 120, 60, 60]),
        ]);
        let mut exact_id_mock = MockIos::new(vec![Ok(Some(true))], vec![label_only_home]);
        exact_id_mock.installed_apps = Some(vec![
            InstalledAppIdentity {
                bundle_id: CLAUDE_APP_ID.to_string(),
                display_names: Vec::new(),
                display_names_known: false,
            },
            InstalledAppIdentity {
                bundle_id: "com.apple.mobilesafari".to_string(),
                display_names: Vec::new(),
                display_names_known: false,
            },
        ]);
        let exact_id_err = run_ios_no_thanks(&mut exact_id_mock, false, zero_timing())
            .expect_err("missing exact bundle ID must refuse visible uninstall");
        assert_eq!(exact_id_err.code, "ambiguous_claude_identity");
        let exact_id_hint = exact_id_err.hint.as_deref().expect("refusal hint");
        assert!(!exact_id_hint.contains("`phone no-thanks --direct`"));
        assert!(exact_id_hint.contains("--device/--platform/--ios-host/--wda-url/--vphone-*"));
        assert!(exact_id_hint.contains("--direct"));

        let empty_home = ios_screen(vec![ios_page_indicator("Page 1 of 1")]);
        let mut missing_icon_mock = MockIos::new(
            vec![Ok(Some(true))],
            vec![empty_home.clone(), empty_home.clone(), empty_home],
        );
        let missing_icon_err = run_ios_no_thanks(&mut missing_icon_mock, false, zero_timing())
            .expect_err("missing Claude icon must refuse");
        assert_eq!(missing_icon_err.code, "claude_icon_not_found");
        let missing_icon_hint = missing_icon_err.hint.as_deref().expect("refusal hint");
        assert!(!missing_icon_hint.contains("`phone no-thanks --direct`"));
        assert!(missing_icon_hint.contains("--device/--platform/--ios-host/--wda-url/--vphone-*"));
        assert!(missing_icon_hint.contains("--direct"));
    }
}
