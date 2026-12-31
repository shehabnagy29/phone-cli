//! Command-line argument parsing for `phone` / `phone-cli`.
//!
//! Global flags (`--device`/`-d`, `--platform`, `--wda-url`, `--cloud`, `--session`/`--id`,
//! `--json`, `--version`/`-V`, `--help`/`-h`) may appear anywhere on the command line.

use lusor_drivers::humanize::{
    resolve_humanize_option, SwipeCatchOpts, HUMANIZE_ENV_VAR, SWIPE_CATCH_DEFAULT_AFTER_MS,
    SWIPE_CATCH_DEFAULT_DURATION_MS, SWIPE_CATCH_DEFAULT_HOLD_MS, SWIPE_CATCH_MAX_AFTER_MS,
    SWIPE_CATCH_MAX_DURATION_MS, SWIPE_CATCH_MAX_HOLD_MS, SWIPE_CATCH_MIN_HOLD_MS,
};
use lusor_drivers::interact::{parse_snapshot_ref, Point, Selector, Target};
use lusor_format::Platform;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::output::CliError;

/// Target device platform selected via `--platform` or MCP `platform`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TargetPlatform {
    /// Android device (`adb`, Direct ADB, emulator, Android TV, Fire TV, Wear OS).
    Android,
    /// Apple mobile/spatial/TV/watch device (`iOS`, `iPadOS`, `tvOS`, `watchOS`, `visionOS`).
    Ios,
    /// Native macOS desktop (`AXUIElement`, `CGEvent`, `NSWorkspace`, `screencapture`).
    MacOs,
}

impl TargetPlatform {
    /// Parses `ios` (alias `iphone`), `android`, or `macos` (aliases `mac`, `desktop`).
    ///
    /// # Errors
    ///
    /// Returns exit-2 [`CliError`] for unrecognized platform names.
    pub fn parse(raw: &str) -> Result<Self, CliError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ios" | "iphone" => Ok(Self::Ios),
            "android" => Ok(Self::Android),
            "macos" | "mac" | "desktop" => Ok(Self::MacOs),
            other => Err(CliError::bad_request(
                "bad_request",
                format!("unknown --platform \"{other}\": expected ios, android, or macos"),
            )),
        }
    }

    /// Returns the canonical lowercase platform wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Android => "android",
            Self::Ios => "ios",
            Self::MacOs => "macos",
        }
    }

    /// Converts mobile platforms into [`lusor_format::Platform`], returning `None` for `MacOs`.
    #[must_use]
    pub const fn as_mobile_platform(self) -> Option<Platform> {
        match self {
            Self::Android => Some(Platform::Android),
            Self::Ios => Some(Platform::Ios),
            Self::MacOs => None,
        }
    }
}

impl From<Platform> for TargetPlatform {
    fn from(platform: Platform) -> Self {
        match platform {
            Platform::Android => Self::Android,
            Platform::Ios => Self::Ios,
        }
    }
}

/// Package version reported by `--version`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Top-level help message printed by `phone --help`.
pub const ROOT_USAGE: &str = "\
phone: unified zero-LLM-key CLI and MCP server for iPhone (built-in zero-Xcode iOS 27+) and Android

Usage:
  phone [global options] <command> [args]

Commands:
  devices [rename|unname|wifi|pair-remote|unpair-remote] List, alias, enable Wi-Fi, or pair/unpair remote iOS devices
  doctor [ios|android|macos|cloud]     Check built-in iOS 27+, Android adb, macOS desktop, or Lusor Cloud
  snapshot (tree) [-i] [--read tree|hybrid] [--som] Read UI tree with generational seq + e0..eN refs
  read [-i] [--read tree|hybrid] [--som]           Read current screen as clean Markdown
  tap <ref|x y|--text|...>             Tap (or --long [--ms <n>]) by snapshot ref, coordinates, or selector
  long-tap <ref|x y|--text|...>        Press and hold by snapshot ref, coordinates, or selector
  type <text> [options]                Type text into focused field or target element
  swipe <dir|x1 y1 x2 y2>              Swipe by direction or coordinates
  swipe-catch <dir|x1 y1 x2 y2>        Guarded flick swipe followed by a momentum catch stop
  scroll <up|down|left|right>          Scroll the screen by direction and amount
  press <key>                          Press a hardware, keyboard, chord (cmd+c), TV remote, or watch key
  open <app-or-url>                    Open an app alias, bundle/package ID, or URL
  wait --text|--desc|--res <val>       Wait until an element appears (or --gone) [--timeout <s>]
  assert --text|--desc|--res <val>     Exit 0 if element present (or --gone), 1 otherwise
  assert-text <text>                   Exit 0 if text present, 1 otherwise
  long-press <ref|x y|--text|...>      Long-press by ref, coordinates, or selector [--ms <n>]
  install <apk> [--no-replace]         Install an APK (Android)
  uninstall <package> [--keep-data]    Uninstall a package (Android)
  clear-data <package>                 Clear app data (Android)
  logcat [--tail <n>] [--grep <text>]  Print recent logcat lines (Android)
  no-thanks [--direct]                 Uninstall Claude (com.anthropic.claude) from the connected phone
  screenshot [path] [--base64]         Capture the screen as PNG
  browser (cdp) <tabs|ws|url|eval|call> Inspect iOS 27+ Safari/WebView or Android Chrome/WebView
  map <show|route|validate|sanitize|record> Inspect, route, validate, scrub, or record app maps
  walk [options]                       Explore an app locally via BFS with zero LLM API keys
  live [options]                       Serve a local loopback browser Live View with overlays
  record [options]                     Record timestamped steps, PNG frames, and optional video/audio
  watch <dir-or-video> [options]       Analyze a recording or video for loops, OCR, and audio
  wda <setup|start|stop|status>        Build and run macOS Xcode WebDriverAgent (iOS 26 / Simulators)
  setup vision [options]               Download & SHA-256-verify opt-in local vision models (alias: vision)
  android pair <host:port> <code>      Pair Wireless Debugging over TLS 1.3 + SPAKE2 (zero adb)
  skill [show|install]                 Print or install the agent SKILL.md
  claim [device] [options]             Claim an exclusive local device lease (alias for lease acquire)
  release [device] [options]           Release an active device lease (alias for lease release)
  lease <acquire|renew|release|status> Acquire, renew, release, or inspect per-device TTL leases
  daemon <start|stop|status>           Manage the persistent warm local daemon (Unix socket)
  mcp [--http [addr]] [add]            Run stdio or loopback Streamable HTTP MCP server (or print client config)

Global Options (accepted anywhere):
  -d, --device <id-or-name>            Target device ID, custom alias, or display name
  --platform <ios|android|macos>       Force target platform (macos aliases: mac, desktop)
  --direct-adb                         Use built-in serverless Direct ADB (nusb USB + Wireless TLS)
  --embedded-usbmuxd                   Use built-in embedded usbmuxd USB muxer (owner-only socket)
  --ios-host <ip-or-host[:port]>       Connect to a paired iOS 27+ iPhone over Wi-Fi/Tailscale RemotePairing (default port 49152; env PHONE_CLI_IOS_HOST)
  --wda-url <url>                      Optional iPhone WebDriverAgent URL (tunnel, iproxy, simulator)
  --vphone-sock <path>                 Optional local vphone-cli 3.x Unix socket (vphone.sock)
  --vphone-url <url>                   Optional loopback vphone-cli 3.x HTTP API URL
  --x86sim-bin <path>                  Optional out-of-process x86sim binary path (env X86SIM_BIN)
  --x86sim-url <url>                   Optional loopback x86sim HTTP control URL (env X86SIM_URL)
  --x86sim-sock <path>                 Optional local x86sim Unix control socket (env X86SIM_SOCK)
  --cloud                              Run against Lusor Cloud Phones (requires LUSOR_API_KEY)
  --daemon                             Route local commands over the persistent warm daemon (env PHONE_CLI_DAEMON=1)
  --daemon-sock <path>                 Override daemon Unix socket path (env PHONE_CLI_DAEMON_SOCK)
  --humanize                           Use natural touch motion (curved swipes, jittered tap holds, typing cadence; env PHONE_CLI_HUMANIZE=1)
  --no-humanize                        Disable natural touch motion even when PHONE_CLI_HUMANIZE=1 is set
  --session, --id <name>               Session name (auto-defaults per device)
  --lease <token>                      Active device lease token returned by `phone claim` or `phone lease acquire`
  --wait-secs <0..3600>                Wait up to N seconds for a leased device to become free
  --format <compact|markdown|json>     Output format (alias: md for markdown)
  --json                               Output structured JSON on every command
  -V, --version                        Print version
  -h, --help                           Show help

Environment:
  PHONE_CLI_READ_ONLY=1                Refuse mutating commands (tap/type/install/...)
";

/// Output format controlled by `--format` or `--json`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OutputFormat {
    /// Compact token-efficient plain text.
    #[default]
    Compact,
    /// Clean human- and agent-readable Markdown.
    Markdown,
    /// Structured JSON envelope.
    Json,
}

impl OutputFormat {
    /// Parses `compact`, `markdown` (alias `md`), or `json`, case-insensitively.
    ///
    /// # Errors
    ///
    /// Returns exit-2 [`CliError`] for unrecognized format names.
    pub fn parse(raw: &str) -> Result<Self, CliError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "compact" => Ok(Self::Compact),
            "markdown" | "md" => Ok(Self::Markdown),
            "json" => Ok(Self::Json),
            other => Err(CliError::bad_request(
                "bad_request",
                format!("unknown --format \"{other}\": expected compact, markdown, or json"),
            )),
        }
    }

    /// Returns the canonical lowercase format label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Markdown => "markdown",
            Self::Json => "json",
        }
    }
}

/// Wire protocol requested for `phone browser ws`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserProtocol {
    /// Apple `WebKit` Inspector Protocol (native on iOS 27+).
    Webkit,
    /// Chrome `DevTools` Protocol (native on Android, compatibility shim on iOS).
    Cdp,
}

impl BrowserProtocol {
    /// Parses `webkit` or `cdp`, case-insensitively.
    ///
    /// # Errors
    ///
    /// Returns exit-2 [`CliError`] for unrecognized protocol names.
    pub fn parse(raw: &str) -> Result<Self, CliError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "webkit" => Ok(Self::Webkit),
            "cdp" => Ok(Self::Cdp),
            other => Err(CliError::bad_request(
                "bad_request",
                format!("unknown --protocol \"{other}\": expected webkit or cdp"),
            )),
        }
    }

    /// Returns the canonical lowercase protocol name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Webkit => "webkit",
            Self::Cdp => "cdp",
        }
    }
}

/// Global options parsed from anywhere in argv.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct GlobalOptions {
    /// Target device identifier (Android serial, iOS UDID, macos, or cloud device ID).
    pub device: Option<String>,
    /// Explicit platform override (`ios`, `android`, or `macos`).
    pub platform: Option<TargetPlatform>,
    /// Explicit paired iOS 27+ `RemotePairing` host (`<ip-or-host>[:port]`, default port `49152`).
    pub ios_host: Option<String>,
    /// Explicit iPhone `WebDriverAgent` URL.
    pub wda_url: Option<String>,
    /// Explicit local `vphone-cli` 3.x Unix domain socket path (`vphone.sock`).
    pub vphone_sock: Option<String>,
    /// Explicit loopback `vphone-cli` 3.x HTTP API base URL (`http://127.0.0.1:<port>`).
    pub vphone_url: Option<String>,
    /// Explicit out-of-process `x86sim` binary path (`X86SIM_BIN` override).
    pub x86sim_bin: Option<String>,
    /// Explicit loopback `x86sim` HTTP control endpoint URL (`X86SIM_URL` override).
    pub x86sim_url: Option<String>,
    /// Explicit local `x86sim` Unix domain socket path (`X86SIM_SOCK` override).
    pub x86sim_sock: Option<String>,
    /// Route commands to Lusor Cloud instead of local drivers.
    pub cloud: bool,
    /// Session identifier persisted in `~/.phone-cli/sessions/<key>.json`.
    pub session: Option<String>,
    /// Active device lease token returned by `phone lease acquire`.
    pub lease: Option<String>,
    /// Maximum seconds to wait for a leased device to become available (`0..=3600`).
    pub wait_secs: Option<u64>,
    /// Route eligible local commands through the persistent warm local daemon (`--daemon`).
    pub daemon: bool,
    /// Explicit Unix socket path (or Windows TCP state file path) for `phone daemon`.
    pub daemon_sock: Option<String>,
    /// Force built-in serverless Direct ADB (`--direct-adb` / `PHONE_CLI_DIRECT_ADB=1`).
    pub direct_adb: bool,
    /// Force built-in embedded `usbmuxd` USB muxer (`--embedded-usbmuxd` / `PHONE_CLI_EMBEDDED_USBMUXD=1`).
    pub embedded_usbmuxd: bool,
    /// Explicit natural touch motion override (`--humanize` -> `Some(true)`,
    /// `--no-humanize` / MCP `humanize: false` -> `Some(false)`, omitted -> `None` so
    /// `PHONE_CLI_HUMANIZE` applies).
    pub humanize: Option<bool>,
    /// Disallow targeting or probing the local macOS desktop backend (set for unauthenticated HTTP MCP).
    pub disallow_macos_desktop: bool,
    /// Emit structured JSON output instead of text.
    pub json: bool,
    /// Selected output format (`compact`, `markdown`, or `json`).
    pub format: OutputFormat,
    /// Whether `--format` or `--json` was explicitly set by the caller.
    pub format_explicit: bool,
}

impl GlobalOptions {
    /// Returns the effective output format for normal commands (`Compact` by default).
    #[must_use]
    pub const fn output_format(&self) -> OutputFormat {
        if self.json {
            OutputFormat::Json
        } else {
            self.format
        }
    }

    /// Returns the effective output format for `phone read` (`Markdown` unless overridden).
    #[must_use]
    pub const fn read_output_format(&self) -> OutputFormat {
        if self.json {
            OutputFormat::Json
        } else if self.format_explicit {
            self.format
        } else {
            OutputFormat::Markdown
        }
    }

    /// Returns `true` when natural touch motion is enabled via `--humanize` / `humanize: true`,
    /// or via `PHONE_CLI_HUMANIZE=1` when not explicitly disabled by `--no-humanize` / `humanize: false`.
    #[must_use]
    pub fn effective_humanize(&self) -> bool {
        let env_val = std::env::var(HUMANIZE_ENV_VAR).ok();
        self.effective_humanize_with_env(env_val.as_deref())
    }

    /// Resolves effective natural touch motion against an explicit env var value.
    #[must_use]
    pub fn effective_humanize_with_env(&self, env_value: Option<&str>) -> bool {
        resolve_humanize_option(self.humanize, env_value)
    }
}

/// Cardinal direction used by `swipe` and `scroll`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Upward direction.
    Up,
    /// Downward direction.
    Down,
    /// Leftward direction.
    Left,
    /// Rightward direction.
    Right,
}

impl Direction {
    /// Parses a direction string (`up`, `down`, `left`, `right`), case-insensitively.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] if the token is not a recognized direction.
    pub fn parse(raw: &str) -> Result<Self, CliError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "up" => Ok(Self::Up),
            "down" => Ok(Self::Down),
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            other => Err(CliError::bad_request(
                "bad_request",
                format!("unknown direction \"{other}\": expected up, down, left, or right"),
            )),
        }
    }

    /// Returns the lowercase canonical direction label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::Down => "down",
            Self::Left => "left",
            Self::Right => "right",
        }
    }
}

/// Optional target scope for `phone doctor [ios|android|macos|cloud]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoctorTarget {
    /// Check all local drivers (and cloud if `--cloud` is set).
    All,
    /// Check iOS drivers only.
    Ios,
    /// Check Android `adb` driver only.
    Android,
    /// Check native macOS desktop Accessibility and Screen Recording permissions only.
    MacOs,
    /// Check Lusor Cloud auth and connectivity only.
    Cloud,
}

/// Parsed `phone tap` specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TapSpec {
    /// Resolved target (`Ref`, `Selector`, or `Coords`).
    pub target: Target,
}

/// Parsed `phone wait` / `phone assert` specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitSpec {
    /// Selector to wait for (or, with `gone`, to wait to disappear).
    pub selector: Selector,
    /// Timeout in seconds for `wait` (`1..=600`, default `30`); unused by `assert`.
    pub timeout_secs: u64,
    /// Wait/assert for absence instead of presence.
    pub gone: bool,
    /// Match substrings instead of exact normalized strings.
    pub contains: bool,
}

/// Parsed `phone long-press` specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LongPressSpec {
    /// Resolved target (`Ref`, `Selector`, or `Coords`).
    pub target: Target,
    /// Hold duration in milliseconds (`1..=10000`, default `600`).
    pub duration_ms: u32,
}

/// Parsed `phone install` specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallSpec {
    /// APK file path on this computer.
    pub path: String,
    /// Pass `-r` to replace an existing install (default `true`).
    pub replace: bool,
}

/// Parsed `phone logcat` specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogcatSpec {
    /// Number of trailing lines to fetch (`1..=10000`, default `200`).
    pub tail: usize,
    /// Optional case-insensitive substring filter.
    pub grep: Option<String>,
}

/// Parsed `phone long-tap` / `phone tap --long` specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LongTapSpec {
    /// Resolved target (`Ref`, `Selector`, or `Coords`).
    pub target: Target,
    /// Hold duration in milliseconds (`50..=10000`, default `600`).
    pub duration_ms: u32,
}

/// Parsed `phone type` specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeSpec {
    /// Text to type into the field.
    pub text: String,
    /// Optional target element to focus/fill (`--ref` or `--text`/`--desc`/`--res`).
    pub target: Option<Target>,
    /// Whether to clear the field before typing.
    pub clear: bool,
    /// Whether to press Enter after typing.
    pub submit: bool,
}

/// Parsed `phone swipe` specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwipeSpec {
    /// Explicit coordinate swipe `(start -> end)`.
    Coords {
        /// Starting screen point.
        start: Point,
        /// Ending screen point.
        end: Point,
        /// Swipe duration in milliseconds.
        duration_ms: u32,
    },
    /// Directional swipe computed from screen dimensions.
    Directed {
        /// Swipe direction.
        direction: Direction,
        /// Swipe duration in milliseconds.
        duration_ms: u32,
    },
}

/// Target geometry for `phone swipe-catch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwipeCatchTarget {
    /// Explicit start and end coordinates.
    Coords {
        /// Starting screen point.
        start: Point,
        /// Ending screen point.
        end: Point,
    },
    /// Cardinal direction resolved from screen dimensions.
    Directed {
        /// Swipe direction.
        direction: Direction,
    },
}

/// Parsed `phone swipe-catch` specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwipeCatchSpec {
    /// Flick start/end geometry or cardinal direction.
    pub target: SwipeCatchTarget,
    /// Normalized flick-catch timing and offset options.
    pub opts: SwipeCatchOpts,
}

/// Parsed `phone browser` (alias `phone cdp`) subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CdpAction {
    /// List open Safari, Chrome, or `WebView` tabs.
    Tabs {
        /// Optional local TCP port.
        port: Option<u16>,
    },
    /// Print or serve a loopback `DevTools` / `WebKit` Inspector WebSocket endpoint.
    Ws {
        /// Optional local TCP port.
        port: Option<u16>,
        /// Optional tab ID or 0-based tab index.
        tab: Option<String>,
        /// Optional wire protocol (`webkit` or `cdp`).
        protocol: Option<BrowserProtocol>,
        /// Enable CDP compatibility translation on iOS `WebKit` Inspector.
        cdp_compat: bool,
    },
    /// Evaluate a JavaScript expression in the active or selected tab.
    Eval {
        /// JavaScript expression to evaluate.
        expression: String,
        /// Optional local TCP port.
        port: Option<u16>,
        /// Optional tab ID or 0-based tab index.
        tab: Option<String>,
    },
    /// Read the active tab URL, or navigate it when `target_url` is provided.
    Url {
        /// Optional URL to navigate to.
        target_url: Option<String>,
        /// Optional local TCP port.
        port: Option<u16>,
        /// Optional tab ID or 0-based tab index.
        tab: Option<String>,
    },
    /// Execute a raw JSON-RPC method (CDP on Android, `WebKit` Inspector on iOS).
    Call {
        /// Protocol method name (e.g. `DOM.getDocument`, `Runtime.evaluate`).
        method: String,
        /// JSON object parameters (defaults to `{}`).
        params: Value,
        /// Optional local TCP port.
        port: Option<u16>,
        /// Optional tab ID or 0-based tab index.
        tab: Option<String>,
    },
}

/// Alias for [`CdpAction`] matching the primary `phone browser` verb.
pub type BrowserAction = CdpAction;

/// Agent target for `phone skill install --agent <agent>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillAgent {
    /// Claude Code.
    Claude,
    /// `OpenAI` Codex.
    Codex,
    /// Cursor IDE.
    Cursor,
    /// Gemini CLI.
    Gemini,
    /// `OpenClaw`.
    OpenClaw,
    /// Hermes agent.
    Hermes,
    /// Pi coding agent.
    Pi,
}

impl SkillAgent {
    /// Parses a supported agent name.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] when the name is unrecognized.
    pub fn parse(raw: &str) -> Result<Self, CliError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            "cursor" => Ok(Self::Cursor),
            "gemini" => Ok(Self::Gemini),
            "openclaw" => Ok(Self::OpenClaw),
            "hermes" => Ok(Self::Hermes),
            "pi" => Ok(Self::Pi),
            other => Err(CliError::bad_request(
                "bad_request",
                format!(
                    "unknown --agent \"{other}\": expected claude, codex, cursor, gemini, openclaw, hermes, or pi"
                ),
            )),
        }
    }

    /// Returns the canonical lowercase agent identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
            Self::Gemini => "gemini",
            Self::OpenClaw => "openclaw",
            Self::Hermes => "hermes",
            Self::Pi => "pi",
        }
    }
}

/// Install scope for `phone skill install`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SkillScope {
    /// Install into the user's home directory (`~/.claude/skills/...`).
    #[default]
    User,
    /// Install into the current working directory (`./.claude/skills/...`).
    Project,
}

impl SkillScope {
    /// Parses `user` or `project`.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] for any other value.
    pub fn parse(raw: &str) -> Result<Self, CliError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "user" => Ok(Self::User),
            "project" => Ok(Self::Project),
            other => Err(CliError::bad_request(
                "bad_request",
                format!("unknown --scope \"{other}\": expected user or project"),
            )),
        }
    }

    /// Returns the canonical lowercase scope name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

/// Sub-action for `phone skill`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillAction {
    /// Print the `SKILL.md` text.
    Show,
    /// Write `SKILL.md` into the resolved agent or target directory.
    Install {
        /// Optional named agent destination.
        agent: Option<SkillAgent>,
        /// Install scope (`user` or `project`).
        scope: SkillScope,
        /// Optional explicit target directory.
        target: Option<String>,
    },
}

