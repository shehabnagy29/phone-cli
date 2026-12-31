//! Compact text and structured JSON output helpers plus base64 utilities.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::io::{self, IsTerminal as _, Write as _};

use lusor_drivers::interact::{compute_occluders, InteractElement, SnapshotScreen, StaleRefError};
use lusor_format::trim_js_whitespace;
use serde::Serialize;
use serde_json::{json, Value};

/// Process exit code for success.
pub const EXIT_OK: u8 = 0;
/// Process exit code for runtime, driver, or check failures.
pub const EXIT_RUNTIME: u8 = 1;
/// Process exit code for invalid CLI arguments or bad requests.
pub const EXIT_BAD_REQUEST: u8 = 2;

/// Structured CLI error surfaced as compact text or `{ ok: false, code, error, screen? }`.
#[derive(Debug, Clone)]
pub struct CliError {
    /// Exit code returned to the OS (`EXIT_BAD_REQUEST` or `EXIT_RUNTIME`).
    pub exit_code: u8,
    /// Stable machine-readable error code (`bad_request`, `stale_ref`, `unauthorized`, ...).
    pub code: String,
    /// Human-readable error message.
    pub message: String,
    /// Optional fresh snapshot carried by `stale_ref`.
    pub screen: Option<Box<SnapshotScreen>>,
    /// Optional actionable hint.
    pub hint: Option<String>,
}

impl CliError {
    /// Constructs an invalid-argument error (exit code 2).
    #[must_use]
    pub fn bad_request(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            exit_code: EXIT_BAD_REQUEST,
            code: code.into(),
            message: message.into(),
            screen: None,
            hint: None,
        }
    }

    /// Constructs a runtime or driver error (exit code 1).
    #[must_use]
    pub fn runtime(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            exit_code: EXIT_RUNTIME,
            code: code.into(),
            message: message.into(),
            screen: None,
            hint: None,
        }
    }

    /// Constructs a `stale_ref` error carrying a fresh snapshot when available.
    #[must_use]
    pub fn from_stale_ref(err: StaleRefError) -> Self {
        Self {
            exit_code: EXIT_RUNTIME,
            code: "stale_ref".to_string(),
            message: err.reason,
            screen: err.screen.map(Box::new),
            hint: Some("reselect a ref from the fresh snapshot and retry".to_string()),
        }
    }

    /// Attaches an optional remediation hint.
    #[must_use]
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Serializes the error into the canonical `--json` error envelope.
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("ok".to_string(), json!(false));
        obj.insert("code".to_string(), json!(self.code));
        obj.insert("error".to_string(), json!(self.message));
        if let Some(hint) = &self.hint {
            obj.insert("hint".to_string(), json!(hint));
        }
        if let Some(screen) = &self.screen {
            obj.insert("screen".to_string(), snapshot_to_json(screen, false));
        }
        Value::Object(obj)
    }

    /// Formats the error as compact plain text.
    #[must_use]
    pub fn to_compact_text(&self) -> String {
        let mut out = format!("error [{}]: {}", self.code, self.message);
        if let Some(hint) = &self.hint {
            let _ = write!(out, "\nhint: {hint}");
        }
        if let Some(screen) = &self.screen {
            out.push('\n');
            out.push_str(&format_snapshot_compact(screen, false));
        }
        out
    }
}

/// Command execution payload rendered as compact text, Markdown, or JSON.
#[derive(Debug, Clone)]
pub struct CommandOutput {
    /// Text representation (compact or Markdown).
    pub text: String,
    /// Structured JSON fields merged with `"ok": true`.
    pub json: Value,
    /// Process exit code (defaults to [`EXIT_OK`]).
    pub exit_code: u8,
    /// Suppresses final emission when the command already flushed output (e.g. long-lived bridge).
    pub(crate) emitted: bool,
}

impl CommandOutput {
    /// Creates a successful [`CommandOutput`] with exit code `0`.
    #[must_use]
    pub fn ok(text: impl Into<String>, json: Value) -> Self {
        Self {
            text: text.into(),
            json,
            exit_code: EXIT_OK,
            emitted: false,
        }
    }

    /// Overrides the exit code while keeping structured output.
    #[must_use]
    pub const fn with_exit_code(mut self, exit_code: u8) -> Self {
        self.exit_code = exit_code;
        self
    }

    /// Marks this output as already written and flushed to stdout.
    #[must_use]
    pub const fn mark_emitted(mut self) -> Self {
        self.emitted = true;
        self
    }

    /// Renders the final `--json` payload with `"ok": true` (or `false` when `exit_code != 0`).
    #[must_use]
    pub fn to_json_envelope(&self) -> Value {
        let ok = self.exit_code == EXIT_OK;
        match &self.json {
            Value::Object(map) => {
                let mut merged = serde_json::Map::with_capacity(map.len() + 1);
                if !map.contains_key("ok") {
                    merged.insert("ok".to_string(), json!(ok));
                }
                for (k, v) in map {
                    merged.insert(k.clone(), v.clone());
                }
                Value::Object(merged)
            }
            other => json!({ "ok": ok, "data": other }),
        }
    }
}

/// Writes plain text to stdout, appending a trailing newline when absent, and flushes.
#[must_use]
pub fn write_stdout_line(text: &str) -> u8 {
    let mut stdout = io::stdout().lock();
    let res = if text.is_empty() {
        Ok(())
    } else if text.ends_with('\n') {
        stdout
            .write_all(text.as_bytes())
            .and_then(|()| stdout.flush())
    } else {
        writeln!(stdout, "{text}").and_then(|()| stdout.flush())
    };
    if res.is_err() {
        EXIT_RUNTIME
    } else {
        EXIT_OK
    }
}

/// Writes plain text to stderr, appending a trailing newline when absent.
pub fn write_stderr_line(text: &str) {
    let mut stderr = io::stderr().lock();
    if text.ends_with('\n') {
        let _ = stderr.write_all(text.as_bytes());
    } else {
        let _ = writeln!(stderr, "{text}");
    }
}

/// Writes a serializable value as pretty JSON to stdout.
#[must_use]
pub fn write_json_stdout<T: Serialize>(value: &T, exit_code: u8) -> u8 {
    match serde_json::to_string_pretty(value) {
        Ok(encoded) => {
            if write_stdout_line(&encoded) == EXIT_OK {
                exit_code
            } else {
                EXIT_RUNTIME
            }
        }
        Err(err) => {
            write_stderr_line(&format!("error [serialize_error]: {err}"));
            EXIT_RUNTIME
        }
    }
}

/// Environment and terminal signals evaluated by [`should_emit_interactive_notice_with`]
/// to keep optional update banners and interactive stderr notices silent for coding agents,
/// piped subprocesses, CI runs, JSON mode, and MCP sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct InteractiveNoticeContext {
    /// Whether stdout is attached to an interactive terminal.
    pub stdout_is_terminal: bool,
    /// Whether stderr is attached to an interactive terminal.
    pub stderr_is_terminal: bool,
    /// Whether JSON output (`--json` or `--format json`) was requested.
    pub json_mode: bool,
    /// Whether the command is running in MCP server mode (`phone mcp`).
    pub mcp_mode: bool,
}

const INTERACTIVE_NOTICE_DISABLE_ENV_VARS: [&str; 3] =
    ["CI", "NO_UPDATE_NOTIFIER", "PHONE_CLI_NO_UPDATE_NOTIFIER"];

fn env_flag_truthy(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty()
        && !trimmed.eq_ignore_ascii_case("0")
        && !trimmed.eq_ignore_ascii_case("false")
}

/// Returns `true` when raw CLI arguments request JSON output (`--json`, `--format json`,
/// or `--format=json`) before any `--` argument separator.
#[must_use]
pub fn args_request_json(args: &[String]) -> bool {
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            break;
        }
        if arg == "--json" || arg.eq_ignore_ascii_case("--format=json") {
            return true;
        }
        if arg == "--format"
            && args
                .get(i + 1)
                .is_some_and(|v| v.eq_ignore_ascii_case("json"))
        {
            return true;
        }
        i += 1;
    }
    false
}

/// Returns `true` when raw CLI arguments invoke `phone mcp` (skipping global flag values)
/// before any `--` argument separator.
#[must_use]
pub fn args_request_mcp(args: &[String]) -> bool {
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            break;
        }
        if matches!(
            arg,
            "-d" | "--device"
                | "--platform"
                | "--ios-host"
                | "--wda-url"
                | "--vphone-sock"
                | "--vphone-url"
                | "--x86sim-bin"
                | "--x86sim-url"
                | "--x86sim-sock"
                | "--daemon-sock"
                | "--session"
                | "--id"
                | "--lease"
                | "--wait-secs"
                | "--format"
        ) {
            i += 2;
            continue;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        return arg.eq_ignore_ascii_case("mcp");
    }
    false
}

/// Pure, deterministic predicate deciding whether optional CLI update banners or
/// interactive notices may be emitted to stderr.
///
/// Returns `true` only when both stdout and stderr are terminals, neither JSON nor MCP
/// mode is active, and none of `CI`, `NO_UPDATE_NOTIFIER`, or
/// `PHONE_CLI_NO_UPDATE_NOTIFIER` is set to a truthy value.
#[must_use]
pub fn should_emit_interactive_notice_with<F>(ctx: InteractiveNoticeContext, mut get_env: F) -> bool
where
    F: FnMut(&str) -> Option<String>,
{
    if !ctx.stdout_is_terminal || !ctx.stderr_is_terminal || ctx.json_mode || ctx.mcp_mode {
        return false;
    }
    for key in INTERACTIVE_NOTICE_DISABLE_ENV_VARS {
        if get_env(key).as_deref().is_some_and(env_flag_truthy) {
            return false;
        }
    }
    true
}