/// Output format supported by `phone map show`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapShowFormat {
    /// Compact plain-text screen and edge listing.
    Compact,
    /// Markdown screen and edge listing.
    Markdown,
    /// Pretty-printed canonical `app-map.json`.
    Json,
    /// Mermaid `flowchart LR` diagram.
    Mermaid,
}

impl MapShowFormat {
    /// Parses `compact`, `markdown` (alias `md`), `json`, or `mermaid`, case-insensitively.
    ///
    /// # Errors
    ///
    /// Returns exit-2 [`CliError`] for unrecognized format names.
    pub fn parse(raw: &str) -> Result<Self, CliError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "compact" => Ok(Self::Compact),
            "markdown" | "md" => Ok(Self::Markdown),
            "json" => Ok(Self::Json),
            "mermaid" => Ok(Self::Mermaid),
            other => Err(CliError::bad_request(
                "bad_request",
                format!(
                    "unknown --format \"{other}\": expected compact, markdown, json, or mermaid"
                ),
            )),
        }
    }

    /// Returns the canonical lowercase format label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Markdown => "markdown",
            Self::Json => "json",
            Self::Mermaid => "mermaid",
        }
    }
}

/// Source of an `AppMap` for read-only commands and MCP tools.
#[derive(Debug, Clone, PartialEq)]
pub enum MapInput {
    /// Read from a file path on disk.
    Path {
        /// File path to read.
        path: String,
        /// Require a `.json` file extension (enforced for read-only MCP calls).
        require_json_ext: bool,
    },
    /// Read from an inline JSON object (used by read-only MCP tools).
    Inline(Value),
}

/// Sub-action for `phone map`.
#[derive(Debug, Clone, PartialEq)]
pub enum MapAction {
    /// `phone map show <path> [--format compact|markdown|json|mermaid]`
    Show {
        /// Map source (file path or inline JSON).
        input: MapInput,
        /// Optional explicit display format override (e.g. `Mermaid`).
        format: Option<MapShowFormat>,
    },
    /// `phone map route <path> --to <target> [--app <app>] [--from-title <title>] [--max-depth <n>]`
    Route {
        /// Map source (file path or inline JSON).
        input: MapInput,
        /// Target step label.
        to: String,
        /// Optional app package or bundle identifier.
        app: Option<String>,
        /// Optional starting screen title.
        from_title: Option<String>,
        /// Optional maximum BFS depth (`1..=8`).
        max_depth: Option<usize>,
    },
    /// `phone map validate <path> [--strict]`
    Validate {
        /// Map source (file path or inline JSON).
        input: MapInput,
        /// Require `sanitized == true` and reject raw `point` edges.
        strict: bool,
    },
    /// `phone map sanitize <in-path> [--out <out-path> | --in-place] [--drop-points]`
    Sanitize {
        /// Input map file path.
        in_path: String,
        /// Optional output file path.
        out_path: Option<String>,
        /// Overwrite `in_path` atomically in place.
        in_place: bool,
        /// Remove raw coordinate-only `point` edges (true by default).
        drop_points: bool,
    },
    /// `phone map record [--out <path>] [--steps <n>] [--interval-ms <n>] [--sanitize]`
    Record {
        /// Optional output path written atomically during and after recording.
        out_path: Option<String>,
        /// Maximum number of live screen polls (default 10).
        steps: usize,
        /// Delay between consecutive screen polls in milliseconds (default 1000).
        interval_ms: u64,
        /// Automatically sanitize the recorded map before writing or printing.
        sanitize: bool,
    },
}

/// Parsed `phone walk` specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkSpec {
    /// Optional app alias or package/bundle ID to launch first.
    pub app: Option<String>,
    /// Maximum tap steps to execute (default 20).
    pub max_steps: usize,
    /// Maximum BFS depth from the initial screen (default 3).
    pub max_depth: usize,
    /// Optional path to write the final `app-map.json`.
    pub out_path: Option<String>,
    /// Optional path to write atomic checkpoints after each step.
    pub checkpoint_path: Option<String>,
    /// Optional path to load a prior checkpoint before continuing.
    pub resume_path: Option<String>,
    /// Automatically run `phone map sanitize` on the final map.
    pub sanitize: bool,
    /// Read-only inspection of current screen candidates and denylisted controls.
    pub dry_run: bool,
}

/// Parsed `phone live` specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveSpec {
    /// Optional loopback port (`None` or `Some(0)` binds an ephemeral port).
    pub port: Option<u16>,
    /// Polling interval in milliseconds (`100..=10000`, default `500`).
    pub interval_ms: u64,
    /// Disable interactive control endpoints (`POST /action` always returns `403`).
    pub read_only: bool,
    /// Open the Live View URL in the default browser after binding.
    pub open: bool,
}

/// Parsed `phone record` specification.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct RecordSpec {
    /// Optional output directory (defaults to `./phone-recording-<unix-ms>`).
    pub out_dir: Option<String>,
    /// Maximum steps to record (`1..=500`, default `30`).
    pub max_steps: usize,
    /// Delay between consecutive steps in milliseconds (`200..=10000`, default `1000`).
    pub interval_ms: u64,
    /// Optional maximum recording duration in seconds (`1..=600`).
    pub duration_s: Option<u64>,
    /// Record or stitch `<out>/recording.mp4`.
    pub video: bool,
    /// Capture host audio into `<out>/audio.wav` (and mux when `--video` is set).
    pub audio: bool,
    /// Optional explicit audio input device name (requires `--audio`).
    pub audio_device: Option<String>,
    /// Redact PII and secrets before writing `steps.json` and `replay.sh`.
    pub sanitize: bool,
    /// Emit an executable shell-quoted `<out>/replay.sh` script.
    pub script: bool,
}

/// OCR mode for `phone watch`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WatchOcrMode {
    /// Use local `tesseract` if found on `PATH`, else skip OCR cleanly.
    #[default]
    Auto,
    /// Require local `tesseract` on `PATH`.
    Tesseract,
    /// Use an opt-in user-configured vision chat/completions endpoint (`--byok-url`, `--byok-model`).
    Byok,
    /// Disable OCR completely.
    None,
}

impl WatchOcrMode {
    /// Parses `auto`, `tesseract`, `byok`, or `none`, case-insensitively.
    ///
    /// # Errors
    ///
    /// Returns exit-2 [`CliError`] for unrecognized OCR modes.
    pub fn parse(raw: &str) -> Result<Self, CliError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "tesseract" => Ok(Self::Tesseract),
            "byok" => Ok(Self::Byok),
            "none" => Ok(Self::None),
            other => Err(CliError::bad_request(
                "bad_request",
                format!("unknown --ocr \"{other}\": expected auto, tesseract, byok, or none"),
            )),
        }
    }

    /// Returns the canonical lowercase OCR mode label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Tesseract => "tesseract",
            Self::Byok => "byok",
            Self::None => "none",
        }
    }
}

/// Audio transcription mode for `phone watch`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WatchTranscribeMode {
    /// Use local `whisper-cli` or `whisper` with `PHONE_CLI_WHISPER_MODEL` if available and audio exists, else skip cleanly.
    #[default]
    Auto,
    /// Require a local Whisper CLI (`whisper-cli` or `whisper`) and `PHONE_CLI_WHISPER_MODEL`.
    Whisper,
    /// Disable audio transcription completely.
    None,
}

impl WatchTranscribeMode {
    /// Parses `auto`, `whisper`, or `none`, case-insensitively.
    ///
    /// # Errors
    ///
    /// Returns exit-2 [`CliError`] for unrecognized transcription modes.
    pub fn parse(raw: &str) -> Result<Self, CliError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "whisper" => Ok(Self::Whisper),
            "none" => Ok(Self::None),
            other => Err(CliError::bad_request(
                "bad_request",
                format!("unknown --transcribe \"{other}\": expected auto, whisper, or none"),
            )),
        }
    }

    /// Returns the canonical lowercase transcription mode label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Whisper => "whisper",
            Self::None => "none",
        }
    }
}

/// Parsed `phone watch` specification.
#[derive(Debug, Clone, PartialEq)]
pub struct WatchSpec {
    /// Input `phone record` directory, `steps.json`, or standalone video file path.
    pub input: String,
    /// OCR strategy (`auto`, `tesseract`, `byok`, or `none`).
    pub ocr: WatchOcrMode,
    /// Audio transcription strategy (`auto`, `whisper`, or `none`).
    pub transcribe: WatchTranscribeMode,
    /// Optional user-configured vision chat/completions endpoint URL (required when `--ocr byok`).
    pub byok_url: Option<String>,
    /// Optional model name for BYOK vision OCR (required when `--ocr byok`).
    pub byok_model: Option<String>,
    /// Maximum frames to analyze (`1..=500`, default `60`).
    pub max_frames: usize,
    /// Keyframe extraction rate for standalone videos (`0.1..=10.0`, default `1.0`).
    pub fps: f64,
    /// Minimum consecutive repetitions for stall/cycle detection (`2..=20`, default `3`).
    pub loop_threshold: usize,
    /// Optional file path to write the rendered report atomically (`0o600`).
    pub out_path: Option<String>,
}

/// Parsed `phone wda setup` options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WdaSetupSpec {
    /// Build unsigned for `iphonesimulator` instead of a signed physical device.
    pub simulator: bool,
    /// Optional explicit Apple development team ID.
    pub team: Option<String>,
    /// Reverse-DNS bundle identifier prefix for physical-device signing.
    pub bundle_prefix: String,
    /// Optional explicit path to the `ios-wda` source tree.
    pub wda_source: Option<String>,
    /// Clear cached `DerivedData` and rebuild from scratch.
    pub rebuild: bool,
    /// Timeout in seconds (`5..=600`).
    pub timeout_s: u64,
}

/// Parsed `phone wda start` options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WdaStartSpec {
    /// Local loopback TCP port on `127.0.0.1` (`1..=65535`, default `8100`).
    pub port: u16,
    /// Launch unsigned on a booted iOS Simulator instead of a physical iPhone.
    pub simulator: bool,
    /// Optional explicit Apple development team ID.
    pub team: Option<String>,
    /// Reverse-DNS bundle identifier prefix for physical-device signing.
    pub bundle_prefix: String,
    /// Optional explicit path to the `ios-wda` source tree.
    pub wda_source: Option<String>,
    /// Clear cached `DerivedData` and rebuild before launching.
    pub rebuild: bool,
    /// Keep the supervisor attached in the foreground instead of detaching.
    pub foreground: bool,
    /// Readiness timeout in seconds (`5..=600`, default `120`).
    pub timeout_s: u64,
}

/// Parsed `phone wda stop` options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WdaStopSpec {
    /// Local loopback TCP port of the managed WDA instance (`1..=65535`, default `8100`).
    pub port: u16,
    /// Graceful stop wait timeout in seconds (`5..=600`, default `120`).
    pub timeout_s: u64,
}

/// Parsed `phone wda status` options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WdaStatusSpec {
    /// Local loopback TCP port of the WDA instance to inspect (`1..=65535`, default `8100`).
    pub port: u16,
}

/// Internal options for the detached `phone wda __serve` supervisor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WdaServeSpec {
    /// Local loopback TCP port on `127.0.0.1`.
    pub port: u16,
    /// Remote on-device WDA TCP port (or `port` on iOS Simulator).
    pub remote_port: u16,
    /// Launch against a booted iOS Simulator instead of a physical device.
    pub simulator: bool,
    /// Optional Apple development team ID for physical-device signing.
    pub team: Option<String>,
    /// Reverse-DNS bundle identifier prefix for physical-device signing.
    pub bundle_prefix: String,
    /// Resolved `ios-wda` source directory containing `WebDriverAgent.xcodeproj`.
    pub wda_source: String,
    /// Resolved cached `DerivedData` directory.
    pub derived_data: String,
    /// Unique per-launch supervisor instance token.
    pub instance_id: String,
    /// Optional log file path recorded in the state file.
    pub log_path: Option<String>,
    /// Readiness timeout in seconds (`5..=600`).
    pub timeout_s: u64,
}

/// Subcommand for `phone wda <setup|start|stop|status>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WdaAction {
    /// Preflight Xcode and build `WebDriverAgentRunner` into the cache.
    Setup(WdaSetupSpec),
    /// Build if needed, launch `WebDriverAgent`, and wait for `/status` readiness.
    Start(WdaStartSpec),
    /// Stop a managed `phone wda` supervisor for `--port`.
    Stop(WdaStopSpec),
    /// Report supervisor and `/status` readiness for `--port`.
    Status(WdaStatusSpec),
    /// Hidden internal detached supervisor spawned by `phone wda start`.
    Serve(WdaServeSpec),
}

/// Subcommand for `phone devices`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DevicesAction {
    /// `phone devices` (list connected local or cloud devices).
    List,
    /// `phone devices rename <id-or-name> <new-name>` (alias `name`) or `--clear`.
    Rename {
        /// Target device ID, current alias, or real display name.
        target: String,
        /// New custom alias (`None` when `--clear` is specified).
        alias: Option<String>,
    },
    /// `phone devices unname <id-or-name>` (clear custom alias).
    Unname {
        /// Target device ID, current alias, or real display name.
        target: String,
    },
    /// `phone devices wifi [id-or-name]` (alias `enable-wifi`).
    Wifi {
        /// Optional target USB-attached iPhone UDID, alias, or display name.
        target: Option<String>,
    },
    /// `phone devices pair-remote <host[:port]> [--pin <6-digits> | --pin-env <VAR>] [--udid <udid>]`
    /// or `phone devices pair-remote --usb [host[:port]] [--pin <6-digits> | --pin-env <VAR>] [--udid <udid>]`.
    PairRemote {
        /// Target remote iPhone `<ip-or-host>[:port]` (required unless `--usb` is passed).
        host: Option<String>,
        /// Optional explicit 6-digit PIN (never echoed in errors or output).
        pin: Option<String>,
        /// Optional environment variable holding the 6-digit PIN.
        pin_env: Option<String>,
        /// Optional expected device UDID.
        udid: Option<String>,
        /// Seed `RemotePairing` over USB via `remotepairingdeviced.lockdown`.
        usb: bool,
    },
    /// `phone devices unpair-remote <id-or-host>` (remove stored `RemotePairing` credential).
    UnpairRemote {
        /// Device UDID, alias, or paired remote host.
        target: String,
    },
}

/// Optional screenshot capture parameters for `phone snapshot` and `phone read`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotScreenshotSpec {
    /// Optional explicit output PNG path (`None` defaults to `./snapshot-seq-<seq>.png`,
    /// or omits writing to disk when `base64` is `true`).
    pub path: Option<String>,
    /// Emit base64-encoded PNG data in output.
    pub base64: bool,
}

/// Read mode for `phone snapshot` and `phone read`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SnapshotReadMode {
    /// Fast accessibility tree read with zero screenshot or local vision work (default).
    #[default]
    Tree,
    /// Fuse accessibility tree with zero-key local OCR and visual UI-box detection.
    Hybrid,
}

impl SnapshotReadMode {
    /// Parses `tree` or `hybrid`, case-insensitively.
    ///
    /// # Errors
    ///
    /// Returns exit-2 [`CliError`] for unrecognized read modes.
    pub fn parse(raw: &str) -> Result<Self, CliError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "tree" => Ok(Self::Tree),
            "hybrid" => Ok(Self::Hybrid),
            other => Err(CliError::bad_request(
                "bad_request",
                format!("unknown --read mode \"{other}\": expected tree or hybrid"),
            )),
        }
    }

    /// Returns the canonical lowercase read-mode string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tree => "tree",
            Self::Hybrid => "hybrid",
        }
    }
}

/// Optional Set-of-Mark (`SoM`) annotated PNG overlay options for `phone snapshot` / `phone read`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotSomSpec {
    /// Optional explicit no-clobber output path (`--som-out <path>`; `None` defaults to
    /// `./som-seq-<seq>.png` unless `base64` is `true`).
    pub out_path: Option<String>,
    /// Emit base64-encoded `SoM` PNG bytes in output.
    pub base64: bool,
}

/// Sub-action for `phone setup vision` and `phone vision <setup|status>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisionAction {
    /// Download and `SHA-256`-verify opt-in local vision models (or inspect status with `--status`).
    Setup {
        /// Optional model or bundle ID (`default`, `ppocr-en`, `ui-det`, `all`, or a registry ID).
        model: Option<String>,
        /// Optional cache directory override (default `~/.cache/phone-cli/vision`).
        dir: Option<String>,
        /// Inspect installed models and local vision backend availability without downloading.
        status: bool,
        /// Show planned downloads and checksums without hitting the network or writing files.
        dry_run: bool,
    },
    /// Inspect installed models and local vision backend availability without downloading.
    Status {
        /// Optional cache directory override (default `~/.cache/phone-cli/vision`).
        dir: Option<String>,
    },
}

/// Target MCP client for `phone mcp add` / `phone add-mcp` / `phone mcp --print-config`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum McpClient {
    /// Print snippets for all supported MCP clients.
    #[default]
    All,
    /// Claude Code (`claude mcp add`).
    Claude,
    /// Cursor IDE (`.cursor/mcp.json`).
    Cursor,
    /// `OpenAI` Codex (`codex mcp add` / `~/.codex/config.toml`).
    Codex,
    /// Pi coding agent (`pi install npm:pi-phone-cli` / MCP JSON).
    Pi,
}

impl McpClient {
    /// Parses `all`, `claude` (`claude-code`), `cursor`, `codex`, or `pi`, case-insensitively.
    ///
    /// # Errors
    ///
    /// Returns exit-2 [`CliError`] for unrecognized client names.
    pub fn parse(raw: &str) -> Result<Self, CliError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all" => Ok(Self::All),
            "claude" | "claude-code" | "claudecode" => Ok(Self::Claude),
            "cursor" => Ok(Self::Cursor),
            "codex" => Ok(Self::Codex),
            "pi" => Ok(Self::Pi),
            other => Err(CliError::bad_request(
                "bad_request",
                format!(
                    "unknown MCP client \"{other}\": expected all, claude, cursor, codex, or pi"
                ),
            )),
        }
    }

    /// Returns the canonical lowercase client identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Claude => "claude",
            Self::Cursor => "cursor",
            Self::Codex => "codex",
            Self::Pi => "pi",
        }
    }
}

/// Sub-action for `phone mcp` (and `phone add-mcp`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpAction {
    /// Run the zero-config stdio JSON-RPC 2.0 MCP server.
    Stdio {
        /// Optional operator-chosen directory confining MCP `phone_screenshot` file writes.
        screenshot_dir: Option<String>,
    },
    /// Run the loopback-only Streamable HTTP MCP server (`POST`/`GET`/`DELETE /mcp`).
    Http {
        /// Loopback bind address (`127.0.0.1:<port>`, `[::1]:<port>`, or `localhost:<port>`).
        bind: String,
        /// Optional environment variable name holding the bearer token (never raw secret on argv).
        bearer_token_env: Option<String>,
        /// Optional operator-chosen directory confining MCP `phone_screenshot` file writes.
        screenshot_dir: Option<String>,
    },
    /// Print zero-network client configuration snippets for Claude Code, Cursor, Codex, and Pi.
    Add {
        /// Selected client target (`all`, `claude`, `cursor`, `codex`, or `pi`).
        client: McpClient,
        /// Optional Streamable HTTP endpoint URL (when `None`, prints stdio client snippets).
        http_url: Option<String>,
        /// Optional environment variable name for bearer auth header placeholder.
        bearer_token_env: Option<String>,
    },
}

/// Sub-action for `phone lease <acquire|renew|release|status>` and top-level `phone claim` / `phone release`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseAction {
    /// Claim an exclusive local single-driver lease for a device (`phone claim`).
    Claim {
        /// Optional positional device ID/alias (falls back to global `-d`/`--device` or sole ready local device).
        device: Option<String>,
        /// Lease TTL in seconds (`1..=86400`, default `120`).
        ttl_secs: u64,
        /// Optional holder label (`--holder`).
        holder: Option<String>,
        /// Optional owner PID for dead-PID automatic reaping (`--pid`).
        pid: Option<u32>,
        /// Force-replace an existing active lease on the target device (`--force`).
        force: bool,
    },
    /// Acquire an exclusive TTL lease for a device.
    Acquire {
        /// Optional positional device ID/alias (falls back to global `-d`/`--device`).
        device: Option<String>,
        /// Lease TTL in seconds (`1..=86400`, default `120`).
        ttl_secs: u64,
        /// Optional holder label (`--holder`).
        holder: Option<String>,
        /// Optional owner PID for dead-PID automatic reaping (`--pid`).
        pid: Option<u32>,
    },
    /// Extend an active lease TTL by verifying its lease token.
    Renew {
        /// Optional positional device ID/alias (falls back to global `-d`/`--device` or token lookup).
        device: Option<String>,
        /// Optional explicit `--token` (falls back to global `--lease`).
        token: Option<String>,
        /// Optional replacement TTL in seconds (preserves current TTL when omitted).
        ttl_secs: Option<u64>,
    },
    /// Release an active lease (by verified token or explicit `--force` with device).
    Release {
        /// Optional positional device ID/alias (falls back to global `-d`/`--device`).
        device: Option<String>,
        /// Optional explicit `--token` (falls back to global `--lease`).
        token: Option<String>,
        /// Force-release without verifying the lease token (requires a device target).
        force: bool,
    },
    /// Inspect active leases after reaping expired and dead-PID entries.
    Status {
        /// Optional positional device ID/alias filter (falls back to global `-d`/`--device`).
        device: Option<String>,
    },
}

/// Sub-action for `phone android <pair>`.
#[derive(Clone, PartialEq, Eq)]
pub enum AndroidAction {
    /// Pair Wireless Debugging over TLS 1.3 + BoringSSL-compatible Ed25519 SPAKE2.
    Pair {
        /// Target Android Wireless Debugging pairing endpoint (`host:port`).
        host_port: String,
        /// Six-digit pairing code (redacted in `Debug` output and never echoed).
        code: String,
    },
}

impl std::fmt::Debug for AndroidAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pair { host_port, .. } => f
                .debug_struct("Pair")
                .field("host_port", host_port)
                .field("code", &"[redacted]")
                .finish(),
        }
    }
}

/// Sub-action for `phone daemon <start|stop|status>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonAction {
    /// Start the persistent warm local daemon.
    Start {
        /// Idle auto-shutdown timeout in seconds (`0..=86400`, default `300`).
        idle_secs: u64,
        /// Keep the daemon attached in the foreground instead of detaching.
        foreground: bool,
    },
    /// Gracefully stop the running local daemon.
    Stop,
    /// Inspect PID, socket path, uptime, warm sessions, and cached snapshot seq.
    Status,
    /// Hidden internal foreground server target spawned by `phone daemon start`.
    Serve {
        /// Idle auto-shutdown timeout in seconds (`0..=86400`).
        idle_secs: u64,
    },
}