/// Returns `true` only when the current process is an interactive human terminal where
/// optional update banners or Ctrl-C hints are safe to emit on stderr.
///
/// Always returns `false` when stdout or stderr is non-TTY/piped, in JSON mode, in MCP
/// mode, or when `CI`, `NO_UPDATE_NOTIFIER`, or `PHONE_CLI_NO_UPDATE_NOTIFIER` is set.
#[must_use]
pub fn should_emit_interactive_notice(json_mode: bool, mcp_mode: bool) -> bool {
    let ctx = InteractiveNoticeContext {
        stdout_is_terminal: io::stdout().is_terminal(),
        stderr_is_terminal: io::stderr().is_terminal(),
        json_mode,
        mcp_mode,
    };
    should_emit_interactive_notice_with(ctx, |k| std::env::var(k).ok())
}

/// Evaluates [`should_emit_interactive_notice`] directly from raw CLI arguments (checking
/// `--json`, `--format json`, and `mcp`) plus terminal and environment checks.
#[must_use]
pub fn should_emit_interactive_notice_for_args(args: &[String]) -> bool {
    should_emit_interactive_notice(args_request_json(args), args_request_mcp(args))
}

/// Emits an optional interactive notice to stderr only when
/// [`should_emit_interactive_notice`] returns `true`.
pub fn emit_interactive_notice(text: &str, json_mode: bool, mcp_mode: bool) {
    if should_emit_interactive_notice(json_mode, mcp_mode) {
        write_stderr_line(text);
    }
}

/// Emits a [`CommandOutput`] in either text or `--json` mode.
#[must_use]
pub fn emit_output(output: &CommandOutput, json_mode: bool) -> u8 {
    if output.emitted {
        return output.exit_code;
    }
    if json_mode {
        write_json_stdout(&output.to_json_envelope(), output.exit_code)
    } else if output.exit_code == EXIT_OK {
        write_stdout_line(&output.text)
    } else {
        let _ = write_stdout_line(&output.text);
        output.exit_code
    }
}

/// Emits a [`CliError`] in either compact text (to stderr) or `--json` (to stdout).
#[must_use]
pub fn emit_error(err: &CliError, json_mode: bool) -> u8 {
    if json_mode {
        write_json_stdout(&err.to_json_value(), err.exit_code)
    } else {
        write_stderr_line(&err.to_compact_text());
        err.exit_code
    }
}

/// Returns `true` when an element is likely interactive based on its class and state alone.
#[must_use]
pub fn is_element_interactive(el: &InteractElement) -> bool {
    let lower = el.class.to_ascii_lowercase();
    if lower.contains("button")
        || lower.contains("edittext")
        || lower.contains("textfield")
        || lower.contains("textarea")
        || lower.contains("combobox")
        || lower.contains("securetextfield")
        || lower.contains("searchfield")
        || lower.contains("textinput")
        || lower.contains("autocompletetextview")
        || lower.contains("checkedtextview")
        || lower.contains("xcuielementtypetextview")
        || lower == "uitextview"
        || lower.contains("switch")
        || lower.contains("checkbox")
        || lower.contains("radiobutton")
        || lower.contains("toggle")
        || lower.contains("slider")
        || lower.contains("seekbar")
        || lower.contains("picker")
        || lower.contains("link")
        || lower.contains("tab")
        || lower.contains("menuitem")
        || lower.contains("menubaritem")
        || lower.contains("disclosuretriangle")
        || lower.contains("incrementor")
        || lower.contains("segmentedcontrol")
        || lower.contains("colorwell")
        || lower.contains("cell")
    {
        return true;
    }
    el.checked == Some(true)
        || el.selected == Some(true)
        || el.focused == Some(true)
        || el.range.is_some()
}

/// The XML parser puts a verified wrapper name on the control's own
/// formatted line. Use it for display only, never for selector matching.
pub(crate) fn display_elements(
    screen: &SnapshotScreen,
    interactive: bool,
) -> impl Iterator<Item = std::borrow::Cow<'_, InteractElement>> {
    use std::borrow::Cow;
    let mut lines = screen
        .formatted
        .as_deref()
        .filter(|_| interactive)
        .unwrap_or_default()
        .lines()
        .peekable();
    if lines
        .peek()
        .is_some_and(|line| line.starts_with("Text escapes: "))
    {
        lines.next();
    }
    screen.elements.iter().map(move |element| {
        let line = lines.next().unwrap_or_default().trim_start();
        if element.text.is_some()
            || element.desc.is_some()
            || !line.starts_with('[')
            || !element.class.starts_with("android.")
        {
            return Cow::Borrowed(element);
        }
        // Default format places a JSON string after the tag, before state and bounds.
        let Some((_, quoted)) = line.split_once(" /> ").filter(|(_, s)| s.starts_with('"')) else {
            return Cow::Borrowed(element);
        };
        let Some(Ok(name)) = serde_json::Deserializer::from_str(quoted)
            .into_iter::<String>()
            .next()
        else {
            return Cow::Borrowed(element);
        };
        let mut display = element.clone();
        display.text = Some(name);
        Cow::Owned(display)
    })
}

/// Extracts per-element native interactivity flags when `screen.formatted` carries a 1-to-1
/// `lusor-format` default tree (where interactive Android nodes carry a `[N]<Class ...` prefix).
pub(crate) fn parse_formatted_interactivity(screen: &SnapshotScreen) -> Option<Vec<bool>> {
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

    let mut flags = Vec::with_capacity(node_lines.len());
    for line in node_lines {
        let trimmed = line.trim_start();
        if trimmed.starts_with('<') {
            flags.push(false);
        } else if let Some(rest) = trimmed.strip_prefix('[') {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if digits > 0 && rest[digits..].starts_with("]<") {
                flags.push(true);
            } else {
                return None;
            }
        } else {
            return None;
        }
    }
    Some(flags)
}

pub(crate) fn is_snapshot_element_interactive(
    el: &InteractElement,
    idx: usize,
    native_flags: Option<&[bool]>,
) -> bool {
    native_flags
        .and_then(|flags| flags.get(idx).copied())
        .unwrap_or(false)
        || is_element_interactive(el)
}

/// Maps a native widget class name to a short, token-efficient role label.
#[must_use]
pub fn short_role(class: &str) -> &'static str {
    let lower = class.to_ascii_lowercase();
    if lower.contains("securetextfield") || lower.contains("password") {
        "password"
    } else if lower.contains("searchfield") || lower.contains("searchbar") {
        "search"
    } else if lower.contains("edittext")
        || lower.contains("textfield")
        || lower.contains("textarea")
        || lower.contains("combobox")
        || lower.contains("textinput")
        || lower.contains("autocompletetextview")
        || lower.contains("xcuielementtypetextview")
        || lower == "uitextview"
    {
        "input"
    } else if lower.contains("checkbox") {
        "checkbox"
    } else if lower.contains("switch") || lower.contains("toggle") {
        "switch"
    } else if lower.contains("radiobutton") {
        "radio"
    } else if lower.contains("slider") || lower.contains("seekbar") {
        "slider"
    } else if lower.contains("picker") {
        "picker"
    } else if lower.contains("button") || lower.contains("disclosuretriangle") {
        "button"
    } else if lower.contains("menuitem") || lower.contains("menubaritem") {
        "menu"
    } else if lower.contains("link") {
        "link"
    } else if lower.contains("tab") {
        "tab"
    } else if lower.contains("image") || lower.contains("icon") {
        "image"
    } else if lower.contains("statictext") || lower.contains("textview") {
        "text"
    } else if lower.contains("cell") {
        "cell"
    } else {
        "view"
    }
}

fn is_android_snapshot(screen: &SnapshotScreen) -> bool {
    screen.elements.iter().any(|el| {
        el.class.starts_with("android.")
            || el.class.starts_with("androidx.")
            || el.class.starts_with("com.android.")
            || el.class.starts_with("com.google.android.")
            || el.id.as_deref().is_some_and(|id| id.contains(":id/"))
    })
}

fn snapshot_occluders(screen: &SnapshotScreen) -> Vec<Option<usize>> {
    if !is_android_snapshot(screen) {
        return Vec::new();
    }
    let screen_size = screen
        .size
        .map(|s| (f64::from(s.width), f64::from(s.height)));
    compute_occluders(&screen.elements, screen_size)
}

fn resolve_occluder_ref(screen: &SnapshotScreen, occ_idx: usize) -> Cow<'_, str> {
    match screen
        .elements
        .get(occ_idx)
        .and_then(|el| el.r#ref.as_deref())
        .filter(|r| !r.is_empty())
    {
        Some(r) => Cow::Borrowed(r),
        None => Cow::Owned(format!("e{occ_idx}")),
    }
}