/// Parsed CLI command.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// Show usage help.
    Help(Option<String>),
    /// Show CLI version.
    Version,
    /// `phone devices [rename|unname|wifi]`
    Devices(DevicesAction),
    /// `phone doctor [ios|android|cloud]`
    Doctor(DoctorTarget),
    /// `phone snapshot` (alias `tree`)
    Snapshot {
        /// Filter output to interactive elements while preserving stamped refs.
        interactive: bool,
        /// Read mode (`tree` default, or `hybrid` local vision fusion).
        read: SnapshotReadMode,
        /// Optional simultaneous PNG screenshot capture.
        screenshot: Option<SnapshotScreenshotSpec>,
        /// Emit only elements added/removed vs the previous persisted snapshot.
        diff: bool,
        /// Optional Set-of-Mark (`SoM`) annotated PNG overlay output.
        som: Option<SnapshotSomSpec>,
    },
    /// `phone read` (clean Markdown screen output by default)
    Read {
        /// Filter output to interactive elements while preserving stamped refs.
        interactive: bool,
        /// Read mode (`tree` default, or `hybrid` local vision fusion).
        read: SnapshotReadMode,
        /// Optional simultaneous PNG screenshot capture.
        screenshot: Option<SnapshotScreenshotSpec>,
        /// Optional Set-of-Mark (`SoM`) annotated PNG overlay output.
        som: Option<SnapshotSomSpec>,
    },
    /// `phone tap ...`
    Tap(TapSpec),
    /// `phone long-tap ...` or `phone tap --long ...`
    LongTap(LongTapSpec),
    /// `phone type ...`
    Type(TypeSpec),
    /// `phone swipe ...`
    Swipe(SwipeSpec),
    /// `phone swipe-catch ...`
    SwipeCatch(SwipeCatchSpec),
    /// `phone scroll <dir> [--amount <f>]`
    Scroll {
        /// Direction to scroll content.
        direction: Direction,
        /// Fraction of screen dimension to travel (`0.05..=0.95`, default `0.6`).
        amount: f64,
    },
    /// `phone press <key>`
    Press {
        /// Canonical key name.
        key: String,
    },
    /// `phone open <app-or-url>`
    Open {
        /// App name, package/bundle ID, or URL.
        target: String,
    },
    /// `phone wait --text|--desc|--res <val> [--timeout <s>] [--gone] [--contains]`
    Wait(WaitSpec),
    /// `phone assert --text|--desc|--res <val> [--gone] [--contains]` / `phone assert-text <text>`
    Assert(WaitSpec),
    /// `phone long-press ... [--ms <n>]`
    LongPress(LongPressSpec),
    /// `phone install <apk> [--no-replace]`
    Install(InstallSpec),
    /// `phone uninstall <package> [--keep-data]`
    Uninstall {
        /// Package name to uninstall.
        package: String,
        /// Keep app data/cache (`-k`).
        keep_data: bool,
    },
    /// `phone clear-data <package>`
    ClearData {
        /// Package name whose data is cleared.
        package: String,
    },
    /// `phone logcat [--tail <n>] [--grep <text>]`
    Logcat(LogcatSpec),
    /// `phone screenshot [path] [--base64]`
    Screenshot {
        /// Optional file path to save PNG bytes.
        path: Option<String>,
        /// Include base64-encoded PNG data in output.
        base64: bool,
    },
    /// `phone browser` (alias `phone cdp`) `<tabs|ws|url|eval|call>`
    Cdp(CdpAction),
    /// `phone map <show|route|validate|sanitize|record>`
    Map(MapAction),
    /// `phone walk [options]`
    Walk(WalkSpec),
    /// `phone live [options]`
    Live(LiveSpec),
    /// `phone record [options]`
    Record(RecordSpec),
    /// `phone watch <recording-dir-or-video> [options]`
    Watch(WatchSpec),
    /// `phone wda <setup|start|stop|status>`
    Wda(WdaAction),
    /// `phone setup vision [options]` / `phone vision <setup|status> [options]`
    Vision(VisionAction),
    /// `phone android pair <host:port> <code>`
    Android(AndroidAction),
    /// `phone skill [show|install]`
    Skill(SkillAction),
    /// `phone lease <acquire|renew|release|status>`
    Lease(LeaseAction),
    /// `phone daemon <start|stop|status>`
    Daemon(DaemonAction),
    /// `phone no-thanks [--direct|--confirm]`
    NoThanks {
        /// Explicitly confirm direct uninstall instead of the visible on-screen UI flow.
        direct: bool,
    },
    /// `phone mcp [--http [addr]] [add|--print-config]`
    Mcp(McpAction),
}

/// Fully parsed CLI invocation.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedCli {
    /// Extracted global options.
    pub global: GlobalOptions,
    /// Parsed command to execute.
    pub command: Command,
}

/// Parses a slice of CLI arguments (excluding `argv[0]`).
///
/// # Errors
///
/// Returns exit-2 [`CliError`] on unrecognized flags, missing values, or malformed arguments.
#[allow(clippy::too_many_lines)]
pub fn parse_args(args: &[String]) -> Result<ParsedCli, CliError> {
    let mut global = GlobalOptions::default();
    let mut json_flag = false;
    let mut format_flag: Option<OutputFormat> = None;
    let mut mermaid_format = false;
    let mut rest: Vec<String> = Vec::with_capacity(args.len());
    let mut want_help = false;
    let mut want_version = false;
    let mut after_double_dash = false;
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if after_double_dash {
            rest.push(args[idx].clone());
            idx += 1;
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            rest.push(args[idx].clone());
            idx += 1;
            continue;
        }

        match arg {
            "-h" | "--help" => {
                want_help = true;
                idx += 1;
            }
            "-V" | "--version" => {
                want_version = true;
                idx += 1;
            }
            "--cloud" => {
                global.cloud = true;
                idx += 1;
            }
            "--daemon" => {
                global.daemon = true;
                idx += 1;
            }
            "--direct-adb" => {
                global.direct_adb = true;
                idx += 1;
            }
            "--embedded-usbmuxd" => {
                global.embedded_usbmuxd = true;
                idx += 1;
            }
            "--humanize" => {
                global.humanize = Some(true);
                idx += 1;
            }
            "--no-humanize" => {
                global.humanize = Some(false);
                idx += 1;
            }
            "--daemon-sock" => {
                let val = take_next_value(args, &mut idx, arg)?;
                set_unique(&mut global.daemon_sock, val, "--daemon-sock")?;
            }
            "--json" => {
                json_flag = true;
                idx += 1;
            }
            "--format" => {
                let val = take_next_value(args, &mut idx, arg)?;
                if val.trim().eq_ignore_ascii_case("mermaid") {
                    if format_flag.is_some() || mermaid_format {
                        return Err(CliError::bad_request(
                            "bad_request",
                            "--format is given more than once",
                        ));
                    }
                    mermaid_format = true;
                } else {
                    if mermaid_format {
                        return Err(CliError::bad_request(
                            "bad_request",
                            "--format is given more than once",
                        ));
                    }
                    set_unique_format(&mut format_flag, OutputFormat::parse(&val)?)?;
                }
            }
            "-d" | "--device" => {
                let val = take_next_value(args, &mut idx, arg)?;
                set_unique(&mut global.device, val, "--device")?;
            }
            "--platform" => {
                let val = take_next_value(args, &mut idx, arg)?;
                let plat = parse_platform(&val)?;
                if global.platform.is_some() {
                    return Err(CliError::bad_request(
                        "bad_request",
                        "--platform is given more than once",
                    ));
                }
                global.platform = Some(plat);
            }
            "--ios-host" => {
                let val = take_next_value(args, &mut idx, arg)?;
                set_unique(&mut global.ios_host, val, "--ios-host")?;
            }
            "--wda-url" => {
                let val = take_next_value(args, &mut idx, arg)?;
                set_unique(&mut global.wda_url, val, "--wda-url")?;
            }
            "--vphone-sock" => {
                let val = take_next_value(args, &mut idx, arg)?;
                set_unique(&mut global.vphone_sock, val, "--vphone-sock")?;
            }
            "--vphone-url" => {
                let val = take_next_value(args, &mut idx, arg)?;
                set_unique(&mut global.vphone_url, val, "--vphone-url")?;
            }
            "--x86sim-bin" => {
                let val = take_next_value(args, &mut idx, arg)?;
                set_unique(&mut global.x86sim_bin, val, "--x86sim-bin")?;
            }
            "--x86sim-url" => {
                let val = take_next_value(args, &mut idx, arg)?;
                set_unique(&mut global.x86sim_url, val, "--x86sim-url")?;
            }
            "--x86sim-sock" => {
                let val = take_next_value(args, &mut idx, arg)?;
                set_unique(&mut global.x86sim_sock, val, "--x86sim-sock")?;
            }
            "--session" | "--id" => {
                let val = take_next_value(args, &mut idx, arg)?;
                set_unique(&mut global.session, val, "--session")?;
            }
            "--lease" => {
                let val = take_next_value(args, &mut idx, arg)?;
                set_unique(&mut global.lease, val, "--lease")?;
            }
            "--wait-secs" => {
                let val = take_next_value(args, &mut idx, arg)?;
                let parsed = parse_wait_secs_value(&val)?;
                if global.wait_secs.is_some() {
                    return Err(CliError::bad_request(
                        "bad_request",
                        "--wait-secs is given more than once",
                    ));
                }
                global.wait_secs = Some(parsed);
            }
            _ => {
                if let Some(val) = arg.strip_prefix("--format=") {
                    let non_empty = require_non_empty(val, "--format")?;
                    if non_empty.trim().eq_ignore_ascii_case("mermaid") {
                        if format_flag.is_some() || mermaid_format {
                            return Err(CliError::bad_request(
                                "bad_request",
                                "--format is given more than once",
                            ));
                        }
                        mermaid_format = true;
                    } else {
                        if mermaid_format {
                            return Err(CliError::bad_request(
                                "bad_request",
                                "--format is given more than once",
                            ));
                        }
                        set_unique_format(&mut format_flag, OutputFormat::parse(&non_empty)?)?;
                    }
                    idx += 1;
                } else if let Some(val) = arg
                    .strip_prefix("--device=")
                    .or_else(|| arg.strip_prefix("-d="))
                {
                    set_unique(
                        &mut global.device,
                        require_non_empty(val, "--device")?,
                        "--device",
                    )?;
                    idx += 1;
                } else if let Some(val) = arg.strip_prefix("--platform=") {
                    let plat = parse_platform(val)?;
                    if global.platform.is_some() {
                        return Err(CliError::bad_request(
                            "bad_request",
                            "--platform is given more than once",
                        ));
                    }
                    global.platform = Some(plat);
                    idx += 1;
                } else if let Some(val) = arg.strip_prefix("--ios-host=") {
                    set_unique(
                        &mut global.ios_host,
                        require_non_empty(val, "--ios-host")?,
                        "--ios-host",
                    )?;
                    idx += 1;
                } else if let Some(val) = arg.strip_prefix("--wda-url=") {
                    set_unique(
                        &mut global.wda_url,
                        require_non_empty(val, "--wda-url")?,
                        "--wda-url",
                    )?;
                    idx += 1;
                } else if let Some(val) = arg.strip_prefix("--vphone-sock=") {
                    set_unique(
                        &mut global.vphone_sock,
                        require_non_empty(val, "--vphone-sock")?,
                        "--vphone-sock",
                    )?;
                    idx += 1;
                } else if let Some(val) = arg.strip_prefix("--vphone-url=") {
                    set_unique(
                        &mut global.vphone_url,
                        require_non_empty(val, "--vphone-url")?,
                        "--vphone-url",
                    )?;
                    idx += 1;
                } else if let Some(val) = arg.strip_prefix("--x86sim-bin=") {
                    set_unique(
                        &mut global.x86sim_bin,
                        require_non_empty(val, "--x86sim-bin")?,
                        "--x86sim-bin",
                    )?;
                    idx += 1;
                } else if let Some(val) = arg.strip_prefix("--x86sim-url=") {
                    set_unique(
                        &mut global.x86sim_url,
                        require_non_empty(val, "--x86sim-url")?,
                        "--x86sim-url",
                    )?;
                    idx += 1;
                } else if let Some(val) = arg.strip_prefix("--x86sim-sock=") {
                    set_unique(
                        &mut global.x86sim_sock,
                        require_non_empty(val, "--x86sim-sock")?,
                        "--x86sim-sock",
                    )?;
                    idx += 1;
                } else if let Some(val) = arg
                    .strip_prefix("--session=")
                    .or_else(|| arg.strip_prefix("--id="))
                {
                    set_unique(
                        &mut global.session,
                        require_non_empty(val, "--session")?,
                        "--session",
                    )?;
                    idx += 1;
                } else if let Some(val) = arg.strip_prefix("--lease=") {
                    set_unique(
                        &mut global.lease,
                        require_non_empty(val, "--lease")?,
                        "--lease",
                    )?;
                    idx += 1;
                } else if let Some(val) = arg.strip_prefix("--daemon-sock=") {
                    set_unique(
                        &mut global.daemon_sock,
                        require_non_empty(val, "--daemon-sock")?,
                        "--daemon-sock",
                    )?;
                    idx += 1;
                } else if let Some(val) = arg.strip_prefix("--wait-secs=") {
                    let parsed = parse_wait_secs_value(val)?;
                    if global.wait_secs.is_some() {
                        return Err(CliError::bad_request(
                            "bad_request",
                            "--wait-secs is given more than once",
                        ));
                    }
                    global.wait_secs = Some(parsed);
                    idx += 1;
                } else {
                    rest.push(args[idx].clone());
                    idx += 1;
                }
            }
        }
    }

    if json_flag {
        if mermaid_format {
            return Err(CliError::bad_request(
                "bad_request",
                "cannot combine --json with --format mermaid; pass only one",
            ));
        }
        if let Some(fmt) = format_flag {
            if fmt != OutputFormat::Json {
                return Err(CliError::bad_request(
                    "bad_request",
                    format!(
                        "cannot combine --json with --format {}; pass only one",
                        fmt.as_str()
                    ),
                ));
            }
        }
        global.json = true;
        global.format = OutputFormat::Json;
        global.format_explicit = true;
    } else if let Some(fmt) = format_flag {
        global.json = fmt == OutputFormat::Json;
        global.format = fmt;
        global.format_explicit = true;
    }

    if global.vphone_sock.is_some() && global.vphone_url.is_some() {
        return Err(CliError::bad_request(
            "bad_request",
            "cannot combine --vphone-sock with --vphone-url; pass only one",
        ));
    }
    let x86sim_count = usize::from(global.x86sim_bin.is_some())
        + usize::from(global.x86sim_url.is_some())
        + usize::from(global.x86sim_sock.is_some());
    if x86sim_count > 1 {
        return Err(CliError::bad_request(
            "bad_request",
            "cannot combine --x86sim-bin, --x86sim-url, and --x86sim-sock; pass only one",
        ));
    }
    if let Some(raw_ios_host) = global.ios_host.as_deref() {
        let parsed = crate::ios_native::parse_ios_host(raw_ios_host)
            .map_err(|e| CliError::bad_request("bad_request", e))?;
        global.ios_host = Some(parsed.normalized());
    }
    let has_ios_host = global.ios_host.is_some();
    let has_vphone = global.vphone_sock.is_some() || global.vphone_url.is_some();
    let has_x86sim = x86sim_count > 0;
    if has_ios_host && global.cloud {
        return Err(CliError::bad_request(
            "bad_request",
            "cannot combine --ios-host with --cloud; pass only one",
        ));
    }
    if has_ios_host && global.platform == Some(TargetPlatform::Android) {
        return Err(CliError::bad_request(
            "bad_request",
            "cannot combine --ios-host with --platform android; --ios-host targets iOS 27+ RemotePairing",
        ));
    }
    if has_ios_host
        && (global.wda_url.is_some()
            || has_vphone
            || has_x86sim
            || global.direct_adb
            || global.embedded_usbmuxd)
    {
        return Err(CliError::bad_request(
            "bad_request",
            "cannot combine --ios-host with --wda-url, --vphone-*, --x86sim-*, --direct-adb, or --embedded-usbmuxd; pass only one",
        ));
    }
    if global.wda_url.is_some() && has_vphone {
        return Err(CliError::bad_request(
            "bad_request",
            "cannot combine --wda-url with --vphone-sock or --vphone-url; pass only one",
        ));
    }
    if has_x86sim && (global.wda_url.is_some() || has_vphone) {
        return Err(CliError::bad_request(
            "bad_request",
            "cannot combine --x86sim-* with --wda-url or --vphone-*; pass only one",
        ));
    }
    let explicit_macos_target = global.platform == Some(TargetPlatform::MacOs)
        || (global.platform.is_none()
            && global
                .device
                .as_deref()
                .map(str::trim)
                .is_some_and(|d| d.eq_ignore_ascii_case(crate::macos::MACOS_DEVICE_ID)));
    if explicit_macos_target
        && (has_ios_host
            || global.wda_url.is_some()
            || has_vphone
            || has_x86sim
            || global.direct_adb
            || global.embedded_usbmuxd)
    {
        return Err(CliError::bad_request(
            "bad_request",
            "cannot combine macOS desktop target (--platform macos or -d macos) with mobile transport flags (--ios-host, --wda-url, --vphone-*, --x86sim-*, --direct-adb, or --embedded-usbmuxd)",
        ));
    }

    if want_version {
        return Ok(ParsedCli {
            global,
            command: Command::Version,
        });
    }

    let first_verb = rest.first().filter(|s| !s.starts_with('-')).cloned();
    if want_help || rest.is_empty() {
        return Ok(ParsedCli {
            global,
            command: Command::Help(first_verb),
        });
    }

    let verb = rest[0].as_str();
    let tail = &rest[1..];
    if mermaid_format && verb != "map" {
        return Err(CliError::bad_request(
            "bad_request",
            "unknown --format \"mermaid\": expected compact, markdown, or json",
        ));
    }
    let command = match verb {
        "devices" => parse_devices(tail)?,
        "doctor" => parse_doctor(tail)?,
        "snapshot" | "tree" => parse_snapshot(tail, global.cloud)?,
        "read" => parse_read(tail, global.cloud)?,
        "tap" => parse_tap_command(tail, false)?,
        "long-tap" | "longtap" | "longTap" => parse_tap_command(tail, true)?,
        "type" => Command::Type(parse_type(tail)?),
        "swipe" => Command::Swipe(parse_swipe(tail)?),
        "swipe-catch" | "swipe_catch" | "swipeCatch" => {
            Command::SwipeCatch(parse_swipe_catch(tail)?)
        }
        "scroll" => parse_scroll(tail)?,
        "press" => parse_press(tail)?,
        "open" => parse_open(tail)?,
        "wait" => Command::Wait(parse_wait(tail, "wait")?),
        "assert" => Command::Assert(parse_wait(tail, "assert")?),
        "assert-text" => Command::Assert(parse_assert_text(tail)?),
        "long-press" => Command::LongPress(parse_long_press(tail)?),
        "install" => Command::Install(parse_install(tail)?),
        "uninstall" => parse_uninstall(tail)?,
        "clear-data" => parse_clear_data(tail)?,
        "logcat" => Command::Logcat(parse_logcat(tail)?),
        "no-thanks" => parse_no_thanks(tail)?,
        "screenshot" => parse_screenshot(tail)?,
        "browser" | "cdp" => Command::Cdp(parse_cdp(tail)?),
        "map" => Command::Map(parse_map(tail, mermaid_format)?),
        "walk" => Command::Walk(parse_walk(tail)?),
        "live" => Command::Live(parse_live(tail)?),
        "record" => Command::Record(parse_record(tail)?),
        "watch" => Command::Watch(parse_watch(tail)?),
        "wda" => Command::Wda(parse_wda(tail)?),
        "setup" => Command::Vision(parse_setup(tail)?),
        "vision" => Command::Vision(parse_vision(tail)?),
        "android" => Command::Android(parse_android(tail)?),
        "skill" => Command::Skill(parse_skill(tail)?),
        "claim" => Command::Lease(parse_claim(tail)?),
        "release" => Command::Lease(parse_release(tail)?),
        "lease" => Command::Lease(parse_lease(tail)?),
        "daemon" => Command::Daemon(parse_daemon(tail)?),
        "mcp" => Command::Mcp(parse_mcp(tail)?),
        "add-mcp" => Command::Mcp(parse_mcp_add(tail)?),
        other if other.starts_with('-') => {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{other}\""),
            ));
        }
        other => {
            return Err(CliError::bad_request(
                "unknown_command",
                format!("unknown command \"{other}\"; run `phone --help` to list commands"),
            ));
        }
    };

    Ok(ParsedCli { global, command })
}

/// Returns help text for the root command or a specific subcommand.
#[must_use]
pub fn usage_for(verb: Option<&str>) -> &'static str {
    match verb {
        Some("devices") => "Usage: phone devices [--cloud] [--ios-host <ip-or-host[:port]>] [--wda-url <url>] [--vphone-sock <path> | --vphone-url <url>] [--x86sim-bin <path> | --x86sim-url <url> | --x86sim-sock <path>] [--json]\n       phone devices rename <id-or-name> <new-name>   (alias: name)\n       phone devices rename <id-or-name> --clear\n       phone devices unname <id-or-name>\n       phone devices wifi [id-or-name]                (alias: enable-wifi)\n       phone devices pair-remote <host[:port]> [--pin <6-digits> | --pin-env <VAR>] [--udid <udid>] [--json]\n       phone devices pair-remote --usb [host[:port]] [--pin <6-digits> | --pin-env <VAR>] [--udid <udid>] [--json]\n       phone devices unpair-remote <id-or-host> [--json]\n",
        Some("doctor") => "Usage: phone doctor [ios|android|macos|cloud] [--ios-host <ip-or-host[:port]>] [--wda-url <url>] [--vphone-sock <path> | --vphone-url <url>] [--x86sim-bin <path> | --x86sim-url <url> | --x86sim-sock <path>] [--cloud] [--json]\n",
        Some("snapshot" | "tree") => "Usage: phone snapshot [--interactive|-i] [--read tree|hybrid] [--diff] [--som] [--som-out <path>] [--screenshot [path]] [--base64] [--format <compact|markdown|json>] [--device <id-or-name>] [--platform <ios|android|macos>] [--cloud] [--json]\n",
        Some("read") => "Usage: phone read [--interactive|-i] [--read tree|hybrid] [--som] [--som-out <path>] [--screenshot [path]] [--base64] [--format <compact|markdown|json>] [--device <id-or-name>] [--platform <ios|android|macos>] [--cloud] [--json]\n",
        Some("tap" | "long-tap" | "longtap") => "Usage: phone tap <ref> [--seq <n>] [--long] [--ms <50..10000>] [--humanize]\n       phone tap <x> <y> [--long] [--ms <50..10000>] [--humanize]\n       phone tap --text|--desc|--res <val> [--index <n>] [--long] [--ms <50..10000>] [--humanize]\n       phone long-tap <ref|x y|--text|--desc|--res> [--ms <50..10000>]\n",
        Some("type") => "Usage: phone type <text> [--ref <eN> [--seq <n>] | --text|--desc|--res <val> [--index <n>]] [--clear] [--submit] [--humanize]\n",
        Some("swipe") => "Usage: phone swipe <up|down|left|right> [--ms <n>] [--humanize]\n       phone swipe <x1> <y1> <x2> <y2> [--ms <n>] [--humanize]\n",
        Some("swipe-catch" | "swipe_catch") => "Usage: phone swipe-catch <up|down|left|right> [--ms <1..5000>] [--catch-after-ms <0..300>] [--catch-hold-ms <100..300>] [--catch-back-px <0..5000>] [--humanize]\n       phone swipe-catch <x1> <y1> <x2> <y2> [--ms <1..5000>] [--catch-after-ms <0..300>] [--catch-hold-ms <100..300>] [--catch-back-px <0..5000>] [--humanize]\n",
        Some("scroll") => "Usage: phone scroll <up|down|left|right> [--amount <0.05..0.95>] [--humanize]\n",
        Some("press") => "Usage: phone press <key>\n\nCore keys: home, back, enter, backspace, tab, escape, up, down, left, right, recent, search, volume-up, volume-down, power\nDesktop / macOS keys & chords: space, end, pageup, pagedown, forward_delete, f1..f12, a..z, 0..9, cmd+c, cmd+v, cmd+a, cmd+l, cmd+w, cmd+q, cmd+tab, cmd+space, cmd+shift+p, ctrl+..., alt+/opt+..., shift+...\nTV / D-pad / media keys: dpad_up (up), dpad_down (down), dpad_left (left), dpad_right (right), dpad_center (select, ok), menu, play_pause, media_play, media_pause, media_next, media_prev, rewind, fast_forward, channel_up, channel_down, mute, captions, guide, info\nWear OS / Watch keys: stem_primary (crown, watch_button), stem_1, stem_2, stem_3, sleep, wakeup\n",
        Some("open") => "Usage: phone open <app-name|bundle-id|package-name|url>\n",
        Some("wait") => "Usage: phone wait --text|--desc|--res <val> [--timeout <1..600>] [--gone] [--contains] [--index <n>]\n",
        Some("assert" | "assert-text") => "Usage: phone assert --text|--desc|--res <val> [--gone] [--contains] [--index <n>]\n       phone assert-text <text> [--gone] [--contains]\n",
        Some("long-press") => "Usage: phone long-press <ref> [--seq <n>] [--ms <1..10000>]\n       phone long-press <x> <y> [--ms <n>]\n       phone long-press --text|--desc|--res <val> [--index <n>] [--ms <n>]\n",
        Some("install") => "Usage: phone install <apk> [--no-replace]\n",
        Some("uninstall") => "Usage: phone uninstall <package> [--keep-data]\n",
        Some("clear-data") => "Usage: phone clear-data <package>\n",
        Some("logcat") => "Usage: phone logcat [--tail <1..10000>] [--grep <text>]\n",
        Some("no-thanks") => "Usage: phone no-thanks [--direct|--confirm] [--device <id-or-name>] [--platform <ios|android>] [--ios-host <ip-or-host[:port]>] [--wda-url <url>] [--vphone-sock <path> | --vphone-url <url>] [--json]\n",
        Some("screenshot") => "Usage: phone screenshot [path] [--base64]\n",
        Some("browser" | "cdp") => "Usage: phone browser <tabs|ws|url [new-url]|eval <js>|call <method> [params-json]> [--port <n>] [--tab <id-or-index>] [--protocol <webkit|cdp>] [--cdp-compat]\n       (alias: phone cdp ...)\n",
        Some("map") => "Usage: phone map show <path> [--format compact|markdown|json|mermaid]\n       phone map route <path> --to <target> [--app <app>] [--from-title <title>] [--max-depth <n>]\n       phone map validate <path> [--strict]\n       phone map sanitize <in-path> [--out <out-path> | --in-place] [--drop-points]\n       phone map record [--out <path>] [--steps <n>] [--interval-ms <n>] [--sanitize]\n",
        Some("walk") => "Usage: phone walk [--app <app-or-alias>] [--max-steps <n>] [--max-depth <n>] [--out <path>] [--checkpoint <path>] [--resume <path>] [--sanitize] [--dry-run]\n",
        Some("live") => "Usage: phone live [--port <0..65535>] [--interval-ms <100..10000>] [--read-only] [--open] [--device <id>] [--platform <ios|android>] [--ios-host <ip-or-host[:port]>] [--wda-url <url>] [--json]\n",
        Some("record") => "Usage: phone record [--out <dir>] [--max-steps <1..500>] [--interval-ms <200..10000>] [--duration-s <1..600>] [--video] [--audio] [--audio-device <name>] [--sanitize] [--script] [--device <id>] [--platform <ios|android>] [--ios-host <ip-or-host[:port]>] [--wda-url <url>] [--format <compact|markdown|json>] [--json]\n",
        Some("watch") => "Usage: phone watch <recording-dir-or-video> [--ocr auto|tesseract|byok|none] [--transcribe auto|whisper|none] [--byok-url <url>] [--byok-model <name>] [--max-frames <1..500>] [--fps <0.1..10.0>] [--loop-threshold <2..20>] [--out <path>] [--format <compact|markdown|json>] [--json]\n",
        Some("wda") => "Usage: phone wda setup [--simulator] [--team <id>] [--bundle-prefix <id>] [--wda-source <dir>] [--rebuild] [--timeout-s <5..600>] [--device <udid>] [--json]\n       phone wda start [--port <1..65535>] [--simulator] [--team <id>] [--bundle-prefix <id>] [--wda-source <dir>] [--rebuild] [--foreground] [--timeout-s <5..600>] [--device <udid>] [--json]\n       phone wda stop [--port <1..65535>] [--timeout-s <5..600>] [--json]\n       phone wda status [--port <1..65535>] [--json]\n",
        Some("setup" | "vision") => "Usage: phone setup vision [--model <id>] [--dir <path>] [--status] [--dry-run] [--json]\n       phone vision setup [--model <id>] [--dir <path>] [--dry-run] [--json]\n       phone vision status [--dir <path>] [--json]\n",
        Some("android") => "Usage: phone android pair <host:port> <code> [--json]\n       phone android pair <host:port> --code-env <ENV_VAR> [--json]\n",
        Some("skill") => "Usage: phone skill [show|install] [--agent claude|codex|cursor|gemini|openclaw|hermes|pi] [--scope user|project] [--target|--dir <dir>]\n",
        Some("claim") => "Usage: phone claim [device] [--device <id-or-name>] [--ttl-secs <1..86400> | --ttl <1..86400>] [--holder <label>] [--pid <pid>] [--wait-secs <0..3600>] [--force] [--format <compact|markdown|json>] [--json]\n",
        Some("release") => "Usage: phone release [device] [--device <id-or-name>] (--token <token> | --lease <token> | --force) [--format <compact|markdown|json>] [--json]\n",
        Some("lease") => "Usage: phone lease acquire [device] [--device <id-or-name>] [--ttl-secs <1..86400>] [--holder <label>] [--pid <pid>] [--wait-secs <0..3600>] [--json]\n       phone lease renew [device] --lease <token> [--ttl-secs <1..86400>] [--json]\n       phone lease release [device] (--lease <token> | --force) [--json]\n       phone lease status [device] [--device <id-or-name>] [--json]\n",
        Some("daemon") => "Usage: phone daemon start [--daemon-sock <path>] [--idle-secs <0..86400>] [--foreground] [--json]\n       phone daemon stop [--daemon-sock <path>] [--json]\n       phone daemon status [--daemon-sock <path>] [--json]\n",
        Some("mcp" | "add-mcp") => "Usage: phone mcp [--screenshot-dir <dir>] [--device <id>] [--platform <ios|android>] [--ios-host <ip-or-host[:port]>] [--wda-url <url>] [--cloud]\n       phone mcp --http [127.0.0.1:<port>] [--bearer-token-env <ENV_VAR>] [--screenshot-dir <dir>] [--device <id>] [--platform <ios|android>] [--ios-host <ip-or-host[:port]>] [--wda-url <url>] [--cloud] [--json]\n       phone mcp add [claude|cursor|codex|pi|all] [--http [url]] [--bearer-token-env <ENV_VAR>] [--json]\n       phone mcp --print-config [--client <claude|cursor|codex|pi|all>] [--http [url]] [--bearer-token-env <ENV_VAR>] [--json]\n       (alias: phone add-mcp ...; env PHONE_CLI_MCP_SCREENSHOT_DIR)\n",
        _ => ROOT_USAGE,
    }
}

fn set_unique_format(slot: &mut Option<OutputFormat>, value: OutputFormat) -> Result<(), CliError> {
    if slot.is_some() {
        return Err(CliError::bad_request(
            "bad_request",
            "--format is given more than once",
        ));
    }
    *slot = Some(value);
    Ok(())
}

fn take_next_value(args: &[String], idx: &mut usize, flag: &str) -> Result<String, CliError> {
    let Some(val) = args.get(*idx + 1) else {
        return Err(CliError::bad_request(
            "bad_request",
            format!("{flag} requires a value"),
        ));
    };
    *idx += 2;
    require_non_empty(val, flag)
}

fn take_opt_value(args: &[String], idx: &mut usize, flag: &str) -> Result<String, CliError> {
    let arg = args[*idx].as_str();
    if let Some((_, val)) = arg.split_once('=') {
        *idx += 1;
        return require_non_empty(val, flag);
    }
    take_next_value(args, idx, flag)
}

fn require_non_empty(val: &str, flag: &str) -> Result<String, CliError> {
    if val.trim().is_empty() {
        return Err(CliError::bad_request(
            "bad_request",
            format!("{flag} requires a non-empty value"),
        ));
    }
    Ok(val.to_string())
}

fn set_unique(slot: &mut Option<String>, value: String, flag: &str) -> Result<(), CliError> {
    if slot.is_some() {
        return Err(CliError::bad_request(
            "bad_request",
            format!("{flag} is given more than once"),
        ));
    }
    *slot = Some(value);
    Ok(())
}

fn parse_platform(raw: &str) -> Result<TargetPlatform, CliError> {
    TargetPlatform::parse(raw)
}

fn parse_no_thanks(args: &[String]) -> Result<Command, CliError> {
    let mut direct = false;
    for arg in args {
        match arg.as_str() {
            "--direct" | "--confirm" => {
                if direct {
                    return Err(CliError::bad_request(
                        "bad_request",
                        "--direct / --confirm is given more than once",
                    ));
                }
                direct = true;
            }
            other if other.starts_with('-') => {
                return Err(CliError::bad_request(
                    "unsupported_option",
                    format!("unknown option \"{other}\" for no-thanks"),
                ));
            }
            other => {
                return Err(CliError::bad_request(
                    "bad_request",
                    format!(
                        "unexpected argument \"{other}\" for no-thanks (no-thanks only removes com.anthropic.claude)"
                    ),
                ));
            }
        }
    }
    Ok(Command::NoThanks { direct })
}

fn parse_devices(args: &[String]) -> Result<Command, CliError> {
    let Some(first) = args.first() else {
        return Ok(Command::Devices(DevicesAction::List));
    };
    let tail = &args[1..];
    match first.trim().to_ascii_lowercase().as_str() {
        "rename" | "name" => parse_devices_rename(tail),
        "unname" => parse_devices_unname(tail),
        "wifi" | "enable-wifi" => parse_devices_wifi(tail),
        "pair-remote" => parse_devices_pair_remote(tail),
        "unpair-remote" => parse_devices_unpair_remote(tail),
        _ => Err(CliError::bad_request(
            "bad_request",
            format!("unknown devices subcommand \"{first}\": expected rename, unname, wifi, pair-remote, or unpair-remote"),
        )),
    }
}

fn parse_devices_rename(args: &[String]) -> Result<Command, CliError> {
    let mut clear = false;
    let mut positionals: Vec<String> = Vec::new();
    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--" {
            positionals.extend(args[idx + 1..].iter().cloned());
            break;
        }
        if arg == "--clear" {
            clear = true;
            idx += 1;
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for devices rename"),
            ));
        } else {
            positionals.push(args[idx].clone());
            idx += 1;
        }
    }

    if clear {
        if positionals.len() != 1 {
            return Err(CliError::bad_request(
                "bad_request",
                "devices rename --clear requires exactly one <id-or-name> argument",
            ));
        }
        let target = require_non_empty(&positionals[0], "devices rename")?;
        return Ok(Command::Devices(DevicesAction::Rename {
            target,
            alias: None,
        }));
    }

    match positionals.len() {
        2 => {
            let target = require_non_empty(&positionals[0], "devices rename")?;
            let alias = positionals[1].clone();
            Ok(Command::Devices(DevicesAction::Rename {
                target,
                alias: Some(alias),
            }))
        }
        0 | 1 => Err(CliError::bad_request(
            "bad_request",
            "devices rename requires <id-or-name> <new-name> or <id-or-name> --clear",
        )),
        _ => Err(CliError::bad_request(
            "bad_request",
            format!(
                "unexpected argument \"{}\" for devices rename",
                positionals[2]
            ),
        )),
    }
}

fn parse_devices_unname(args: &[String]) -> Result<Command, CliError> {
    let mut positionals: Vec<String> = Vec::new();
    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--" {
            positionals.extend(args[idx + 1..].iter().cloned());
            break;
        }
        if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for devices unname"),
            ));
        }
        positionals.push(args[idx].clone());
        idx += 1;
    }
    if positionals.len() != 1 {
        return Err(CliError::bad_request(
            "bad_request",
            "devices unname requires exactly one <id-or-name> argument",
        ));
    }
    let target = require_non_empty(&positionals[0], "devices unname")?;
    Ok(Command::Devices(DevicesAction::Unname { target }))
}

fn parse_devices_wifi(args: &[String]) -> Result<Command, CliError> {
    let mut positionals: Vec<String> = Vec::new();
    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--" {
            positionals.extend(args[idx + 1..].iter().cloned());
            break;
        }
        if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for devices wifi"),
            ));
        }
        positionals.push(args[idx].clone());
        idx += 1;
    }
    match positionals.len() {
        0 => Ok(Command::Devices(DevicesAction::Wifi { target: None })),
        1 => {
            let target = require_non_empty(&positionals[0], "devices wifi")?;
            Ok(Command::Devices(DevicesAction::Wifi {
                target: Some(target),
            }))
        }
        _ => Err(CliError::bad_request(
            "bad_request",
            format!(
                "unexpected argument \"{}\" for devices wifi",
                positionals[1]
            ),
        )),
    }
}

fn parse_devices_pair_remote(args: &[String]) -> Result<Command, CliError> {
    let mut pin: Option<String> = None;
    let mut pin_env: Option<String> = None;
    let mut udid: Option<String> = None;
    let mut usb = false;
    let mut positionals: Vec<String> = Vec::new();
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--" {
            positionals.extend(args[idx + 1..].iter().cloned());
            break;
        }
        if arg == "--usb" {
            usb = true;
            idx += 1;
        } else if arg == "--pin" || arg.starts_with("--pin=") {
            let val = take_opt_value(args, &mut idx, "--pin")?;
            let valid = lusor_ios_native::validate_remote_pin(&val)
                .map_err(|e| CliError::bad_request("bad_request", e.message))?;
            set_unique(&mut pin, valid, "--pin")?;
        } else if arg == "--pin-env" || arg.starts_with("--pin-env=") {
            let val = take_opt_value(args, &mut idx, "--pin-env")?;
            crate::mcp::validate_env_var_name(&val)?;
            set_unique(&mut pin_env, val.trim().to_string(), "--pin-env")?;
        } else if arg == "--udid" || arg.starts_with("--udid=") {
            let val = take_opt_value(args, &mut idx, "--udid")?;
            set_unique(&mut udid, val.trim().to_string(), "--udid")?;
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for devices pair-remote"),
            ));
        } else {
            positionals.push(args[idx].clone());
            idx += 1;
        }
    }

    if pin.is_some() && pin_env.is_some() {
        return Err(CliError::bad_request(
            "bad_request",
            "cannot combine --pin with --pin-env; pass only one",
        ));
    }

    if positionals.len() > 1 {
        return Err(CliError::bad_request(
            "bad_request",
            format!(
                "unexpected argument \"{}\" for devices pair-remote",
                positionals[1]
            ),
        ));
    }

    let host = match positionals.pop() {
        Some(raw) => {
            let parsed = crate::ios_native::parse_ios_host(&raw)
                .map_err(|e| CliError::bad_request("bad_request", e))?;
            Some(parsed.normalized())
        }
        None if usb => None,
        None => {
            return Err(CliError::bad_request(
                "bad_request",
                "devices pair-remote requires <host[:port]> (or pass --usb to seed RemotePairing over USB)",
            ));
        }
    };

    Ok(Command::Devices(DevicesAction::PairRemote {
        host,
        pin,
        pin_env,
        udid,
        usb,
    }))
}

fn parse_devices_unpair_remote(args: &[String]) -> Result<Command, CliError> {
    let mut positionals: Vec<String> = Vec::new();
    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--" {
            positionals.extend(args[idx + 1..].iter().cloned());
            break;
        }
        if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for devices unpair-remote"),
            ));
        }
        positionals.push(args[idx].clone());
        idx += 1;
    }
    if positionals.len() != 1 {
        return Err(CliError::bad_request(
            "bad_request",
            "devices unpair-remote requires exactly one <id-or-host> argument",
        ));
    }
    let target = require_non_empty(&positionals[0], "devices unpair-remote")?;
    Ok(Command::Devices(DevicesAction::UnpairRemote { target }))
}

fn parse_wait_secs_value(raw: &str) -> Result<u64, CliError> {
    let trimmed = raw.trim();
    let val = trimmed.parse::<u64>().map_err(|_| {
        CliError::bad_request(
            "bad_request",
            format!("--wait-secs must be a non-negative integer (got \"{raw}\")"),
        )
    })?;
    crate::lease::validate_wait_secs(val)
}

fn parse_ttl_secs_value(raw: &str) -> Result<u64, CliError> {
    let trimmed = raw.trim();
    let val = trimmed.parse::<u64>().map_err(|_| {
        CliError::bad_request(
            "bad_request",
            format!("--ttl-secs must be an integer between 1 and 86400 (got \"{raw}\")"),
        )
    })?;
    crate::lease::validate_ttl_secs(val)
}

fn parse_pid_value(raw: &str) -> Result<u32, CliError> {
    let trimmed = raw.trim();
    let val = trimmed.parse::<u32>().map_err(|_| {
        CliError::bad_request(
            "bad_request",
            format!("--pid must be a positive process ID (got \"{raw}\")"),
        )
    })?;
    if val == 0 {
        return Err(CliError::bad_request(
            "bad_request",
            "--pid must be a positive process ID",
        ));
    }
    Ok(val)
}

#[allow(clippy::too_many_lines)]
fn parse_mcp(args: &[String]) -> Result<McpAction, CliError> {
    if args.is_empty() {
        return Ok(McpAction::Stdio {
            screenshot_dir: None,
        });
    }

    if args
        .first()
        .is_some_and(|s| s.eq_ignore_ascii_case("add") || s.eq_ignore_ascii_case("config"))
    {
        return parse_mcp_add(&args[1..]);
    }

    let has_print_config = args.iter().any(|a| a == "--print-config");
    if has_print_config {
        return parse_mcp_add(args);
    }

    let mut http_mode = false;
    let mut bind: Option<String> = None;
    let mut port_override: Option<u16> = None;
    let mut bearer_token_env: Option<String> = None;
    let mut screenshot_dir: Option<String> = None;
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--http" {
            if http_mode {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--http is given more than once",
                ));
            }
            http_mode = true;
            if let Some(next) = args.get(idx + 1) {
                if !next.starts_with('-') {
                    set_unique(&mut bind, require_non_empty(next, "--http")?, "--http")?;
                    idx += 2;
                    continue;
                }
            }
            idx += 1;
        } else if let Some(val) = arg.strip_prefix("--http=") {
            if http_mode {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--http is given more than once",
                ));
            }
            http_mode = true;
            set_unique(&mut bind, require_non_empty(val, "--http")?, "--http")?;
            idx += 1;
        } else if arg == "--bind" || arg.starts_with("--bind=") {
            let val = take_opt_value(args, &mut idx, "--bind")?;
            set_unique(&mut bind, val, "--bind")?;
        } else if arg == "--port" || arg.starts_with("--port=") {
            let val = take_opt_value(args, &mut idx, "--port")?;
            let parsed = val.trim().parse::<u16>().map_err(|_| {
                CliError::bad_request(
                    "bad_request",
                    format!("--port must be an integer between 0 and 65535 (got \"{val}\")"),
                )
            })?;
            if port_override.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--port is given more than once",
                ));
            }
            port_override = Some(parsed);
        } else if arg == "--bearer-token-env" || arg.starts_with("--bearer-token-env=") {
            let val = take_opt_value(args, &mut idx, "--bearer-token-env")?;
            crate::mcp::validate_env_var_name(&val)?;
            set_unique(&mut bearer_token_env, val, "--bearer-token-env")?;
        } else if arg == "--bearer-token" || arg.starts_with("--bearer-token=") {
            return Err(CliError::bad_request(
                "bad_request",
                "refusing raw secret on command line; pass --bearer-token-env <ENV_VAR> instead",
            ));
        } else if arg == "--screenshot-dir" || arg.starts_with("--screenshot-dir=") {
            let val = take_opt_value(args, &mut idx, "--screenshot-dir")?;
            if val.contains('\0') {
                return Err(CliError::bad_request(
                    "invalid_screenshot_dir",
                    "--screenshot-dir cannot contain NUL bytes",
                ));
            }
            set_unique(&mut screenshot_dir, val, "--screenshot-dir")?;
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for mcp"),
            ));
        } else {
            return Err(CliError::bad_request(
                "bad_request",
                format!("unexpected positional argument \"{arg}\" for mcp"),
            ));
        }
    }

    if !http_mode {
        if bearer_token_env.is_some() || bind.is_some() || port_override.is_some() {
            return Err(CliError::bad_request(
                "bad_request",
                "--bearer-token-env, --bind, and --port require --http",
            ));
        }
        return Ok(McpAction::Stdio { screenshot_dir });
    }

    if bind.is_some() && port_override.is_some() {
        return Err(CliError::bad_request(
            "bad_request",
            "cannot combine an explicit --http/--bind address with --port; pass only one",
        ));
    }

    let raw_bind = if let Some(addr) = bind {
        addr
    } else if let Some(port) = port_override {
        format!("127.0.0.1:{port}")
    } else {
        crate::mcp::DEFAULT_MCP_HTTP_BIND.to_string()
    };

    let normalized_bind = crate::mcp::normalize_loopback_bind_str(&raw_bind)?;

    Ok(McpAction::Http {
        bind: normalized_bind,
        bearer_token_env,
        screenshot_dir,
    })
}