/// Formats a [`SnapshotScreen`] into compact, token-efficient lines (`[e0] button "Settings"`).
#[must_use]
pub fn format_snapshot_compact(screen: &SnapshotScreen, interactive_only: bool) -> String {
    let mut out = String::new();
    let _ = write!(out, "seq={}", screen.seq);
    if let Some(app) = &screen.app {
        let trimmed = trim_js_whitespace(app);
        if !trimmed.is_empty() {
            let _ = write!(out, " app={trimmed}");
        }
    }
    if let Some(size) = screen.size {
        let _ = write!(out, " screen={}x{}", size.width, size.height);
    }

    let native_flags = interactive_only
        .then(|| parse_formatted_interactivity(screen))
        .flatten();
    let occluders = snapshot_occluders(screen);

    let mut shown = 0usize;
    for (idx, element) in
        display_elements(screen, interactive_only && native_flags.is_some()).enumerate()
    {
        let el = element.as_ref();
        if interactive_only && !is_snapshot_element_interactive(el, idx, native_flags.as_deref()) {
            continue;
        }
        let ref_tok = el.r#ref.as_deref().unwrap_or("");
        let fallback_ref;
        let ref_label = if ref_tok.is_empty() {
            fallback_ref = format!("e{idx}");
            fallback_ref.as_str()
        } else {
            ref_tok
        };
        let role = short_role(&el.class);
        let label = el.semantic_label();

        out.push('\n');
        let _ = write!(out, "[{ref_label}] {role}");
        if let Some(text) = label {
            let escaped = escape_inline(&text);
            let _ = write!(out, " \"{escaped}\"");
        }
        if let Some(val) = &el.value {
            let trimmed = trim_js_whitespace(val);
            if !trimmed.is_empty() {
                let escaped = escape_inline(trimmed);
                let _ = write!(out, " value=\"{escaped}\"");
            }
        }
        if el.checked == Some(true) {
            out.push_str(" checked");
        }
        if el.selected == Some(true) {
            out.push_str(" selected");
        }
        if el.disabled == Some(true) {
            out.push_str(" disabled");
        }
        if el.focused == Some(true) {
            out.push_str(" [focused]");
        }
        if let Some(occ_idx) = occluders.get(idx).copied().flatten() {
            let occ_ref = resolve_occluder_ref(screen, occ_idx);
            let _ = write!(out, " [occluded by {occ_ref}]");
        }
        shown += 1;
    }

    if shown == 0 {
        out.push_str("\n(no elements)");
    }
    out
}

/// Formats a [`SnapshotScreen`] into clean, deterministic, zero-LLM-key Markdown.
///
/// Emits a `# <app>` header, `seq` and screen dimensions metadata, and readable text and
/// interactive elements in reading order with `[eN]` refs, values, and state badges
/// (`checked`, `selected`, `disabled`), deduplicating identical `text`/`desc` labels and
/// skipping empty layout wrappers.
#[must_use]
pub fn format_snapshot_markdown(screen: &SnapshotScreen, interactive_only: bool) -> String {
    let mut out = String::new();
    let header = screen
        .app
        .as_deref()
        .map(trim_js_whitespace)
        .filter(|s| !s.is_empty())
        .unwrap_or("Screen");
    let _ = writeln!(out, "# {}", escape_markdown_inline(header));
    out.push('\n');

    let _ = write!(out, "> seq: {}", screen.seq);
    if let Some(size) = screen.size {
        let _ = write!(out, " | screen: {}x{}", size.width, size.height);
    }

    let native_flags = parse_formatted_interactivity(screen);
    let occluders = snapshot_occluders(screen);
    let mut shown = 0usize;
    let mut last_static_key: Option<String> = None;

    for (idx, element) in
        display_elements(screen, interactive_only && native_flags.is_some()).enumerate()
    {
        let el = element.as_ref();
        let interactive = is_snapshot_element_interactive(el, idx, native_flags.as_deref());
        if interactive_only && !interactive {
            continue;
        }
        let occluded_by = occluders
            .get(idx)
            .copied()
            .flatten()
            .map(|occ_idx| resolve_occluder_ref(screen, occ_idx));
        if append_markdown_element(
            &mut out,
            el,
            idx,
            interactive,
            shown == 0,
            &mut last_static_key,
            occluded_by.as_deref(),
        ) {
            shown += 1;
        }
    }

    if shown == 0 {
        out.push_str("\n\n_(no elements)_");
    }
    out
}