fn parse_mcp_add(args: &[String]) -> Result<McpAction, CliError> {
    let mut client: Option<McpClient> = None;
    let mut http_url: Option<String> = None;
    let mut http_requested = false;
    let mut bearer_token_env: Option<String> = None;
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--print-config" {
            idx += 1;
        } else if arg == "--client" || arg.starts_with("--client=") {
            let val = take_opt_value(args, &mut idx, "--client")?;
            if client.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--client is given more than once",
                ));
            }
            client = Some(McpClient::parse(&val)?);
        } else if arg == "--http" {
            http_requested = true;
            if let Some(next) = args.get(idx + 1) {
                if !next.starts_with('-') && McpClient::parse(next).is_err() {
                    set_unique(&mut http_url, require_non_empty(next, "--http")?, "--http")?;
                    idx += 2;
                    continue;
                }
            }
            idx += 1;
        } else if let Some(val) = arg.strip_prefix("--http=") {
            http_requested = true;
            set_unique(&mut http_url, require_non_empty(val, "--http")?, "--http")?;
            idx += 1;
        } else if arg == "--url" || arg.starts_with("--url=") {
            http_requested = true;
            let val = take_opt_value(args, &mut idx, "--url")?;
            set_unique(&mut http_url, val, "--url")?;
        } else if arg == "--bearer-token-env" || arg.starts_with("--bearer-token-env=") {
            let val = take_opt_value(args, &mut idx, "--bearer-token-env")?;
            crate::mcp::validate_env_var_name(&val)?;
            set_unique(&mut bearer_token_env, val, "--bearer-token-env")?;
        } else if arg == "--bearer-token" || arg.starts_with("--bearer-token=") {
            return Err(CliError::bad_request(
                "bad_request",
                "refusing raw secret on command line; pass --bearer-token-env <ENV_VAR> instead",
            ));
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for mcp add"),
            ));
        } else if client.is_none() {
            client = Some(McpClient::parse(arg)?);
            idx += 1;
        } else {
            return Err(CliError::bad_request(
                "bad_request",
                format!("unexpected positional argument \"{arg}\" for mcp add"),
            ));
        }
    }

    let resolved_url = if http_requested {
        let raw = http_url.unwrap_or_else(|| crate::mcp::DEFAULT_MCP_HTTP_URL.to_string());
        Some(crate::mcp::normalize_mcp_http_url(&raw)?)
    } else {
        if bearer_token_env.is_some() {
            return Err(CliError::bad_request(
                "bad_request",
                "--bearer-token-env requires --http",
            ));
        }
        None
    };

    Ok(McpAction::Add {
        client: client.unwrap_or(McpClient::All),
        http_url: resolved_url,
        bearer_token_env,
    })
}

fn parse_lease(args: &[String]) -> Result<LeaseAction, CliError> {
    let Some(first) = args.first() else {
        return Ok(LeaseAction::Status { device: None });
    };
    let tail = &args[1..];
    match first.trim().to_ascii_lowercase().as_str() {
        "acquire" | "lock" => parse_lease_acquire(tail),
        "renew" | "extend" | "heartbeat" => parse_lease_renew(tail),
        "release" | "unlock" => parse_lease_release(tail),
        "status" | "list" | "ls" => parse_lease_status(tail),
        other if other.starts_with('-') => Err(CliError::bad_request(
            "unsupported_option",
            format!(
                "unknown option \"{other}\" for lease; specify acquire, renew, release, or status"
            ),
        )),
        other => Err(CliError::bad_request(
            "bad_request",
            format!(
                "unknown lease subcommand \"{other}\": expected acquire, renew, release, or status"
            ),
        )),
    }
}

fn parse_claim(args: &[String]) -> Result<LeaseAction, CliError> {
    parse_lease_acquire_impl(args, true, "claim")
}

fn parse_release(args: &[String]) -> Result<LeaseAction, CliError> {
    parse_lease_release_impl(args, "release")
}

fn parse_lease_acquire(args: &[String]) -> Result<LeaseAction, CliError> {
    parse_lease_acquire_impl(args, false, "lease acquire")
}

fn parse_lease_acquire_impl(
    args: &[String],
    allow_force: bool,
    label: &str,
) -> Result<LeaseAction, CliError> {
    let mut device: Option<String> = None;
    let mut ttl_secs: Option<u64> = None;
    let mut holder: Option<String> = None;
    let mut pid: Option<u32> = None;
    let mut force = false;
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--ttl-secs"
            || arg.starts_with("--ttl-secs=")
            || arg == "--ttl"
            || arg.starts_with("--ttl=")
        {
            let flag = if arg.starts_with("--ttl-secs") {
                "--ttl-secs"
            } else {
                "--ttl"
            };
            let val = take_opt_value(args, &mut idx, flag)?;
            if ttl_secs.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--ttl-secs is given more than once",
                ));
            }
            ttl_secs = Some(parse_ttl_secs_value(&val)?);
        } else if arg == "--holder" || arg.starts_with("--holder=") {
            let val = take_opt_value(args, &mut idx, "--holder")?;
            let validated = crate::lease::validate_holder_label(&val)?;
            set_unique(&mut holder, validated, "--holder")?;
        } else if arg == "--pid"
            || arg.starts_with("--pid=")
            || arg == "--owner-pid"
            || arg.starts_with("--owner-pid=")
        {
            let flag = if arg.starts_with("--owner-pid") {
                "--owner-pid"
            } else {
                "--pid"
            };
            let val = take_opt_value(args, &mut idx, flag)?;
            if pid.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--pid is given more than once",
                ));
            }
            pid = Some(parse_pid_value(&val)?);
        } else if allow_force && arg == "--force" {
            force = true;
            idx += 1;
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for {label}"),
            ));
        } else if device.is_none() {
            device = Some(crate::lease::validate_lease_device(arg)?);
            idx += 1;
        } else {
            return Err(CliError::bad_request(
                "bad_request",
                format!("unexpected positional argument \"{arg}\" for {label}"),
            ));
        }
    }

    let resolved_ttl = ttl_secs.unwrap_or(crate::lease::DEFAULT_LEASE_TTL_SECS);
    if allow_force {
        Ok(LeaseAction::Claim {
            device,
            ttl_secs: resolved_ttl,
            holder,
            pid,
            force,
        })
    } else {
        Ok(LeaseAction::Acquire {
            device,
            ttl_secs: resolved_ttl,
            holder,
            pid,
        })
    }
}

fn parse_lease_renew(args: &[String]) -> Result<LeaseAction, CliError> {
    let mut device: Option<String> = None;
    let mut token: Option<String> = None;
    let mut ttl_secs: Option<u64> = None;
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--token" || arg.starts_with("--token=") {
            let val = take_opt_value(args, &mut idx, "--token")?;
            set_unique(&mut token, val, "--token")?;
        } else if arg == "--ttl-secs"
            || arg.starts_with("--ttl-secs=")
            || arg == "--ttl"
            || arg.starts_with("--ttl=")
        {
            let flag = if arg.starts_with("--ttl-secs") {
                "--ttl-secs"
            } else {
                "--ttl"
            };
            let val = take_opt_value(args, &mut idx, flag)?;
            if ttl_secs.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--ttl-secs is given more than once",
                ));
            }
            ttl_secs = Some(parse_ttl_secs_value(&val)?);
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for lease renew"),
            ));
        } else if device.is_none() {
            device = Some(crate::lease::validate_lease_device(arg)?);
            idx += 1;
        } else {
            return Err(CliError::bad_request(
                "bad_request",
                format!("unexpected positional argument \"{arg}\" for lease renew"),
            ));
        }
    }

    Ok(LeaseAction::Renew {
        device,
        token,
        ttl_secs,
    })
}

fn parse_lease_release(args: &[String]) -> Result<LeaseAction, CliError> {
    parse_lease_release_impl(args, "lease release")
}

fn parse_lease_release_impl(args: &[String], label: &str) -> Result<LeaseAction, CliError> {
    let mut device: Option<String> = None;
    let mut token: Option<String> = None;
    let mut force = false;
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--token" || arg.starts_with("--token=") {
            let val = take_opt_value(args, &mut idx, "--token")?;
            set_unique(&mut token, val, "--token")?;
        } else if arg == "--force" {
            force = true;
            idx += 1;
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for {label}"),
            ));
        } else if device.is_none() {
            device = Some(crate::lease::validate_lease_device(arg)?);
            idx += 1;
        } else {
            return Err(CliError::bad_request(
                "bad_request",
                format!("unexpected positional argument \"{arg}\" for {label}"),
            ));
        }
    }

    Ok(LeaseAction::Release {
        device,
        token,
        force,
    })
}

fn parse_lease_status(args: &[String]) -> Result<LeaseAction, CliError> {
    let mut device: Option<String> = None;
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for lease status"),
            ));
        } else if device.is_none() {
            device = Some(crate::lease::validate_lease_device(arg)?);
            idx += 1;
        } else {
            return Err(CliError::bad_request(
                "bad_request",
                format!("unexpected positional argument \"{arg}\" for lease status"),
            ));
        }
    }

    Ok(LeaseAction::Status { device })
}

fn parse_doctor(args: &[String]) -> Result<Command, CliError> {
    if args.is_empty() {
        return Ok(Command::Doctor(DoctorTarget::All));
    }
    if args.len() > 1 {
        return Err(CliError::bad_request(
            "bad_request",
            format!("doctor accepts at most one target (got \"{}\")", args[1]),
        ));
    }
    let target = match args[0].trim().to_ascii_lowercase().as_str() {
        "ios" | "iphone" => DoctorTarget::Ios,
        "android" => DoctorTarget::Android,
        "macos" | "mac" | "desktop" => DoctorTarget::MacOs,
        "cloud" => DoctorTarget::Cloud,
        other => {
            return Err(CliError::bad_request(
                "bad_request",
                format!(
                    "unknown doctor target \"{other}\": expected ios, android, macos, or cloud"
                ),
            ));
        }
    };
    Ok(Command::Doctor(target))
}

type ParsedSnapshotFlags = (
    bool,
    SnapshotReadMode,
    Option<SnapshotScreenshotSpec>,
    Option<SnapshotSomSpec>,
    bool,
);

#[allow(clippy::too_many_lines)]
fn parse_snapshot_or_read(
    args: &[String],
    verb: &str,
    cloud: bool,
) -> Result<ParsedSnapshotFlags, CliError> {
    let mut interactive = false;
    let mut read_explicit: Option<SnapshotReadMode> = None;
    let mut diff = false;
    let mut screenshot_seen = false;
    let mut screenshot_path: Option<String> = None;
    let mut som_seen = false;
    let mut som_out: Option<String> = None;
    let mut base64 = false;
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--diff" {
            if verb != "snapshot" {
                return Err(CliError::bad_request(
                    "unsupported_option",
                    "--diff is only valid for snapshot",
                ));
            }
            diff = true;
            idx += 1;
        } else if arg == "-i" || arg == "--interactive" {
            interactive = true;
            idx += 1;
        } else if arg == "--read" || arg.starts_with("--read=") {
            if read_explicit.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--read is given more than once",
                ));
            }
            let val = take_opt_value(args, &mut idx, "--read")?;
            read_explicit = Some(SnapshotReadMode::parse(&val)?);
        } else if arg == "--som" {
            som_seen = true;
            idx += 1;
        } else if arg == "--som-out" || arg.starts_with("--som-out=") {
            let val = take_opt_value(args, &mut idx, "--som-out")?;
            set_unique(&mut som_out, val, "--som-out")?;
            som_seen = true;
        } else if arg == "--base64" {
            base64 = true;
            idx += 1;
        } else if arg == "--screenshot" {
            if screenshot_seen {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--screenshot is given more than once",
                ));
            }
            screenshot_seen = true;
            if let Some(next) = args.get(idx + 1) {
                if !next.starts_with('-') {
                    if next.trim().is_empty() {
                        return Err(CliError::bad_request(
                            "bad_request",
                            "--screenshot requires a non-empty path",
                        ));
                    }
                    screenshot_path = Some(next.clone());
                    idx += 2;
                    continue;
                }
            }
            idx += 1;
        } else if let Some(val) = arg.strip_prefix("--screenshot=") {
            if screenshot_seen {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--screenshot is given more than once",
                ));
            }
            screenshot_seen = true;
            screenshot_path = Some(require_non_empty(val, "--screenshot")?);
            idx += 1;
        } else {
            return Err(CliError::bad_request(
                "bad_request",
                format!("unexpected argument \"{arg}\" for {verb}"),
            ));
        }
    }

    if base64 && !screenshot_seen && !som_seen {
        return Err(CliError::bad_request(
            "bad_request",
            format!("--base64 requires --screenshot or --som on {verb}"),
        ));
    }

    if cloud && som_seen {
        return Err(CliError::bad_request(
            "unsupported_cloud_option",
            "--som is not supported with --cloud because Cloud state and screenshot requests are separate captures and cannot guarantee atomic frame alignment; use local `phone snapshot --som` or a single-frame capture",
        ));
    }
    if let Some(explicit_mode) = read_explicit {
        if cloud {
            return Err(CliError::bad_request(
                "unsupported_cloud_option",
                format!(
                    "--read {} is not supported with --cloud because Cloud direct state does not apply local read modes; omit --read on --cloud",
                    explicit_mode.as_str()
                ),
            ));
        }
    }

    let read = read_explicit.unwrap_or(if som_seen {
        SnapshotReadMode::Hybrid
    } else {
        SnapshotReadMode::Tree
    });
    let screenshot = screenshot_seen.then_some(SnapshotScreenshotSpec {
        path: screenshot_path,
        base64,
    });
    let som = som_seen.then_some(SnapshotSomSpec {
        out_path: som_out,
        base64,
    });
    Ok((interactive, read, screenshot, som, diff))
}

fn parse_snapshot(args: &[String], cloud: bool) -> Result<Command, CliError> {
    let (interactive, read, screenshot, som, diff) = parse_snapshot_or_read(args, "snapshot", cloud)?;
    Ok(Command::Snapshot {
        interactive,
        read,
        screenshot,
        som,
        diff,
    })
}

fn parse_read(args: &[String], cloud: bool) -> Result<Command, CliError> {
    let (interactive, read, screenshot, som, _diff) = parse_snapshot_or_read(args, "read", cloud)?;
    Ok(Command::Read {
        interactive,
        read,
        screenshot,
        som,
    })
}

fn parse_wait(args: &[String], verb: &str) -> Result<WaitSpec, CliError> {
    let mut text: Option<String> = None;
    let mut desc: Option<String> = None;
    let mut res: Option<String> = None;
    let mut index: Option<usize> = None;
    let mut timeout_secs: u64 = 30;
    let mut gone = false;
    let mut contains = false;
    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--text" || arg.starts_with("--text=") {
            let val = take_opt_value(args, &mut idx, "--text")?;
            set_unique(&mut text, val, "--text")?;
        } else if arg == "--desc" || arg.starts_with("--desc=") {
            let val = take_opt_value(args, &mut idx, "--desc")?;
            set_unique(&mut desc, val, "--desc")?;
        } else if arg == "--res" || arg.starts_with("--res=") {
            let val = take_opt_value(args, &mut idx, "--res")?;
            set_unique(&mut res, val, "--res")?;
        } else if arg == "--index" || arg.starts_with("--index=") {
            let val = take_opt_value(args, &mut idx, "--index")?;
            index = Some(val.parse::<usize>().map_err(|_| {
                CliError::bad_request("bad_request", "--index must be a non-negative integer")
            })?);
        } else if arg == "--timeout" || arg.starts_with("--timeout=") {
            if verb != "wait" {
                return Err(CliError::bad_request(
                    "unsupported_option",
                    "--timeout is only valid for wait",
                ));
            }
            let val = take_opt_value(args, &mut idx, "--timeout")?;
            timeout_secs = val.parse::<u64>().ok().filter(|v| (1..=600).contains(v)).ok_or_else(|| {
                CliError::bad_request("bad_request", "--timeout must be an integer in 1..=600")
            })?;
        } else if arg == "--gone" {
            gone = true;
            idx += 1;
        } else if arg == "--contains" {
            contains = true;
            idx += 1;
        } else {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for {verb}"),
            ));
        }
    }
    let selector = match (text, desc, res) {
        (Some(v), None, None) => Selector::text(v),
        (None, Some(v), None) => Selector::desc(v),
        (None, None, Some(v)) => Selector::res(v),
        _ => {
            return Err(CliError::bad_request(
                "bad_request",
                format!("{verb} requires exactly one of --text, --desc, or --res"),
            ))
        }
    };
    let selector = selector.with_exact(!contains);
    let selector = match index {
        Some(i) => selector.with_index(i),
        None => selector,
    };
    Ok(WaitSpec { selector, timeout_secs, gone, contains })
}

fn parse_assert_text(args: &[String]) -> Result<WaitSpec, CliError> {
    let mut gone = false;
    let mut contains = false;
    let mut positionals: Vec<String> = Vec::new();
    for arg in args {
        match arg.as_str() {
            "--gone" => gone = true,
            "--contains" => contains = true,
            other if other.starts_with('-') => {
                return Err(CliError::bad_request(
                    "unsupported_option",
                    format!("unknown option \"{other}\" for assert-text"),
                ))
            }
            _ => positionals.push(arg.clone()),
        }
    }
    if positionals.len() != 1 {
        return Err(CliError::bad_request(
            "bad_request",
            "assert-text requires exactly one <text> argument",
        ));
    }
    Ok(WaitSpec {
        selector: Selector::text(require_non_empty(&positionals[0], "assert-text")?).with_exact(!contains),
        timeout_secs: 30,
        gone,
        contains,
    })
}

fn parse_long_press(args: &[String]) -> Result<LongPressSpec, CliError> {
    let mut duration_ms: u32 = 600;
    let mut rest: Vec<String> = Vec::new();
    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--ms" || arg.starts_with("--ms=") {
            let val = take_opt_value(args, &mut idx, "--ms")?;
            duration_ms = val.parse::<u32>().ok().filter(|v| (1..=10_000).contains(v)).ok_or_else(|| {
                CliError::bad_request("bad_request", "--ms must be an integer in 1..=10000")
            })?;
        } else {
            rest.push(args[idx].clone());
            idx += 1;
        }
    }
    let tap = parse_tap(&rest)?;
    Ok(LongPressSpec { target: tap.target, duration_ms })
}

fn parse_install(args: &[String]) -> Result<InstallSpec, CliError> {
    let mut replace = true;
    let mut positionals: Vec<String> = Vec::new();
    for arg in args {
        match arg.as_str() {
            "--no-replace" => replace = false,
            "-r" | "--replace" => replace = true,
            other if other.starts_with('-') => {
                return Err(CliError::bad_request("unsupported_option", format!("unknown option \"{other}\" for install")))
            }
            _ => positionals.push(arg.clone()),
        }
    }
    if positionals.len() != 1 {
        return Err(CliError::bad_request("bad_request", "install requires exactly one <apk> argument"));
    }
    Ok(InstallSpec { path: require_non_empty(&positionals[0], "install")?, replace })
}

fn parse_uninstall(args: &[String]) -> Result<Command, CliError> {
    let mut keep_data = false;
    let mut positionals: Vec<String> = Vec::new();
    for arg in args {
        match arg.as_str() {
            "--keep-data" | "-k" => keep_data = true,
            other if other.starts_with('-') => {
                return Err(CliError::bad_request("unsupported_option", format!("unknown option \"{other}\" for uninstall")))
            }
            _ => positionals.push(arg.clone()),
        }
    }
    if positionals.len() != 1 {
        return Err(CliError::bad_request("bad_request", "uninstall requires exactly one <package> argument"));
    }
    Ok(Command::Uninstall { package: require_non_empty(&positionals[0], "uninstall")?, keep_data })
}

fn parse_clear_data(args: &[String]) -> Result<Command, CliError> {
    if args.len() != 1 || args[0].starts_with('-') {
        return Err(CliError::bad_request("bad_request", "clear-data requires exactly one <package> argument"));
    }
    Ok(Command::ClearData { package: require_non_empty(&args[0], "clear-data")? })
}

fn parse_logcat(args: &[String]) -> Result<LogcatSpec, CliError> {
    let mut tail: usize = 200;
    let mut grep: Option<String> = None;
    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--tail" || arg.starts_with("--tail=") {
            let val = take_opt_value(args, &mut idx, "--tail")?;
            tail = val.parse::<usize>().ok().filter(|v| (1..=10_000).contains(v)).ok_or_else(|| {
                CliError::bad_request("bad_request", "--tail must be an integer in 1..=10000")
            })?;
        } else if arg == "--grep" || arg.starts_with("--grep=") {
            let val = take_opt_value(args, &mut idx, "--grep")?;
            set_unique(&mut grep, val, "--grep")?;
        } else {
            return Err(CliError::bad_request("unsupported_option", format!("unknown option \"{arg}\" for logcat")));
        }
    }
    Ok(LogcatSpec { tail, grep })
}
fn parse_setup(args: &[String]) -> Result<VisionAction, CliError> {
    let Some(first) = args.first() else {
        return Err(CliError::bad_request(
            "bad_request",
            "setup requires a target subcommand (e.g. `phone setup vision [--status] [--dry-run]`)",
        ));
    };
    match first.trim().to_ascii_lowercase().as_str() {
        "vision" => parse_vision_setup_flags(&args[1..], true),
        other => Err(CliError::bad_request(
            "bad_request",
            format!("unknown setup target \"{other}\": expected vision"),
        )),
    }
}

fn parse_vision(args: &[String]) -> Result<VisionAction, CliError> {
    let Some(first) = args.first() else {
        return Ok(VisionAction::Status { dir: None });
    };
    match first.trim().to_ascii_lowercase().as_str() {
        "setup" => parse_vision_setup_flags(&args[1..], true),
        "status" => parse_vision_status_flags(&args[1..]),
        other => Err(CliError::bad_request(
            "bad_request",
            format!("unknown vision subcommand \"{other}\": expected setup or status"),
        )),
    }
}

fn parse_vision_status_flags(args: &[String]) -> Result<VisionAction, CliError> {
    let mut dir: Option<String> = None;
    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--dir" || arg.starts_with("--dir=") {
            let val = take_opt_value(args, &mut idx, "--dir")?;
            set_unique(&mut dir, val, "--dir")?;
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for vision status"),
            ));
        } else {
            return Err(CliError::bad_request(
                "bad_request",
                format!("unexpected argument \"{arg}\" for vision status"),
            ));
        }
    }
    Ok(VisionAction::Status { dir })
}