fn append_markdown_element(
    out: &mut String,
    el: &InteractElement,
    idx: usize,
    interactive: bool,
    first_item: bool,
    last_static_key: &mut Option<String>,
    occluded_by: Option<&str>,
) -> bool {
    let text = el
        .text
        .as_deref()
        .map(trim_js_whitespace)
        .filter(|s| !s.is_empty());
    let desc = el
        .desc
        .as_deref()
        .map(trim_js_whitespace)
        .filter(|s| !s.is_empty());
    let val = el
        .value
        .as_deref()
        .map(trim_js_whitespace)
        .filter(|s| !s.is_empty());
    let has_state = el.checked == Some(true)
        || el.selected == Some(true)
        || el.disabled == Some(true)
        || el.focused == Some(true);

    if !interactive && text.is_none() && desc.is_none() && val.is_none() && !has_state {
        return false;
    }

    let (primary_label, secondary_desc) = match (text, desc) {
        (Some(t), Some(d)) if t.eq_ignore_ascii_case(d) => (Some(t), None),
        (Some(t), Some(d)) => (Some(t), Some(d)),
        (Some(t), None) => (Some(t), None),
        (None, Some(d)) => (Some(d), None),
        (None, None) => (
            el.id
                .as_deref()
                .map(trim_js_whitespace)
                .filter(|s| !s.is_empty() && interactive),
            None,
        ),
    };

    if interactive {
        *last_static_key = None;
    } else {
        let dedup_key = format!(
            "{}|{}|{}",
            primary_label.unwrap_or("").to_ascii_lowercase(),
            secondary_desc.unwrap_or("").to_ascii_lowercase(),
            val.unwrap_or("").to_ascii_lowercase()
        );
        if last_static_key.as_deref() == Some(dedup_key.as_str()) {
            return false;
        }
        *last_static_key = Some(dedup_key);
    }

    let ref_tok = el.r#ref.as_deref().unwrap_or("");
    let fallback_ref;
    let ref_label = if ref_tok.is_empty() {
        fallback_ref = format!("e{idx}");
        fallback_ref.as_str()
    } else {
        ref_tok
    };
    let role = short_role(&el.class);

    if first_item {
        out.push('\n');
    }
    out.push('\n');

    if interactive {
        let _ = write!(out, "- **[{ref_label}]** `{role}`");
    } else if role == "text" || role == "view" {
        let _ = write!(out, "- [{ref_label}]");
    } else {
        let _ = write!(out, "- [{ref_label}] `{role}`");
    }

    if let Some(lbl) = primary_label {
        let _ = write!(out, " {}", escape_markdown_inline(lbl));
    }
    if let Some(extra_desc) = secondary_desc {
        let _ = write!(out, " ({})", escape_markdown_inline(extra_desc));
    }
    if let Some(v) = val {
        let dup_of_label = primary_label.is_some_and(|lbl| lbl.eq_ignore_ascii_case(v));
        if !dup_of_label {
            let _ = write!(out, " = \"{}\"", escape_inline(v));
        }
    }
    if el.checked == Some(true) {
        out.push_str(" `[checked]`");
    }
    if el.selected == Some(true) {
        out.push_str(" `[selected]`");
    }
    if el.disabled == Some(true) {
        out.push_str(" `[disabled]`");
    }
    if el.focused == Some(true) {
        out.push_str(" `[focused]`");
    }
    if let Some(occ_ref) = occluded_by {
        let _ = write!(out, " `[occluded by {occ_ref}]`");
    }
    true
}

fn escape_markdown_inline(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = false;
    for ch in raw.chars() {
        match ch {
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
    out.trim().to_string()
}

/// Serializes a [`SnapshotScreen`] into structured JSON, optionally filtering to interactive elements.
#[must_use]
pub fn snapshot_to_json(screen: &SnapshotScreen, interactive_only: bool) -> Value {
    let native_flags = interactive_only
        .then(|| parse_formatted_interactivity(screen))
        .flatten();
    let occluders = snapshot_occluders(screen);
    let elements: Vec<Value> = display_elements(screen, interactive_only && native_flags.is_some())
        .enumerate()
        .filter(|(idx, el)| {
            !interactive_only || is_snapshot_element_interactive(el, *idx, native_flags.as_deref())
        })
        .map(|(idx, el)| {
            let occluded_by = occluders
                .get(idx)
                .copied()
                .flatten()
                .map(|occ_idx| resolve_occluder_ref(screen, occ_idx));
            element_to_json(&el, idx, occluded_by.as_deref())
        })
        .collect();

    let mut obj = serde_json::Map::new();
    obj.insert("seq".to_string(), json!(screen.seq));
    if let Some(app) = &screen.app {
        obj.insert("app".to_string(), json!(app));
    }
    if let Some(size) = screen.size {
        obj.insert(
            "screen".to_string(),
            json!({ "width": size.width, "height": size.height }),
        );
    }
    obj.insert("elements".to_string(), Value::Array(elements));
    Value::Object(obj)
}

fn element_to_json(el: &InteractElement, idx: usize, occluded_by: Option<&str>) -> Value {
    let ref_str = el.r#ref.clone().unwrap_or_else(|| format!("e{idx}"));
    let mut obj = serde_json::Map::new();
    obj.insert("ref".to_string(), json!(ref_str));
    obj.insert("role".to_string(), json!(short_role(&el.class)));
    obj.insert("class".to_string(), json!(el.class));
    obj.insert("frame".to_string(), json!(el.frame));
    if let Some(t) = &el.text {
        obj.insert("text".to_string(), json!(t));
    }
    if let Some(d) = &el.desc {
        obj.insert("desc".to_string(), json!(d));
    }
    if let Some(id) = &el.id {
        obj.insert("res".to_string(), json!(id));
    }
    if let Some(v) = &el.value {
        obj.insert("value".to_string(), json!(v));
    }
    if let Some(c) = el.checked {
        obj.insert("checked".to_string(), json!(c));
    }
    if let Some(s) = el.selected {
        obj.insert("selected".to_string(), json!(s));
    }
    if let Some(d) = el.disabled {
        obj.insert("disabled".to_string(), json!(d));
    }
    if let Some(f) = el.focused {
        obj.insert("focused".to_string(), json!(f));
    }
    if let Some(occ_ref) = occluded_by {
        obj.insert("occluded_by".to_string(), json!(occ_ref));
    }
    Value::Object(obj)
}

fn escape_inline(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encodes raw bytes as standard RFC 4648 base64.
#[must_use]
pub fn encode_base64(input: &[u8]) -> String {
    if input.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(B64_TABLE[((triple >> 18) & 0x3f) as usize]));
        out.push(char::from(B64_TABLE[((triple >> 12) & 0x3f) as usize]));
        if chunk.len() > 1 {
            out.push(char::from(B64_TABLE[((triple >> 6) & 0x3f) as usize]));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(B64_TABLE[(triple & 0x3f) as usize]));
        } else {
            out.push('=');
        }
    }
    out
}