fn parse_vision_setup_flags(
    args: &[String],
    allow_status_flag: bool,
) -> Result<VisionAction, CliError> {
    let mut model: Option<String> = None;
    let mut dir: Option<String> = None;
    let mut status = false;
    let mut dry_run = false;
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--model" || arg.starts_with("--model=") {
            let val = take_opt_value(args, &mut idx, "--model")?;
            set_unique(&mut model, val, "--model")?;
        } else if arg == "--dir" || arg.starts_with("--dir=") {
            let val = take_opt_value(args, &mut idx, "--dir")?;
            set_unique(&mut dir, val, "--dir")?;
        } else if arg == "--status" && allow_status_flag {
            status = true;
            idx += 1;
        } else if arg == "--dry-run" {
            dry_run = true;
            idx += 1;
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for setup vision"),
            ));
        } else {
            return Err(CliError::bad_request(
                "bad_request",
                format!("unexpected argument \"{arg}\" for setup vision"),
            ));
        }
    }

    if status && (dry_run || model.is_some()) {
        return Err(CliError::bad_request(
            "bad_request",
            "--status cannot be combined with --dry-run or --model",
        ));
    }

    Ok(VisionAction::Setup {
        model,
        dir,
        status,
        dry_run,
    })
}

const DEFAULT_LONG_TAP_MS: u32 = 600;

#[allow(clippy::too_many_lines)]
fn parse_tap_command(args: &[String], force_long: bool) -> Result<Command, CliError> {
    let mut text: Option<String> = None;
    let mut desc: Option<String> = None;
    let mut res: Option<String> = None;
    let mut index: Option<usize> = None;
    let mut seq: Option<u64> = None;
    let mut ref_flag: Option<String> = None;
    let mut long_flag = force_long;
    let mut duration_ms: Option<u32> = None;
    let mut positionals: Vec<String> = Vec::new();
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--" {
            positionals.extend(args[idx + 1..].iter().cloned());
            break;
        }
        if arg == "--long" {
            long_flag = true;
            idx += 1;
        } else if arg == "--ms"
            || arg.starts_with("--ms=")
            || arg == "--duration-ms"
            || arg.starts_with("--duration-ms=")
        {
            let flag = if arg.starts_with("--duration-ms") {
                "--duration-ms"
            } else {
                "--ms"
            };
            let val = take_opt_value(args, &mut idx, flag)?;
            let parsed = val
                .parse::<u32>()
                .ok()
                .filter(|&ms| (50..=10_000).contains(&ms))
                .ok_or_else(|| {
                    CliError::bad_request(
                        "bad_request",
                        format!("{flag} must be an integer between 50 and 10000"),
                    )
                })?;
            duration_ms = Some(parsed);
            long_flag = true;
        } else if arg == "--text" || arg.starts_with("--text=") {
            let val = take_opt_value(args, &mut idx, "--text")?;
            set_unique(&mut text, val, "--text")?;
        } else if arg == "--desc" || arg.starts_with("--desc=") {
            let val = take_opt_value(args, &mut idx, "--desc")?;
            set_unique(&mut desc, val, "--desc")?;
        } else if arg == "--res" || arg.starts_with("--res=") {
            let val = take_opt_value(args, &mut idx, "--res")?;
            set_unique(&mut res, val, "--res")?;
        } else if arg == "--ref" || arg.starts_with("--ref=") {
            let val = take_opt_value(args, &mut idx, "--ref")?;
            set_unique(&mut ref_flag, val, "--ref")?;
        } else if arg == "--index" || arg.starts_with("--index=") {
            let val = take_opt_value(args, &mut idx, "--index")?;
            let parsed = val.parse::<usize>().map_err(|_| {
                CliError::bad_request("bad_request", "--index must be a non-negative integer")
            })?;
            index = Some(parsed);
        } else if arg == "--seq" || arg.starts_with("--seq=") {
            let val = take_opt_value(args, &mut idx, "--seq")?;
            let parsed = val.parse::<u64>().map_err(|_| {
                CliError::bad_request("bad_request", "--seq must be a non-negative integer")
            })?;
            seq = Some(parsed);
        } else if arg.starts_with('-') && arg.parse::<i32>().is_err() {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for tap"),
            ));
        } else {
            positionals.push(args[idx].clone());
            idx += 1;
        }
    }

    let wrap = |target: Target| {
        if long_flag {
            Command::LongTap(LongTapSpec {
                target,
                duration_ms: duration_ms.unwrap_or(DEFAULT_LONG_TAP_MS),
            })
        } else {
            Command::Tap(TapSpec { target })
        }
    };

    let selector_count =
        usize::from(text.is_some()) + usize::from(desc.is_some()) + usize::from(res.is_some());
    if selector_count > 1 {
        return Err(CliError::bad_request(
            "bad_request",
            "pass only one of --text, --desc, or --res",
        ));
    }

    if selector_count == 1 {
        if !positionals.is_empty() || ref_flag.is_some() || seq.is_some() {
            return Err(CliError::bad_request(
                "bad_request",
                "do not combine --text/--desc/--res with positional ref/coords or --seq",
            ));
        }
        let mut sel = if let Some(v) = text {
            Selector::text(v)
        } else if let Some(v) = desc {
            Selector::desc(v)
        } else {
            Selector::res(res.unwrap_or_default())
        };
        if let Some(i) = index {
            sel = sel.with_index(i);
        }
        return Ok(wrap(Target::Selector(sel)));
    }

    if index.is_some() {
        return Err(CliError::bad_request(
            "bad_request",
            "--index requires --text, --desc, or --res",
        ));
    }

    if let Some(r) = ref_flag {
        if !positionals.is_empty() {
            return Err(CliError::bad_request(
                "bad_request",
                "do not combine --ref with positional arguments",
            ));
        }
        validate_ref_syntax(&r, seq)?;
        return Ok(wrap(Target::Ref { r#ref: r, seq }));
    }

    match positionals.len() {
        1 => {
            let r = positionals.remove(0);
            validate_ref_syntax(&r, seq)?;
            Ok(wrap(Target::Ref { r#ref: r, seq }))
        }
        2 => {
            if seq.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--seq cannot be combined with x y coordinates",
                ));
            }
            let x = parse_coord(&positionals[0], "x")?;
            let y = parse_coord(&positionals[1], "y")?;
            Ok(wrap(Target::Coords(Point { x, y })))
        }
        _ => Err(CliError::bad_request(
            "bad_request",
            "tap expects <ref>, <x> <y>, or --text|--desc|--res <val>",
        )),
    }
}

#[allow(clippy::too_many_lines)]
fn parse_type(args: &[String]) -> Result<TypeSpec, CliError> {
    let mut ref_flag: Option<String> = None;
    let mut seq: Option<u64> = None;
    let mut sel_text: Option<String> = None;
    let mut sel_desc: Option<String> = None;
    let mut sel_res: Option<String> = None;
    let mut index: Option<usize> = None;
    let mut clear = false;
    let mut submit = false;
    let mut positionals: Vec<String> = Vec::new();
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--" {
            positionals.extend(args[idx + 1..].iter().cloned());
            break;
        }
        if arg == "--clear" {
            clear = true;
            idx += 1;
        } else if arg == "--submit" {
            submit = true;
            idx += 1;
        } else if arg == "--ref" || arg.starts_with("--ref=") {
            let val = take_opt_value(args, &mut idx, "--ref")?;
            set_unique(&mut ref_flag, val, "--ref")?;
        } else if arg == "--seq" || arg.starts_with("--seq=") {
            let val = take_opt_value(args, &mut idx, "--seq")?;
            let parsed = val.parse::<u64>().map_err(|_| {
                CliError::bad_request("bad_request", "--seq must be a non-negative integer")
            })?;
            seq = Some(parsed);
        } else if arg == "--text" || arg.starts_with("--text=") {
            let val = take_opt_value(args, &mut idx, "--text")?;
            set_unique(&mut sel_text, val, "--text")?;
        } else if arg == "--desc" || arg.starts_with("--desc=") {
            let val = take_opt_value(args, &mut idx, "--desc")?;
            set_unique(&mut sel_desc, val, "--desc")?;
        } else if arg == "--res" || arg.starts_with("--res=") {
            let val = take_opt_value(args, &mut idx, "--res")?;
            set_unique(&mut sel_res, val, "--res")?;
        } else if arg == "--index" || arg.starts_with("--index=") {
            let val = take_opt_value(args, &mut idx, "--index")?;
            let parsed = val.parse::<usize>().map_err(|_| {
                CliError::bad_request("bad_request", "--index must be a non-negative integer")
            })?;
            index = Some(parsed);
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for type"),
            ));
        } else {
            positionals.push(args[idx].clone());
            idx += 1;
        }
    }

    if positionals.len() != 1 {
        return Err(CliError::bad_request(
            "bad_request",
            "type requires a single <text> argument",
        ));
    }
    let text = positionals.remove(0);
    if text.is_empty() {
        return Err(CliError::bad_request(
            "bad_request",
            "type text must not be empty",
        ));
    }

    let sel_count = usize::from(sel_text.is_some())
        + usize::from(sel_desc.is_some())
        + usize::from(sel_res.is_some());
    if sel_count > 1 || (sel_count > 0 && ref_flag.is_some()) {
        return Err(CliError::bad_request(
            "bad_request",
            "pass at most one target (--ref, --text, --desc, or --res)",
        ));
    }

    let target = if let Some(r) = ref_flag {
        if index.is_some() {
            return Err(CliError::bad_request(
                "bad_request",
                "--index cannot be combined with --ref",
            ));
        }
        validate_ref_syntax(&r, seq)?;
        Some(Target::Ref { r#ref: r, seq })
    } else if sel_count == 1 {
        if seq.is_some() {
            return Err(CliError::bad_request(
                "bad_request",
                "--seq cannot be combined with --text/--desc/--res",
            ));
        }
        let mut sel = if let Some(v) = sel_text {
            Selector::text(v)
        } else if let Some(v) = sel_desc {
            Selector::desc(v)
        } else {
            Selector::res(sel_res.unwrap_or_default())
        };
        if let Some(i) = index {
            sel = sel.with_index(i);
        }
        Some(Target::Selector(sel))
    } else {
        if seq.is_some() || index.is_some() {
            return Err(CliError::bad_request(
                "bad_request",
                "--seq requires --ref and --index requires --text/--desc/--res",
            ));
        }
        None
    };

    Ok(TypeSpec {
        text,
        target,
        clear,
        submit,
    })
}

fn parse_swipe(args: &[String]) -> Result<SwipeSpec, CliError> {
    let mut duration_ms: u32 = 300;
    let mut positionals: Vec<String> = Vec::new();
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--ms" || arg.starts_with("--ms=") {
            let val = take_opt_value(args, &mut idx, "--ms")?;
            let parsed = val
                .parse::<u32>()
                .ok()
                .filter(|&n| (1..=60_000).contains(&n))
                .ok_or_else(|| {
                    CliError::bad_request(
                        "bad_request",
                        "--ms must be an integer between 1 and 60000",
                    )
                })?;
            duration_ms = parsed;
        } else if arg.starts_with('-') && arg.parse::<i32>().is_err() {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for swipe"),
            ));
        } else {
            positionals.push(args[idx].clone());
            idx += 1;
        }
    }

    match positionals.len() {
        1 => {
            let direction = Direction::parse(&positionals[0])?;
            Ok(SwipeSpec::Directed {
                direction,
                duration_ms,
            })
        }
        4 => {
            let x1 = parse_coord(&positionals[0], "x1")?;
            let y1 = parse_coord(&positionals[1], "y1")?;
            let x2 = parse_coord(&positionals[2], "x2")?;
            let y2 = parse_coord(&positionals[3], "y2")?;
            Ok(SwipeSpec::Coords {
                start: Point { x: x1, y: y1 },
                end: Point { x: x2, y: y2 },
                duration_ms,
            })
        }
        _ => Err(CliError::bad_request(
            "bad_request",
            "swipe expects <up|down|left|right> or <x1> <y1> <x2> <y2>",
        )),
    }
}

fn parse_swipe_catch(args: &[String]) -> Result<SwipeCatchSpec, CliError> {
    let mut duration_ms: u32 = SWIPE_CATCH_DEFAULT_DURATION_MS;
    let mut catch_after_ms: u32 = SWIPE_CATCH_DEFAULT_AFTER_MS;
    let mut catch_hold_ms: u32 = SWIPE_CATCH_DEFAULT_HOLD_MS;
    let mut catch_back_px: u32 = 0;
    let mut positionals: Vec<String> = Vec::new();
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--ms" || arg.starts_with("--ms=") {
            let val = take_opt_value(args, &mut idx, "--ms")?;
            duration_ms = val
                .parse::<u32>()
                .ok()
                .filter(|&n| (1..=SWIPE_CATCH_MAX_DURATION_MS).contains(&n))
                .ok_or_else(|| {
                    CliError::bad_request(
                        "bad_request",
                        format!(
                            "--ms must be an integer between 1 and {SWIPE_CATCH_MAX_DURATION_MS}"
                        ),
                    )
                })?;
        } else if arg == "--catch-after-ms" || arg.starts_with("--catch-after-ms=") {
            let val = take_opt_value(args, &mut idx, "--catch-after-ms")?;
            catch_after_ms = val
                .parse::<u32>()
                .ok()
                .filter(|&n| n <= SWIPE_CATCH_MAX_AFTER_MS)
                .ok_or_else(|| {
                    CliError::bad_request(
                        "bad_request",
                        format!(
                            "--catch-after-ms must be an integer between 0 and {SWIPE_CATCH_MAX_AFTER_MS}"
                        ),
                    )
                })?;
        } else if arg == "--catch-hold-ms" || arg.starts_with("--catch-hold-ms=") {
            let val = take_opt_value(args, &mut idx, "--catch-hold-ms")?;
            catch_hold_ms = val
                .parse::<u32>()
                .ok()
                .filter(|&n| (SWIPE_CATCH_MIN_HOLD_MS..=SWIPE_CATCH_MAX_HOLD_MS).contains(&n))
                .ok_or_else(|| {
                    CliError::bad_request(
                        "bad_request",
                        format!(
                            "--catch-hold-ms must be an integer between {SWIPE_CATCH_MIN_HOLD_MS} and {SWIPE_CATCH_MAX_HOLD_MS}"
                        ),
                    )
                })?;
        } else if arg == "--catch-back-px" || arg.starts_with("--catch-back-px=") {
            let val = take_opt_value(args, &mut idx, "--catch-back-px")?;
            catch_back_px = val
                .parse::<u32>()
                .ok()
                .filter(|&n| n <= 5_000)
                .ok_or_else(|| {
                    CliError::bad_request(
                        "bad_request",
                        "--catch-back-px must be an integer between 0 and 5000",
                    )
                })?;
        } else if arg.starts_with('-') && arg.parse::<i32>().is_err() {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for swipe-catch"),
            ));
        } else {
            positionals.push(args[idx].clone());
            idx += 1;
        }
    }

    let opts = SwipeCatchOpts {
        duration_ms,
        catch_after_ms,
        catch_hold_ms,
        catch_back_px,
    };

    let target = match positionals.len() {
        1 => SwipeCatchTarget::Directed {
            direction: Direction::parse(&positionals[0])?,
        },
        4 => {
            let x1 = parse_coord(&positionals[0], "x1")?;
            let y1 = parse_coord(&positionals[1], "y1")?;
            let x2 = parse_coord(&positionals[2], "x2")?;
            let y2 = parse_coord(&positionals[3], "y2")?;
            SwipeCatchTarget::Coords {
                start: Point { x: x1, y: y1 },
                end: Point { x: x2, y: y2 },
            }
        }
        _ => {
            return Err(CliError::bad_request(
                "bad_request",
                "swipe-catch expects <up|down|left|right> or <x1> <y1> <x2> <y2>",
            ));
        }
    };

    Ok(SwipeCatchSpec { target, opts })
}

fn parse_scroll(args: &[String]) -> Result<Command, CliError> {
    let mut amount: f64 = 0.6;
    let mut positionals: Vec<String> = Vec::new();
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--amount" || arg.starts_with("--amount=") {
            let val = take_opt_value(args, &mut idx, "--amount")?;
            let parsed = val
                .parse::<f64>()
                .ok()
                .filter(|&v| v.is_finite() && v > 0.0 && v <= 1.0)
                .ok_or_else(|| {
                    CliError::bad_request(
                        "bad_request",
                        "--amount must be a finite number in (0.0, 1.0]",
                    )
                })?;
            amount = parsed;
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for scroll"),
            ));
        } else {
            positionals.push(args[idx].clone());
            idx += 1;
        }
    }

    if positionals.len() != 1 {
        return Err(CliError::bad_request(
            "bad_request",
            "scroll expects a single direction: up, down, left, or right",
        ));
    }
    let direction = Direction::parse(&positionals[0])?;
    Ok(Command::Scroll { direction, amount })
}

/// Normalizes a `phone press <key>` argument into its canonical key name.
///
/// # Errors
///
/// Returns [`CliError`] if the key name is unsupported.
pub fn normalize_press_key_name(raw: &str) -> Result<String, CliError> {
    let key = match raw.trim().to_ascii_lowercase().as_str() {
        "home" => "home",
        "back" => "back",
        "enter" | "return" => "enter",
        "backspace" | "delete" | "del" => "backspace",
        "tab" => "tab",
        "escape" | "esc" => "escape",
        "up" | "arrow-up" | "arrow_up" | "arrowup" | "dpad_up" | "dpad-up" => "up",
        "down" | "arrow-down" | "arrow_down" | "arrowdown" | "dpad_down" | "dpad-down" => "down",
        "left" | "arrow-left" | "arrow_left" | "arrowleft" | "dpad_left" | "dpad-left" => "left",
        "right" | "arrow-right" | "arrow_right" | "arrowright" | "dpad_right" | "dpad-right" => {
            "right"
        }
        "dpad_center" | "dpad-center" | "dpadcenter" | "select" | "ok" => "dpad_center",
        "menu" => "menu",
        "play_pause" | "play-pause" | "playpause" | "media_play_pause" | "media-play-pause" => {
            "play_pause"
        }
        "media_play" | "media-play" | "play" => "media_play",
        "media_pause" | "media-pause" | "pause" => "media_pause",
        "media_next" | "media-next" | "next" => "media_next",
        "media_prev" | "media-prev" | "media_previous" | "media-previous" | "prev" | "previous" => {
            "media_prev"
        }
        "rewind" | "media_rewind" | "media-rewind" => "rewind",
        "fast_forward" | "fast-forward" | "fastforward" | "ff" | "media_fast_forward"
        | "media-fast-forward" => "fast_forward",
        "channel_up" | "channel-up" | "ch_up" | "ch-up" => "channel_up",
        "channel_down" | "channel-down" | "ch_down" | "ch-down" => "channel_down",
        "mute" | "volume_mute" | "volume-mute" => "mute",
        "captions" | "cc" | "subtitles" => "captions",
        "guide" | "tv_guide" | "tv-guide" => "guide",
        "info" => "info",
        "stem_primary" | "stem-primary" | "crown" | "watch_button" | "watch-button" => {
            "stem_primary"
        }
        "stem_1" | "stem-1" => "stem_1",
        "stem_2" | "stem-2" => "stem_2",
        "stem_3" | "stem-3" => "stem_3",
        "sleep" => "sleep",
        "wakeup" | "wake_up" | "wake-up" | "wake" => "wakeup",
        "recent" | "recents" | "app_switcher" | "app-switcher" => "recent",
        "search" => "search",
        "volume-up" | "volume_up" | "vol-up" | "volup" => "volume-up",
        "volume-down" | "volume_down" | "vol-down" | "voldown" => "volume-down",
        "power" | "lock" => "power",
        "space" => "space",
        "end" => "end",
        "pageup" | "page-up" | "page_up" => "pageup",
        "pagedown" | "page-down" | "page_down" => "pagedown",
        "forward_delete" | "forwarddelete" => "forward_delete",
        other => {
            if let Ok(chord) = crate::macos::parse_macos_key_chord(other) {
                return Ok(chord.canonical_string());
            }
            return Err(CliError::bad_request(
                "bad_request",
                format!(
                    "unsupported key \"{other}\": expected core keys (home, back, enter, backspace, tab, escape, up, down, left, right, recent, search, volume-up, volume-down, power), desktop keys/chords (space, end, pageup, pagedown, f1..f12, cmd+c, cmd+shift+p, ...), TV/D-pad keys (dpad_up, dpad_down, dpad_left, dpad_right, dpad_center, select, ok, menu, play_pause, media_play, media_pause, media_next, media_prev, rewind, fast_forward, channel_up, channel_down, mute, captions, guide, info), or watch keys (stem_primary, crown, watch_button, stem_1, stem_2, stem_3, sleep, wakeup)"
                ),
            ));
        }
    };
    Ok(key.to_string())
}

fn parse_press(args: &[String]) -> Result<Command, CliError> {
    if args.len() != 1 {
        return Err(CliError::bad_request(
            "bad_request",
            "press expects a single key name (e.g. home, back, enter, power)",
        ));
    }
    let key = normalize_press_key_name(&args[0])?;
    Ok(Command::Press { key })
}

fn parse_open(args: &[String]) -> Result<Command, CliError> {
    if args.len() != 1 || args[0].trim().is_empty() {
        return Err(CliError::bad_request(
            "bad_request",
            "open expects a single <app-or-url> argument",
        ));
    }
    Ok(Command::Open {
        target: args[0].trim().to_string(),
    })
}

fn parse_screenshot(args: &[String]) -> Result<Command, CliError> {
    let mut base64 = false;
    let mut path: Option<String> = None;

    for arg in args {
        match arg.as_str() {
            "--base64" => base64 = true,
            other if other.starts_with('-') => {
                return Err(CliError::bad_request(
                    "unsupported_option",
                    format!("unknown option \"{other}\" for screenshot"),
                ));
            }
            other => {
                if path.is_some() {
                    return Err(CliError::bad_request(
                        "bad_request",
                        "screenshot accepts at most one output path",
                    ));
                }
                path = Some(other.to_string());
            }
        }
    }

    Ok(Command::Screenshot { path, base64 })
}

#[allow(clippy::too_many_lines)]
fn parse_cdp(args: &[String]) -> Result<CdpAction, CliError> {
    if args.is_empty() {
        return Err(CliError::bad_request(
            "bad_request",
            "browser expects a subcommand: tabs, ws, url, eval, or call",
        ));
    }
    let sub = args[0].as_str();
    let mut port: Option<u16> = None;
    let mut tab: Option<String> = None;
    let mut protocol: Option<BrowserProtocol> = None;
    let mut cdp_compat = false;
    let mut positionals: Vec<String> = Vec::new();
    let mut idx = 1usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--" {
            positionals.extend(args[idx + 1..].iter().cloned());
            break;
        }
        if arg == "--port" || arg.starts_with("--port=") {
            let val = take_opt_value(args, &mut idx, "--port")?;
            let parsed = val.parse::<u16>().ok().filter(|&p| p > 0).ok_or_else(|| {
                CliError::bad_request("bad_request", "--port must be an integer from 1 to 65535")
            })?;
            port = Some(parsed);
        } else if arg == "--tab" || arg.starts_with("--tab=") {
            let val = take_opt_value(args, &mut idx, "--tab")?;
            set_unique(&mut tab, val, "--tab")?;
        } else if arg == "--protocol" || arg.starts_with("--protocol=") {
            let val = take_opt_value(args, &mut idx, "--protocol")?;
            let parsed = BrowserProtocol::parse(&val)?;
            if protocol.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--protocol is given more than once",
                ));
            }
            protocol = Some(parsed);
        } else if arg == "--cdp-compat" {
            cdp_compat = true;
            idx += 1;
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for browser"),
            ));
        } else {
            positionals.push(args[idx].clone());
            idx += 1;
        }
    }

    if sub != "ws" && (protocol.is_some() || cdp_compat) {
        return Err(CliError::bad_request(
            "bad_request",
            "--protocol and --cdp-compat are only valid with `phone browser ws`",
        ));
    }

    match sub {
        "tabs" => {
            if !positionals.is_empty() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "browser tabs takes no positional arguments",
                ));
            }
            Ok(CdpAction::Tabs { port })
        }
        "ws" => {
            if !positionals.is_empty() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "browser ws takes no positional arguments",
                ));
            }
            if protocol == Some(BrowserProtocol::Webkit) && cdp_compat {
                return Err(CliError::bad_request(
                    "bad_request",
                    "cannot combine --protocol webkit with --cdp-compat",
                ));
            }
            let effective_compat = cdp_compat || protocol == Some(BrowserProtocol::Cdp);
            Ok(CdpAction::Ws {
                port,
                tab,
                protocol,
                cdp_compat: effective_compat,
            })
        }
        "eval" => {
            if positionals.is_empty() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "browser eval requires a JavaScript expression",
                ));
            }
            Ok(CdpAction::Eval {
                expression: positionals.join(" "),
                port,
                tab,
            })
        }
        "url" => {
            if positionals.len() > 1 {
                return Err(CliError::bad_request(
                    "bad_request",
                    "browser url accepts at most one URL argument",
                ));
            }
            Ok(CdpAction::Url {
                target_url: positionals.into_iter().next(),
                port,
                tab,
            })
        }
        "call" => {
            if positionals.is_empty() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "browser call requires a JSON-RPC method name",
                ));
            }
            if positionals.len() > 2 {
                return Err(CliError::bad_request(
                    "bad_request",
                    "browser call accepts <method> and an optional JSON object [params-json]",
                ));
            }
            let method = positionals[0].trim().to_string();
            if method.is_empty() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "browser call method must not be empty",
                ));
            }
            let params = if let Some(raw_params) = positionals.get(1) {
                let parsed: Value = serde_json::from_str(raw_params).map_err(|err| {
                    CliError::bad_request(
                        "bad_request",
                        format!("browser call params must be valid JSON: {err}"),
                    )
                })?;
                if !parsed.is_object() {
                    return Err(CliError::bad_request(
                        "bad_request",
                        "browser call params must be a JSON object (e.g. '{\"depth\":1}')",
                    ));
                }
                parsed
            } else {
                json!({})
            };
            Ok(CdpAction::Call {
                method,
                params,
                port,
                tab,
            })
        }
        other => Err(CliError::bad_request(
            "bad_request",
            format!(
                "unknown browser subcommand \"{other}\": expected tabs, ws, url, eval, or call"
            ),
        )),
    }
}

fn parse_map(args: &[String], mermaid_format: bool) -> Result<MapAction, CliError> {
    if args.is_empty() {
        return Err(CliError::bad_request(
            "bad_request",
            "map expects a subcommand: show, route, validate, sanitize, or record",
        ));
    }
    let sub = args[0].as_str();
    let tail = &args[1..];
    if mermaid_format && sub != "show" {
        return Err(CliError::bad_request(
            "bad_request",
            "unknown --format \"mermaid\": expected compact, markdown, or json",
        ));
    }

    match sub {
        "show" => parse_map_show(tail, mermaid_format),
        "route" => parse_map_route(tail),
        "validate" => parse_map_validate(tail),
        "sanitize" => parse_map_sanitize(tail),
        "record" => parse_map_record(tail),
        other => Err(CliError::bad_request(
            "bad_request",
            format!(
                "unknown map subcommand \"{other}\": expected show, route, validate, sanitize, or record"
            ),
        )),
    }
}

fn parse_map_show(args: &[String], mermaid_format: bool) -> Result<MapAction, CliError> {
    let mut positionals: Vec<String> = Vec::new();
    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--" {
            positionals.extend(args[idx + 1..].iter().cloned());
            break;
        }
        if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for map show"),
            ));
        }
        positionals.push(args[idx].clone());
        idx += 1;
    }
    if positionals.len() != 1 {
        return Err(CliError::bad_request(
            "bad_request",
            "map show expects a single <path> argument",
        ));
    }
    Ok(MapAction::Show {
        input: MapInput::Path {
            path: positionals.remove(0),
            require_json_ext: false,
        },
        format: mermaid_format.then_some(MapShowFormat::Mermaid),
    })
}

fn parse_map_route(args: &[String]) -> Result<MapAction, CliError> {
    let mut to: Option<String> = None;
    let mut app: Option<String> = None;
    let mut from_title: Option<String> = None;
    let mut max_depth: Option<usize> = None;
    let mut positionals: Vec<String> = Vec::new();
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--" {
            positionals.extend(args[idx + 1..].iter().cloned());
            break;
        }
        if arg == "--to" || arg.starts_with("--to=") {
            let val = take_opt_value(args, &mut idx, "--to")?;
            set_unique(&mut to, val, "--to")?;
        } else if arg == "--app" || arg.starts_with("--app=") {
            let val = take_opt_value(args, &mut idx, "--app")?;
            set_unique(&mut app, val, "--app")?;
        } else if arg == "--from-title" || arg.starts_with("--from-title=") {
            let val = take_opt_value(args, &mut idx, "--from-title")?;
            set_unique(&mut from_title, val, "--from-title")?;
        } else if arg == "--max-depth" || arg.starts_with("--max-depth=") {
            let val = take_opt_value(args, &mut idx, "--max-depth")?;
            let parsed = val
                .parse::<usize>()
                .ok()
                .filter(|&d| (1..=8).contains(&d))
                .ok_or_else(|| {
                    CliError::bad_request(
                        "bad_request",
                        "--max-depth must be an integer between 1 and 8",
                    )
                })?;
            max_depth = Some(parsed);
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for map route"),
            ));
        } else {
            positionals.push(args[idx].clone());
            idx += 1;
        }
    }

    if positionals.len() != 1 {
        return Err(CliError::bad_request(
            "bad_request",
            "map route expects a single <path> argument",
        ));
    }
    let target =
        to.ok_or_else(|| CliError::bad_request("bad_request", "map route requires --to <target>"))?;
    Ok(MapAction::Route {
        input: MapInput::Path {
            path: positionals.remove(0),
            require_json_ext: false,
        },
        to: target,
        app,
        from_title,
        max_depth,
    })
}

fn parse_map_validate(args: &[String]) -> Result<MapAction, CliError> {
    let mut strict = false;
    let mut positionals: Vec<String> = Vec::new();
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--" {
            positionals.extend(args[idx + 1..].iter().cloned());
            break;
        }
        if arg == "--strict" {
            strict = true;
            idx += 1;
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for map validate"),
            ));
        } else {
            positionals.push(args[idx].clone());
            idx += 1;
        }
    }

    if positionals.len() != 1 {
        return Err(CliError::bad_request(
            "bad_request",
            "map validate expects a single <path> argument",
        ));
    }
    Ok(MapAction::Validate {
        input: MapInput::Path {
            path: positionals.remove(0),
            require_json_ext: false,
        },
        strict,
    })
}

fn parse_map_sanitize(args: &[String]) -> Result<MapAction, CliError> {
    let mut out_path: Option<String> = None;
    let mut in_place = false;
    let mut drop_points = true;
    let mut positionals: Vec<String> = Vec::new();
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--" {
            positionals.extend(args[idx + 1..].iter().cloned());
            break;
        }
        if arg == "--out" || arg.starts_with("--out=") {
            let val = take_opt_value(args, &mut idx, "--out")?;
            set_unique(&mut out_path, val, "--out")?;
        } else if arg == "--in-place" || arg == "-i" {
            in_place = true;
            idx += 1;
        } else if arg == "--drop-points" {
            drop_points = true;
            idx += 1;
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for map sanitize"),
            ));
        } else {
            positionals.push(args[idx].clone());
            idx += 1;
        }
    }

    if positionals.len() != 1 {
        return Err(CliError::bad_request(
            "bad_request",
            "map sanitize expects a single <in-path> argument",
        ));
    }
    if in_place && out_path.is_some() {
        return Err(CliError::bad_request(
            "bad_request",
            "cannot combine --in-place with --out; pass only one",
        ));
    }

    Ok(MapAction::Sanitize {
        in_path: positionals.remove(0),
        out_path,
        in_place,
        drop_points,
    })
}

fn parse_map_record(args: &[String]) -> Result<MapAction, CliError> {
    let mut out_path: Option<String> = None;
    let mut steps: usize = 10;
    let mut interval_ms: u64 = 1000;
    let mut sanitize = false;
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--out" || arg.starts_with("--out=") {
            let val = take_opt_value(args, &mut idx, "--out")?;
            set_unique(&mut out_path, val, "--out")?;
        } else if arg == "--steps" || arg.starts_with("--steps=") {
            let val = take_opt_value(args, &mut idx, "--steps")?;
            let parsed = val
                .parse::<usize>()
                .ok()
                .filter(|&n| (1..=1000).contains(&n))
                .ok_or_else(|| {
                    CliError::bad_request(
                        "bad_request",
                        "--steps must be an integer between 1 and 1000",
                    )
                })?;
            steps = parsed;
        } else if arg == "--interval-ms" || arg.starts_with("--interval-ms=") {
            let val = take_opt_value(args, &mut idx, "--interval-ms")?;
            let parsed = val
                .parse::<u64>()
                .ok()
                .filter(|&n| (50..=60_000).contains(&n))
                .ok_or_else(|| {
                    CliError::bad_request(
                        "bad_request",
                        "--interval-ms must be an integer between 50 and 60000",
                    )
                })?;
            interval_ms = parsed;
        } else if arg == "--sanitize" {
            sanitize = true;
            idx += 1;
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for map record"),
            ));
        } else {
            return Err(CliError::bad_request(
                "bad_request",
                format!("unexpected positional argument \"{arg}\" for map record"),
            ));
        }
    }

    Ok(MapAction::Record {
        out_path,
        steps,
        interval_ms,
        sanitize,
    })
}

fn parse_walk(args: &[String]) -> Result<WalkSpec, CliError> {
    let mut app: Option<String> = None;
    let mut max_steps: usize = crate::walk::DEFAULT_WALK_MAX_STEPS;
    let mut max_depth: usize = crate::walk::DEFAULT_WALK_MAX_DEPTH;
    let mut out_path: Option<String> = None;
    let mut checkpoint_path: Option<String> = None;
    let mut resume_path: Option<String> = None;
    let mut sanitize = false;
    let mut dry_run = false;
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--app" || arg.starts_with("--app=") {
            let val = take_opt_value(args, &mut idx, "--app")?;
            set_unique(&mut app, val, "--app")?;
        } else if arg == "--max-steps" || arg.starts_with("--max-steps=") {
            let val = take_opt_value(args, &mut idx, "--max-steps")?;
            let parsed = val
                .parse::<usize>()
                .ok()
                .filter(|&n| (1..=500).contains(&n))
                .ok_or_else(|| {
                    CliError::bad_request(
                        "bad_request",
                        "--max-steps must be an integer between 1 and 500",
                    )
                })?;
            max_steps = parsed;
        } else if arg == "--max-depth" || arg.starts_with("--max-depth=") {
            let val = take_opt_value(args, &mut idx, "--max-depth")?;
            let parsed = val
                .parse::<usize>()
                .ok()
                .filter(|&n| (1..=8).contains(&n))
                .ok_or_else(|| {
                    CliError::bad_request(
                        "bad_request",
                        "--max-depth must be an integer between 1 and 8",
                    )
                })?;
            max_depth = parsed;
        } else if arg == "--out" || arg.starts_with("--out=") {
            let val = take_opt_value(args, &mut idx, "--out")?;
            set_unique(&mut out_path, val, "--out")?;
        } else if arg == "--checkpoint" || arg.starts_with("--checkpoint=") {
            let val = take_opt_value(args, &mut idx, "--checkpoint")?;
            set_unique(&mut checkpoint_path, val, "--checkpoint")?;
        } else if arg == "--resume" || arg.starts_with("--resume=") {
            let val = take_opt_value(args, &mut idx, "--resume")?;
            set_unique(&mut resume_path, val, "--resume")?;
        } else if arg == "--sanitize" {
            sanitize = true;
            idx += 1;
        } else if arg == "--dry-run" {
            dry_run = true;
            idx += 1;
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for walk"),
            ));
        } else {
            return Err(CliError::bad_request(
                "bad_request",
                format!("unexpected positional argument \"{arg}\" for walk"),
            ));
        }
    }

    crate::walk::validate_walk_output_paths(
        out_path.as_deref().map(std::path::Path::new),
        checkpoint_path.as_deref().map(std::path::Path::new),
        resume_path.as_deref().map(std::path::Path::new),
    )?;

    Ok(WalkSpec {
        app,
        max_steps,
        max_depth,
        out_path,
        checkpoint_path,
        resume_path,
        sanitize,
        dry_run,
    })
}

fn parse_live(args: &[String]) -> Result<LiveSpec, CliError> {
    let mut port: Option<u16> = None;
    let mut interval_ms: Option<u64> = None;
    let mut read_only = false;
    let mut open = false;
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--port" || arg.starts_with("--port=") {
            if port.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--port is given more than once",
                ));
            }
            let val = take_opt_value(args, &mut idx, "--port")?;
            let parsed = val.parse::<u16>().map_err(|_| {
                CliError::bad_request("bad_request", "--port must be an integer from 0 to 65535")
            })?;
            port = Some(parsed);
        } else if arg == "--interval-ms" || arg.starts_with("--interval-ms=") {
            if interval_ms.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--interval-ms is given more than once",
                ));
            }
            let val = take_opt_value(args, &mut idx, "--interval-ms")?;
            let parsed = val.parse::<u64>().map_err(|_| {
                CliError::bad_request(
                    "bad_request",
                    format!(
                        "--interval-ms must be an integer between {} and {}",
                        crate::live::MIN_LIVE_INTERVAL_MS,
                        crate::live::MAX_LIVE_INTERVAL_MS
                    ),
                )
            })?;
            crate::live::validate_live_interval_ms(parsed)?;
            interval_ms = Some(parsed);
        } else if arg == "--read-only" {
            read_only = true;
            idx += 1;
        } else if arg == "--open" {
            open = true;
            idx += 1;
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for live"),
            ));
        } else {
            return Err(CliError::bad_request(
                "bad_request",
                format!("unexpected positional argument \"{arg}\" for live"),
            ));
        }
    }

    Ok(LiveSpec {
        port,
        interval_ms: interval_ms.unwrap_or(crate::live::DEFAULT_LIVE_INTERVAL_MS),
        read_only,
        open,
    })
}

#[allow(clippy::too_many_lines)]
fn parse_record(args: &[String]) -> Result<RecordSpec, CliError> {
    let mut out_dir: Option<String> = None;
    let mut max_steps: Option<usize> = None;
    let mut interval_ms: Option<u64> = None;
    let mut duration_s: Option<u64> = None;
    let mut video = false;
    let mut audio = false;
    let mut audio_device: Option<String> = None;
    let mut sanitize = false;
    let mut script = false;
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--out" || arg.starts_with("--out=") {
            let val = take_opt_value(args, &mut idx, "--out")?;
            crate::record::validate_record_out_dir(&val)?;
            set_unique(&mut out_dir, val, "--out")?;
        } else if arg == "--max-steps" || arg.starts_with("--max-steps=") {
            if max_steps.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--max-steps is given more than once",
                ));
            }
            let val = take_opt_value(args, &mut idx, "--max-steps")?;
            let parsed = val.parse::<usize>().map_err(|_| {
                CliError::bad_request(
                    "bad_request",
                    format!(
                        "--max-steps must be an integer between {} and {}",
                        crate::record::MIN_RECORD_MAX_STEPS,
                        crate::record::MAX_RECORD_MAX_STEPS
                    ),
                )
            })?;
            crate::record::validate_record_max_steps(parsed)?;
            max_steps = Some(parsed);
        } else if arg == "--interval-ms" || arg.starts_with("--interval-ms=") {
            if interval_ms.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--interval-ms is given more than once",
                ));
            }
            let val = take_opt_value(args, &mut idx, "--interval-ms")?;
            let parsed = val.parse::<u64>().map_err(|_| {
                CliError::bad_request(
                    "bad_request",
                    format!(
                        "--interval-ms must be an integer between {} and {}",
                        crate::record::MIN_RECORD_INTERVAL_MS,
                        crate::record::MAX_RECORD_INTERVAL_MS
                    ),
                )
            })?;
            crate::record::validate_record_interval_ms(parsed)?;
            interval_ms = Some(parsed);
        } else if arg == "--duration-s" || arg.starts_with("--duration-s=") {
            if duration_s.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--duration-s is given more than once",
                ));
            }
            let val = take_opt_value(args, &mut idx, "--duration-s")?;
            let parsed = val.parse::<u64>().map_err(|_| {
                CliError::bad_request(
                    "bad_request",
                    format!(
                        "--duration-s must be an integer between {} and {}",
                        crate::record::MIN_RECORD_DURATION_S,
                        crate::record::MAX_RECORD_DURATION_S
                    ),
                )
            })?;
            crate::record::validate_record_duration_s(parsed)?;
            duration_s = Some(parsed);
        } else if arg == "--video" {
            video = true;
            idx += 1;
        } else if arg == "--audio" {
            audio = true;
            idx += 1;
        } else if arg == "--audio-device" || arg.starts_with("--audio-device=") {
            let val = take_opt_value(args, &mut idx, "--audio-device")?;
            crate::record::validate_record_audio_device(&val)?;
            set_unique(&mut audio_device, val, "--audio-device")?;
        } else if arg == "--sanitize" {
            sanitize = true;
            idx += 1;
        } else if arg == "--script" {
            script = true;
            idx += 1;
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for record"),
            ));
        } else {
            return Err(CliError::bad_request(
                "bad_request",
                format!("unexpected positional argument \"{arg}\" for record"),
            ));
        }
    }

    if audio_device.is_some() && !audio {
        return Err(CliError::bad_request(
            "bad_request",
            "--audio-device requires --audio",
        ));
    }

    Ok(RecordSpec {
        out_dir,
        max_steps: max_steps.unwrap_or(crate::record::DEFAULT_RECORD_MAX_STEPS),
        interval_ms: interval_ms.unwrap_or(crate::record::DEFAULT_RECORD_INTERVAL_MS),
        duration_s,
        video,
        audio,
        audio_device,
        sanitize,
        script,
    })
}

#[allow(clippy::too_many_lines)]
fn parse_watch(args: &[String]) -> Result<WatchSpec, CliError> {
    let mut ocr: Option<WatchOcrMode> = None;
    let mut transcribe: Option<WatchTranscribeMode> = None;
    let mut byok_url: Option<String> = None;
    let mut byok_model: Option<String> = None;
    let mut max_frames: Option<usize> = None;
    let mut fps: Option<f64> = None;
    let mut loop_threshold: Option<usize> = None;
    let mut out_path: Option<String> = None;
    let mut positionals: Vec<String> = Vec::new();
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--" {
            positionals.extend(args[idx + 1..].iter().cloned());
            break;
        }
        if arg == "--ocr" || arg.starts_with("--ocr=") {
            if ocr.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--ocr is given more than once",
                ));
            }
            let val = take_opt_value(args, &mut idx, "--ocr")?;
            ocr = Some(WatchOcrMode::parse(&val)?);
        } else if arg == "--transcribe" || arg.starts_with("--transcribe=") {
            if transcribe.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--transcribe is given more than once",
                ));
            }
            let val = take_opt_value(args, &mut idx, "--transcribe")?;
            transcribe = Some(WatchTranscribeMode::parse(&val)?);
        } else if arg == "--byok-url" || arg.starts_with("--byok-url=") {
            let val = take_opt_value(args, &mut idx, "--byok-url")?;
            set_unique(&mut byok_url, val, "--byok-url")?;
        } else if arg == "--byok-model" || arg.starts_with("--byok-model=") {
            let val = take_opt_value(args, &mut idx, "--byok-model")?;
            set_unique(&mut byok_model, val, "--byok-model")?;
        } else if arg == "--max-frames" || arg.starts_with("--max-frames=") {
            if max_frames.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--max-frames is given more than once",
                ));
            }
            let val = take_opt_value(args, &mut idx, "--max-frames")?;
            let parsed = val.parse::<usize>().map_err(|_| {
                CliError::bad_request(
                    "bad_request",
                    format!(
                        "--max-frames must be an integer between {} and {}",
                        crate::watch::MIN_WATCH_MAX_FRAMES,
                        crate::watch::MAX_WATCH_MAX_FRAMES
                    ),
                )
            })?;
            crate::watch::validate_watch_max_frames(parsed)?;
            max_frames = Some(parsed);
        } else if arg == "--fps" || arg.starts_with("--fps=") {
            if fps.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--fps is given more than once",
                ));
            }
            let val = take_opt_value(args, &mut idx, "--fps")?;
            let parsed = val.parse::<f64>().map_err(|_| {
                CliError::bad_request(
                    "bad_request",
                    format!(
                        "--fps must be a finite number between {} and {}",
                        crate::watch::MIN_WATCH_FPS,
                        crate::watch::MAX_WATCH_FPS
                    ),
                )
            })?;
            crate::watch::validate_watch_fps(parsed)?;
            fps = Some(parsed);
        } else if arg == "--loop-threshold" || arg.starts_with("--loop-threshold=") {
            if loop_threshold.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--loop-threshold is given more than once",
                ));
            }
            let val = take_opt_value(args, &mut idx, "--loop-threshold")?;
            let parsed = val.parse::<usize>().map_err(|_| {
                CliError::bad_request(
                    "bad_request",
                    format!(
                        "--loop-threshold must be an integer between {} and {}",
                        crate::watch::MIN_WATCH_LOOP_THRESHOLD,
                        crate::watch::MAX_WATCH_LOOP_THRESHOLD
                    ),
                )
            })?;
            crate::watch::validate_watch_loop_threshold(parsed)?;
            loop_threshold = Some(parsed);
        } else if arg == "--out" || arg.starts_with("--out=") {
            let val = take_opt_value(args, &mut idx, "--out")?;
            crate::watch::validate_watch_out_path(&val)?;
            set_unique(&mut out_path, val, "--out")?;
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for watch"),
            ));
        } else {
            positionals.push(args[idx].clone());
            idx += 1;
        }
    }

    if positionals.len() != 1 {
        return Err(CliError::bad_request(
            "bad_request",
            "watch expects a single <recording-dir-or-video> argument",
        ));
    }
    let input = positionals.remove(0);
    crate::watch::validate_watch_input_path(&input)?;

    let effective_ocr = ocr.unwrap_or(WatchOcrMode::Auto);
    if effective_ocr == WatchOcrMode::Byok {
        let Some(url) = byok_url.as_deref() else {
            return Err(CliError::bad_request(
                "bad_request",
                "--ocr byok requires --byok-url <url>",
            ));
        };
        let _ = crate::watch::validate_byok_url(url)?;
        let Some(model) = byok_model.as_deref() else {
            return Err(CliError::bad_request(
                "bad_request",
                "--ocr byok requires --byok-model <name>",
            ));
        };
        crate::watch::validate_byok_model(model)?;
    } else if byok_url.is_some() || byok_model.is_some() {
        return Err(CliError::bad_request(
            "bad_request",
            "--byok-url and --byok-model require --ocr byok",
        ));
    }

    Ok(WatchSpec {
        input,
        ocr: effective_ocr,
        transcribe: transcribe.unwrap_or(WatchTranscribeMode::Auto),
        byok_url,
        byok_model,
        max_frames: max_frames.unwrap_or(crate::watch::DEFAULT_WATCH_MAX_FRAMES),
        fps: fps.unwrap_or(crate::watch::DEFAULT_WATCH_FPS),
        loop_threshold: loop_threshold.unwrap_or(crate::watch::DEFAULT_WATCH_LOOP_THRESHOLD),
        out_path,
    })
}