/// Decodes standard RFC 4648 base64 (ignoring ASCII whitespace).
///
/// # Errors
///
/// Returns an error description if the input contains invalid characters or invalid padding.
pub fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if cleaned.is_empty() {
        return Ok(Vec::new());
    }
    if !cleaned.len().is_multiple_of(4) {
        return Err("invalid base64 length".to_string());
    }
    let mut out = Vec::with_capacity((cleaned.len() / 4) * 3);
    for chunk in cleaned.chunks_exact(4) {
        let v0 = decode_b64_byte(chunk[0])?;
        let v1 = decode_b64_byte(chunk[1])?;
        let pad2 = chunk[2] == b'=';
        let pad3 = chunk[3] == b'=';
        if pad2 && !pad3 {
            return Err("invalid base64 padding".to_string());
        }
        let v2 = if pad2 { 0 } else { decode_b64_byte(chunk[2])? };
        let v3 = if pad3 { 0 } else { decode_b64_byte(chunk[3])? };
        let triple =
            (u32::from(v0) << 18) | (u32::from(v1) << 12) | (u32::from(v2) << 6) | u32::from(v3);
        out.push(((triple >> 16) & 0xff) as u8);
        if !pad2 {
            out.push(((triple >> 8) & 0xff) as u8);
        }
        if !pad3 {
            out.push((triple & 0xff) as u8);
        }
    }
    Ok(out)
}

fn decode_b64_byte(b: u8) -> Result<u8, String> {
    match b {
        b'A'..=b'Z' => Ok(b - b'A'),
        b'a'..=b'z' => Ok(b - b'a' + 26),
        b'0'..=b'9' => Ok(b - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(format!("invalid base64 character: 0x{b:02x}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lusor_drivers::uiautomator::ScreenSize;

    fn make_el(
        ref_id: &str,
        frame: [i32; 4],
        text: Option<&str>,
        desc: Option<&str>,
        id: Option<&str>,
        class: &str,
        clickable: bool,
    ) -> InteractElement {
        InteractElement {
            r#ref: Some(ref_id.to_string()),
            frame,
            text: text.map(str::to_string),
            desc: desc.map(str::to_string),
            id: id.map(str::to_string),
            class: class.to_string(),
            value: None,
            range: None,
            checked: None,
            selected: None,
            disabled: None,
            focused: None,
            clickable,
        }
    }

    #[test]
    fn output_formats_android_sticky_overlay_occluded_hints() {
        let screen = SnapshotScreen {
            seq: 1,
            size: Some(ScreenSize::new(1080, 2400)),
            app: Some("com.google.android.youtube".to_string()),
            elements: vec![
                make_el(
                    "e80",
                    [0, 2227, 1080, 125],
                    None,
                    Some("Chapters"),
                    None,
                    "android.view.View",
                    true,
                ),
                make_el(
                    "e82",
                    [0, 2114, 1080, 238],
                    None,
                    None,
                    Some("com.google.android.youtube:id/footer"),
                    "android.view.View",
                    false,
                ),
                make_el(
                    "e86",
                    [56, 2149, 968, 144],
                    None,
                    Some("Summarize the video"),
                    None,
                    "android.view.View",
                    true,
                ),
            ],
            formatted: Some(
                "[1]<android.view.View /> \"Chapters\"\n<android.view.View />\n[2]<android.view.View /> \"Summarize the video\""
                    .to_string(),
            ),
        };

        let compact = format_snapshot_compact(&screen, false);
        assert!(
            compact.contains("[e80] view \"Chapters\" [occluded by e86]"),
            "unexpected compact output: {compact}"
        );
        assert!(
            !compact
                .lines()
                .any(|l| l.starts_with("[e82]") && l.contains("occluded by")),
            "footer must not be flagged as occluded by its own child: {compact}"
        );
        assert!(
            !compact
                .lines()
                .any(|l| l.starts_with("[e86]") && l.contains("occluded by")),
            "top overlay must not be flagged as occluded: {compact}"
        );

        let compact_i = format_snapshot_compact(&screen, true);
        assert!(
            compact_i.contains("[e80] view \"Chapters\" [occluded by e86]"),
            "interactive compact must retain occlusion hint: {compact_i}"
        );

        let md = format_snapshot_markdown(&screen, false);
        assert!(
            md.contains("- **[e80]** `view` Chapters `[occluded by e86]`"),
            "unexpected markdown output: {md}"
        );
        assert!(
            !md.lines()
                .any(|l| l.contains("[e86]") && l.contains("occluded by")),
            "top overlay must not be flagged in markdown: {md}"
        );

        let json_val = snapshot_to_json(&screen, false);
        let elems = json_val["elements"].as_array().expect("elements array");
        assert_eq!(elems[0]["ref"], "e80");
        assert_eq!(elems[0]["occluded_by"], "e86");
        assert_eq!(elems[1]["ref"], "e82");
        assert!(elems[1].get("occluded_by").is_none());
        assert_eq!(elems[2]["ref"], "e86");
        assert!(elems[2].get("occluded_by").is_none());
    }

    #[test]
    fn output_occluded_hints_skip_children_siblings_and_backdrops() {
        let screen = SnapshotScreen {
            seq: 2,
            size: Some(ScreenSize::new(1080, 2400)),
            app: Some("com.example.app".to_string()),
            elements: vec![
                make_el(
                    "e0",
                    [0, 200, 1080, 400],
                    None,
                    Some("Card"),
                    None,
                    "android.view.ViewGroup",
                    true,
                ),
                make_el(
                    "e1",
                    [40, 350, 1000, 100],
                    Some("Card title"),
                    None,
                    None,
                    "android.widget.TextView",
                    false,
                ),
                make_el(
                    "e2",
                    [340, 360, 400, 80],
                    Some("Open"),
                    None,
                    None,
                    "android.widget.Button",
                    true,
                ),
                make_el(
                    "e3",
                    [40, 700, 300, 80],
                    Some("Filter"),
                    None,
                    None,
                    "android.widget.TextView",
                    false,
                ),
                make_el(
                    "e4",
                    [40, 700, 300, 80],
                    None,
                    Some("Filter"),
                    None,
                    "android.widget.Button",
                    true,
                ),
                make_el(
                    "e5",
                    [0, 0, 1080, 2300],
                    None,
                    None,
                    Some("com.example.app:id/scrim"),
                    "android.view.View",
                    true,
                ),
            ],
            formatted: None,
        };

        let compact = format_snapshot_compact(&screen, false);
        assert!(
            !compact.contains("occluded by"),
            "unexpected occlusion hint in compact: {compact}"
        );
        let md = format_snapshot_markdown(&screen, false);
        assert!(
            !md.contains("occluded by"),
            "unexpected occlusion hint in markdown: {md}"
        );
        let json_val = snapshot_to_json(&screen, false);
        for el in json_val["elements"].as_array().expect("elements") {
            assert!(
                el.get("occluded_by").is_none(),
                "unexpected occluded_by field on {el}"
            );
        }
    }

    #[test]
    fn output_occluded_hints_leave_non_occluded_and_ios_snapshots_unchanged() {
        let android_clean = SnapshotScreen {
            seq: 2,
            size: Some(ScreenSize::new(1080, 2400)),
            app: Some("com.android.settings".to_string()),
            elements: vec![
                make_el(
                    "e0",
                    [40, 200, 1000, 120],
                    Some("Network & internet"),
                    None,
                    None,
                    "android.widget.Button",
                    true,
                ),
                make_el(
                    "e1",
                    [40, 400, 1000, 120],
                    Some("Connected devices"),
                    None,
                    None,
                    "android.widget.Button",
                    true,
                ),
            ],
            formatted: None,
        };
        assert_eq!(
            format_snapshot_compact(&android_clean, false),
            "seq=2 app=com.android.settings screen=1080x2400\n[e0] button \"Network & internet\"\n[e1] button \"Connected devices\""
        );
        assert!(!format_snapshot_markdown(&android_clean, false).contains("occluded by"));
        let android_json = snapshot_to_json(&android_clean, false);
        for el in android_json["elements"].as_array().expect("elements") {
            assert!(el.get("occluded_by").is_none());
        }

        let ios_screen = SnapshotScreen {
            seq: 3,
            size: Some(ScreenSize::new(390, 844)),
            app: Some("com.apple.Preferences".to_string()),
            elements: vec![
                make_el(
                    "e0",
                    [0, 700, 390, 60],
                    Some("Chapters"),
                    None,
                    None,
                    "XCUIElementTypeButton",
                    true,
                ),
                make_el(
                    "e1",
                    [20, 680, 350, 70],
                    Some("Summarize"),
                    None,
                    None,
                    "XCUIElementTypeButton",
                    true,
                ),
            ],
            formatted: None,
        };

        assert!(!format_snapshot_compact(&ios_screen, false).contains("occluded by"));
        assert!(!format_snapshot_markdown(&ios_screen, false).contains("occluded by"));
        let ios_json = snapshot_to_json(&ios_screen, false);
        for el in ios_json["elements"].as_array().expect("elements") {
            assert!(el.get("occluded_by").is_none());
        }
    }
}