fn parse_wda_port_flag(val: &str, flag: &str) -> Result<u16, CliError> {
    let parsed = val.parse::<u16>().map_err(|_| {
        CliError::bad_request(
            "bad_request",
            format!("{flag} must be an integer between 1 and 65535"),
        )
    })?;
    if flag == "--port" {
        crate::wda::validate_wda_port(parsed)
    } else if parsed == 0 {
        Err(CliError::bad_request(
            "bad_request",
            format!("{flag} must be an integer between 1 and 65535"),
        ))
    } else {
        Ok(parsed)
    }
}

fn parse_wda_timeout_flag(val: &str) -> Result<u64, CliError> {
    let parsed = val.parse::<u64>().map_err(|_| {
        CliError::bad_request(
            "bad_request",
            format!(
                "--timeout-s must be an integer between {} and {}",
                crate::wda::MIN_WDA_TIMEOUT_S,
                crate::wda::MAX_WDA_TIMEOUT_S
            ),
        )
    })?;
    crate::wda::validate_wda_timeout_s(parsed)
}

#[allow(clippy::too_many_lines)]
fn parse_wda(args: &[String]) -> Result<WdaAction, CliError> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(CliError::bad_request(
            "bad_request",
            "wda requires a subcommand: setup, start, stop, or status",
        ));
    };
    let tail = &args[1..];
    match sub {
        "setup" => parse_wda_setup(tail).map(WdaAction::Setup),
        "start" => parse_wda_start(tail).map(WdaAction::Start),
        "stop" => parse_wda_stop(tail).map(WdaAction::Stop),
        "status" => parse_wda_status(tail).map(WdaAction::Status),
        "__serve" => parse_wda_serve(tail).map(WdaAction::Serve),
        other if other.starts_with('-') => Err(CliError::bad_request(
            "bad_request",
            "wda requires a subcommand before flags: setup, start, stop, or status",
        )),
        other => Err(CliError::bad_request(
            "bad_request",
            format!("unknown wda subcommand \"{other}\": expected setup, start, stop, or status"),
        )),
    }
}

fn parse_wda_setup(args: &[String]) -> Result<WdaSetupSpec, CliError> {
    let mut simulator = false;
    let mut team: Option<String> = None;
    let mut bundle_prefix: Option<String> = None;
    let mut wda_source: Option<String> = None;
    let mut rebuild = false;
    let mut timeout_s: Option<u64> = None;
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--simulator" {
            simulator = true;
            idx += 1;
        } else if arg == "--rebuild" {
            rebuild = true;
            idx += 1;
        } else if arg == "--team" || arg.starts_with("--team=") {
            let val = take_opt_value(args, &mut idx, "--team")?;
            let valid = crate::wda::validate_team_id(&val)?;
            set_unique(&mut team, valid, "--team")?;
        } else if arg == "--bundle-prefix" || arg.starts_with("--bundle-prefix=") {
            let val = take_opt_value(args, &mut idx, "--bundle-prefix")?;
            let valid = crate::wda::validate_bundle_prefix(&val)?;
            set_unique(&mut bundle_prefix, valid, "--bundle-prefix")?;
        } else if arg == "--wda-source" || arg.starts_with("--wda-source=") {
            let val = take_opt_value(args, &mut idx, "--wda-source")?;
            set_unique(&mut wda_source, val, "--wda-source")?;
        } else if arg == "--timeout-s" || arg.starts_with("--timeout-s=") {
            if timeout_s.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--timeout-s is given more than once",
                ));
            }
            let val = take_opt_value(args, &mut idx, "--timeout-s")?;
            timeout_s = Some(parse_wda_timeout_flag(&val)?);
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for wda setup"),
            ));
        } else {
            return Err(CliError::bad_request(
                "bad_request",
                format!("unexpected positional argument \"{arg}\" for wda setup"),
            ));
        }
    }

    Ok(WdaSetupSpec {
        simulator,
        team,
        bundle_prefix: bundle_prefix
            .unwrap_or_else(|| crate::wda::DEFAULT_WDA_BUNDLE_PREFIX.to_string()),
        wda_source,
        rebuild,
        timeout_s: timeout_s.unwrap_or(crate::wda::DEFAULT_WDA_TIMEOUT_S),
    })
}

#[allow(clippy::too_many_lines)]
fn parse_wda_start(args: &[String]) -> Result<WdaStartSpec, CliError> {
    let mut port: Option<u16> = None;
    let mut simulator = false;
    let mut team: Option<String> = None;
    let mut bundle_prefix: Option<String> = None;
    let mut wda_source: Option<String> = None;
    let mut rebuild = false;
    let mut foreground = false;
    let mut timeout_s: Option<u64> = None;
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--port" || arg.starts_with("--port=") {
            if port.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--port is given more than once",
                ));
            }
            let val = take_opt_value(args, &mut idx, "--port")?;
            port = Some(parse_wda_port_flag(&val, "--port")?);
        } else if arg == "--simulator" {
            simulator = true;
            idx += 1;
        } else if arg == "--rebuild" {
            rebuild = true;
            idx += 1;
        } else if arg == "--foreground" {
            foreground = true;
            idx += 1;
        } else if arg == "--team" || arg.starts_with("--team=") {
            let val = take_opt_value(args, &mut idx, "--team")?;
            let valid = crate::wda::validate_team_id(&val)?;
            set_unique(&mut team, valid, "--team")?;
        } else if arg == "--bundle-prefix" || arg.starts_with("--bundle-prefix=") {
            let val = take_opt_value(args, &mut idx, "--bundle-prefix")?;
            let valid = crate::wda::validate_bundle_prefix(&val)?;
            set_unique(&mut bundle_prefix, valid, "--bundle-prefix")?;
        } else if arg == "--wda-source" || arg.starts_with("--wda-source=") {
            let val = take_opt_value(args, &mut idx, "--wda-source")?;
            set_unique(&mut wda_source, val, "--wda-source")?;
        } else if arg == "--timeout-s" || arg.starts_with("--timeout-s=") {
            if timeout_s.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--timeout-s is given more than once",
                ));
            }
            let val = take_opt_value(args, &mut idx, "--timeout-s")?;
            timeout_s = Some(parse_wda_timeout_flag(&val)?);
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for wda start"),
            ));
        } else {
            return Err(CliError::bad_request(
                "bad_request",
                format!("unexpected positional argument \"{arg}\" for wda start"),
            ));
        }
    }

    Ok(WdaStartSpec {
        port: port.unwrap_or(crate::wda::DEFAULT_WDA_PORT),
        simulator,
        team,
        bundle_prefix: bundle_prefix
            .unwrap_or_else(|| crate::wda::DEFAULT_WDA_BUNDLE_PREFIX.to_string()),
        wda_source,
        rebuild,
        foreground,
        timeout_s: timeout_s.unwrap_or(crate::wda::DEFAULT_WDA_TIMEOUT_S),
    })
}

fn parse_wda_stop(args: &[String]) -> Result<WdaStopSpec, CliError> {
    let mut port: Option<u16> = None;
    let mut timeout_s: Option<u64> = None;
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--port" || arg.starts_with("--port=") {
            if port.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--port is given more than once",
                ));
            }
            let val = take_opt_value(args, &mut idx, "--port")?;
            port = Some(parse_wda_port_flag(&val, "--port")?);
        } else if arg == "--timeout-s" || arg.starts_with("--timeout-s=") {
            if timeout_s.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--timeout-s is given more than once",
                ));
            }
            let val = take_opt_value(args, &mut idx, "--timeout-s")?;
            timeout_s = Some(parse_wda_timeout_flag(&val)?);
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for wda stop"),
            ));
        } else {
            return Err(CliError::bad_request(
                "bad_request",
                format!("unexpected positional argument \"{arg}\" for wda stop"),
            ));
        }
    }

    Ok(WdaStopSpec {
        port: port.unwrap_or(crate::wda::DEFAULT_WDA_PORT),
        timeout_s: timeout_s.unwrap_or(crate::wda::DEFAULT_WDA_TIMEOUT_S),
    })
}

fn parse_wda_status(args: &[String]) -> Result<WdaStatusSpec, CliError> {
    let mut port: Option<u16> = None;
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--port" || arg.starts_with("--port=") {
            if port.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--port is given more than once",
                ));
            }
            let val = take_opt_value(args, &mut idx, "--port")?;
            port = Some(parse_wda_port_flag(&val, "--port")?);
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for wda status"),
            ));
        } else {
            return Err(CliError::bad_request(
                "bad_request",
                format!("unexpected positional argument \"{arg}\" for wda status"),
            ));
        }
    }

    Ok(WdaStatusSpec {
        port: port.unwrap_or(crate::wda::DEFAULT_WDA_PORT),
    })
}

#[allow(clippy::too_many_lines)]
fn parse_wda_serve(args: &[String]) -> Result<WdaServeSpec, CliError> {
    let mut port: Option<u16> = None;
    let mut remote_port: Option<u16> = None;
    let mut simulator = false;
    let mut team: Option<String> = None;
    let mut bundle_prefix: Option<String> = None;
    let mut wda_source: Option<String> = None;
    let mut derived_data: Option<String> = None;
    let mut instance_id: Option<String> = None;
    let mut log_path: Option<String> = None;
    let mut timeout_s: Option<u64> = None;
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--port" || arg.starts_with("--port=") {
            if port.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--port is given more than once",
                ));
            }
            let val = take_opt_value(args, &mut idx, "--port")?;
            port = Some(parse_wda_port_flag(&val, "--port")?);
        } else if arg == "--remote-port" || arg.starts_with("--remote-port=") {
            if remote_port.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--remote-port is given more than once",
                ));
            }
            let val = take_opt_value(args, &mut idx, "--remote-port")?;
            remote_port = Some(parse_wda_port_flag(&val, "--remote-port")?);
        } else if arg == "--simulator" {
            simulator = true;
            idx += 1;
        } else if arg == "--team" || arg.starts_with("--team=") {
            let val = take_opt_value(args, &mut idx, "--team")?;
            let valid = crate::wda::validate_team_id(&val)?;
            set_unique(&mut team, valid, "--team")?;
        } else if arg == "--bundle-prefix" || arg.starts_with("--bundle-prefix=") {
            let val = take_opt_value(args, &mut idx, "--bundle-prefix")?;
            let valid = crate::wda::validate_bundle_prefix(&val)?;
            set_unique(&mut bundle_prefix, valid, "--bundle-prefix")?;
        } else if arg == "--wda-source" || arg.starts_with("--wda-source=") {
            let val = take_opt_value(args, &mut idx, "--wda-source")?;
            set_unique(&mut wda_source, val, "--wda-source")?;
        } else if arg == "--derived-data" || arg.starts_with("--derived-data=") {
            let val = take_opt_value(args, &mut idx, "--derived-data")?;
            set_unique(&mut derived_data, val, "--derived-data")?;
        } else if arg == "--instance-id" || arg.starts_with("--instance-id=") {
            let val = take_opt_value(args, &mut idx, "--instance-id")?;
            let valid = crate::wda::validate_instance_id(&val)?;
            set_unique(&mut instance_id, valid, "--instance-id")?;
        } else if arg == "--log-path" || arg.starts_with("--log-path=") {
            let val = take_opt_value(args, &mut idx, "--log-path")?;
            set_unique(&mut log_path, val, "--log-path")?;
        } else if arg == "--timeout-s" || arg.starts_with("--timeout-s=") {
            if timeout_s.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--timeout-s is given more than once",
                ));
            }
            let val = take_opt_value(args, &mut idx, "--timeout-s")?;
            timeout_s = Some(parse_wda_timeout_flag(&val)?);
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for wda __serve"),
            ));
        } else {
            return Err(CliError::bad_request(
                "bad_request",
                format!("unexpected positional argument \"{arg}\" for wda __serve"),
            ));
        }
    }

    let resolved_port = port.unwrap_or(crate::wda::DEFAULT_WDA_PORT);
    let resolved_remote = remote_port.unwrap_or(if simulator {
        resolved_port
    } else {
        crate::wda::DEFAULT_WDA_REMOTE_PORT
    });
    let wda_source = wda_source.ok_or_else(|| {
        CliError::bad_request("bad_request", "wda __serve requires --wda-source <dir>")
    })?;
    let derived_data = derived_data.ok_or_else(|| {
        CliError::bad_request("bad_request", "wda __serve requires --derived-data <dir>")
    })?;
    let instance_id = instance_id.ok_or_else(|| {
        CliError::bad_request("bad_request", "wda __serve requires --instance-id <id>")
    })?;

    Ok(WdaServeSpec {
        port: resolved_port,
        remote_port: resolved_remote,
        simulator,
        team,
        bundle_prefix: bundle_prefix
            .unwrap_or_else(|| crate::wda::DEFAULT_WDA_BUNDLE_PREFIX.to_string()),
        wda_source,
        derived_data,
        instance_id,
        log_path,
        timeout_s: timeout_s.unwrap_or(crate::wda::DEFAULT_WDA_TIMEOUT_S),
    })
}

fn parse_skill(args: &[String]) -> Result<SkillAction, CliError> {
    let mut sub: Option<&str> = None;
    let mut agent: Option<SkillAgent> = None;
    let mut scope = SkillScope::User;
    let mut target: Option<String> = None;
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--agent" || arg.starts_with("--agent=") {
            let val = take_opt_value(args, &mut idx, "--agent")?;
            agent = Some(SkillAgent::parse(&val)?);
        } else if arg == "--scope" || arg.starts_with("--scope=") {
            let val = take_opt_value(args, &mut idx, "--scope")?;
            scope = SkillScope::parse(&val)?;
        } else if arg == "--target"
            || arg.starts_with("--target=")
            || arg == "--dir"
            || arg.starts_with("--dir=")
        {
            let flag = if arg.starts_with("--dir") {
                "--dir"
            } else {
                "--target"
            };
            let val = take_opt_value(args, &mut idx, flag)?;
            set_unique(&mut target, val, "--target")?;
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for skill"),
            ));
        } else if sub.is_none() {
            sub = Some(arg);
            idx += 1;
        } else {
            return Err(CliError::bad_request(
                "bad_request",
                format!("unexpected positional argument \"{arg}\" for skill"),
            ));
        }
    }

    match sub.unwrap_or("show") {
        "show" => {
            if agent.is_some() || target.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "--agent, --target, and --dir are only valid with `phone skill install`",
                ));
            }
            Ok(SkillAction::Show)
        }
        "install" => Ok(SkillAction::Install {
            agent,
            scope,
            target,
        }),
        other => Err(CliError::bad_request(
            "bad_request",
            format!("unknown skill subcommand \"{other}\": expected show or install"),
        )),
    }
}

fn parse_android(args: &[String]) -> Result<AndroidAction, CliError> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(CliError::bad_request(
            "bad_request",
            "android requires a subcommand: pair <host:port> <code>",
        ));
    };
    if !sub.eq_ignore_ascii_case("pair") {
        return Err(CliError::bad_request(
            "bad_request",
            format!("unknown android subcommand \"{sub}\": expected pair"),
        ));
    }
    let tail = &args[1..];
    let mut code_env: Option<String> = None;
    let mut positionals: Vec<String> = Vec::new();
    let mut idx = 0usize;
    while idx < tail.len() {
        let arg = tail[idx].as_str();
        if arg == "--" {
            positionals.extend(tail[idx + 1..].iter().cloned());
            break;
        }
        if arg == "--code-env" || arg.starts_with("--code-env=") {
            let val = take_opt_value(tail, &mut idx, "--code-env")?;
            crate::mcp::validate_env_var_name(&val)?;
            set_unique(&mut code_env, val, "--code-env")?;
        } else if arg.starts_with('-') {
            return Err(CliError::bad_request(
                "unsupported_option",
                format!("unknown option \"{arg}\" for android pair"),
            ));
        } else {
            positionals.push(tail[idx].clone());
            idx += 1;
        }
    }

    let Some(host_port_raw) = positionals.first() else {
        return Err(CliError::bad_request(
            "bad_request",
            "android pair requires <host:port> <code> (or --code-env <ENV_VAR>)",
        ));
    };
    let host_port = host_port_raw.trim().to_string();
    if !crate::direct_adb::is_wireless_adb_target(&host_port) {
        return Err(CliError::bad_request(
            "bad_request",
            format!(
                "invalid Wireless ADB pairing address \"{host_port}\": expected host:port (for example 192.168.1.42:37123)"
            ),
        ));
    }

    let code = if let Some(env_name) = code_env {
        if positionals.len() > 1 {
            return Err(CliError::bad_request(
                "bad_request",
                "cannot pass both a positional pairing code and --code-env",
            ));
        }
        std::env::var(&env_name)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                CliError::bad_request(
                    "bad_request",
                    format!("environment variable {env_name} is unset or empty"),
                )
            })?
    } else if let Some(raw_code) = positionals.get(1) {
        if positionals.len() > 2 {
            return Err(CliError::bad_request(
                "bad_request",
                "unexpected extra arguments for android pair",
            ));
        }
        raw_code.trim().to_string()
    } else if let Ok(env_code) = std::env::var("PHONE_CLI_PAIRING_CODE") {
        env_code.trim().to_string()
    } else {
        return Err(CliError::bad_request(
            "bad_request",
            "android pair requires a pairing code (<host:port> <code>, --code-env <ENV_VAR>, or PHONE_CLI_PAIRING_CODE)",
        ));
    };

    if code.is_empty() || code.chars().any(char::is_control) {
        return Err(CliError::bad_request(
            "bad_request",
            "pairing code must be non-empty without control characters",
        ));
    }

    Ok(AndroidAction::Pair { host_port, code })
}

fn parse_daemon(args: &[String]) -> Result<DaemonAction, CliError> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(CliError::bad_request(
            "bad_request",
            "daemon requires a subcommand: start, stop, or status",
        ));
    };
    let tail = &args[1..];
    match sub {
        "start" | "__serve" => {
            let is_serve = sub == "__serve";
            let mut idle_secs: Option<u64> = None;
            let mut foreground = false;
            let mut idx = 0usize;
            while idx < tail.len() {
                let arg = tail[idx].as_str();
                if arg == "--idle-secs" || arg.starts_with("--idle-secs=") {
                    let raw = take_opt_value(tail, &mut idx, "--idle-secs")?;
                    if idle_secs.is_some() {
                        return Err(CliError::bad_request(
                            "bad_request",
                            "--idle-secs is given more than once",
                        ));
                    }
                    let parsed = raw.trim().parse::<u64>().map_err(|_| {
                        CliError::bad_request(
                            "bad_request",
                            format!(
                                "invalid --idle-secs \"{raw}\": expected integer in 0..={}",
                                crate::daemon::MAX_DAEMON_IDLE_SECS
                            ),
                        )
                    })?;
                    if parsed > crate::daemon::MAX_DAEMON_IDLE_SECS {
                        return Err(CliError::bad_request(
                            "bad_request",
                            format!(
                                "--idle-secs {parsed} exceeds maximum of {}",
                                crate::daemon::MAX_DAEMON_IDLE_SECS
                            ),
                        ));
                    }
                    idle_secs = Some(parsed);
                } else if arg == "--foreground" && !is_serve {
                    foreground = true;
                    idx += 1;
                } else if arg.starts_with('-') {
                    return Err(CliError::bad_request(
                        "unsupported_option",
                        format!("unknown option \"{arg}\" for daemon {sub}"),
                    ));
                } else {
                    return Err(CliError::bad_request(
                        "bad_request",
                        format!("unexpected argument \"{arg}\" for daemon {sub}"),
                    ));
                }
            }
            let resolved_idle = idle_secs.unwrap_or(crate::daemon::DEFAULT_DAEMON_IDLE_SECS);
            if is_serve {
                Ok(DaemonAction::Serve {
                    idle_secs: resolved_idle,
                })
            } else {
                Ok(DaemonAction::Start {
                    idle_secs: resolved_idle,
                    foreground,
                })
            }
        }
        "stop" => {
            if let Some(extra) = tail.first() {
                return Err(CliError::bad_request(
                    "bad_request",
                    format!("unexpected argument \"{extra}\" for daemon stop"),
                ));
            }
            Ok(DaemonAction::Stop)
        }
        "status" => {
            if let Some(extra) = tail.first() {
                return Err(CliError::bad_request(
                    "bad_request",
                    format!("unexpected argument \"{extra}\" for daemon status"),
                ));
            }
            Ok(DaemonAction::Status)
        }
        other => Err(CliError::bad_request(
            "bad_request",
            format!("unknown daemon subcommand \"{other}\": expected start, stop, or status"),
        )),
    }
}

fn validate_ref_syntax(raw: &str, seq: Option<u64>) -> Result<(), CliError> {
    parse_snapshot_ref(raw, seq)
        .map_err(|err| CliError::bad_request("invalid_ref", err.to_string()))?;
    Ok(())
}

fn parse_coord(raw: &str, label: &str) -> Result<i32, CliError> {
    let val = raw.parse::<i32>().map_err(|_| {
        CliError::bad_request(
            "bad_request",
            format!("{label} must be an integer (got \"{raw}\")"),
        )
    })?;
    if val < 0 {
        return Err(CliError::bad_request(
            "bad_request",
            format!("{label} must be non-negative (got {val})"),
        ));
    }
    Ok(val)
}
