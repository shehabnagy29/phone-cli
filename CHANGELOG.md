# Changelog

Full release notes are on [GitHub Releases](https://github.com/lusor-ai/phone-cli/releases).

## 0.7.2 (2026-12-30)

### Added

- **Device leases (`phone claim` and `phone release`) and agent-silent output.** Added top-level `phone claim` and `phone release` TTL lease commands (preserving explicit `--device` requirement for `--force`), agent-silent stderr and update-notice gating for non-TTY, CI, JSON, piped, and MCP runs, and one-paste setup prompts plus inline `AGENTS.md` snippets.

### Fixed

- **Daemon cross-command snapshot verification and bundled Android Helper DEX.** Rechecked warm in-memory snapshots against the live screen before dispatching refs or declarative selectors across separate CLI commands, ignored transient Android system-bar chrome flicker in continuity checks, and bundled the MIT Android Helper DEX (`android-engine/classes.dex`) in release tarballs with exclusive staging in `bin/phone.js` and `install.sh`. ([#14](https://github.com/lusor-ai/phone-cli/pull/14) by [@juanjosezap](https://github.com/juanjosezap), fixes [#12](https://github.com/lusor-ai/phone-cli/issues/12))
- **Android long-text chunking.** Split `adb` and Direct ADB `input text` calls into 50-character chunks so Android `InputDispatcher` does not drop trailing characters past ~500 characters. ([#15](https://github.com/lusor-ai/phone-cli/pull/15) by [@juanjosezap](https://github.com/juanjosezap), fixes [#13](https://github.com/lusor-ai/phone-cli/issues/13))
- **Direct ADB `-d <serial>` targeting.** Unified explicit Android serial checks so Direct ADB USB phones in `detected` state work with `-d <serial>` without requiring `--platform android`. ([#18](https://github.com/lusor-ai/phone-cli/pull/18) by [@juanjosezap](https://github.com/juanjosezap), fixes [#17](https://github.com/lusor-ai/phone-cli/issues/17))
- **Rotated and non-default Android display sizing for scroll and swipe.** Queried the current display size (`dumpsys window displays` `cur=` with `wm size` fallback, plus Helper DEX `display`) when no snapshot is active so consecutive scrolls and swipes in landscape or non-1080x2400 screens stay in bounds across CLI, daemon, and `phone live`. ([#19](https://github.com/lusor-ai/phone-cli/pull/19) by [@SakifAzwad](https://github.com/SakifAzwad), fixes [#16](https://github.com/lusor-ai/phone-cli/issues/16))
- **Foldable dual-display iPhone (`iPhone Duo` / `iPhone19,4`) unfolded support.** Prioritized the active unfolded display geometry and screenshot dimensions when dual-display iPhones unfold. (Reported by [@vladimirstibr](https://github.com/vladimirstibr), fixes [#11](https://github.com/lusor-ai/phone-cli/issues/11))

## 0.7.1 (2026-12-29)

### Added

- **Dedicated `phone no-thanks` command.** Added `phone no-thanks [--direct]` to uninstall Claude (`com.anthropic.claude`) from the selected local iPhone or Android device and verify removal. The default visible on-screen flow uses Android Settings App Info (`Uninstall` -> `OK`) or iOS SpringBoard Home Screen hold (`Remove App` -> `Delete App` -> `Delete`) across 25+ languages and multi-page SpringBoard layouts, while refusing unsafe or ambiguous states (such as multiple apps labeled `Claude` or missing exact bundle identity) instead of silently falling back. Pass `--direct` (alias `--confirm`) to confirm direct OS uninstall (`adb uninstall` / iOS `installation_proxy` / `simctl uninstall`). Rejects positional app arguments, `--cloud`, and `--platform macos`.

## 0.7.0 (2026-12-29)

### Added

- **Authenticated zero-Xcode iOS 27+ RemotePairing over Wi-Fi and Tailscale.** Added `phone devices pair-remote`, `phone devices unpair-remote`, `--ios-host <host[:port]>`, and `PHONE_CLI_IOS_HOST` for direct CoreDevice RemotePairing over Wi-Fi or Tailscale without `usbmuxd` or Bonjour, storing `0600` credentials in `~/.phone-cli/ios-remote-pairings/` and verifying peer Ed25519 identity on reconnect. ([#5](https://github.com/lusor-ai/phone-cli/issues/5) by [@papirosa3214](https://github.com/papirosa3214))
- **Persistent warm local daemon and resident Android Helper DEX.** Added `phone daemon start|stop|status` (`--daemon`, `--daemon-sock`, `--idle-secs`) to keep device sessions warm over an owner-only Unix socket (or loopback TCP with a 256-bit bearer token on Windows), plus an optional MIT resident Android Helper DEX (`PHONE_CLI_ANDROID_DEX`) over `--stdio` pipes for faster Android reads and actions.
- **Serverless zero-daemon Direct ADB and embedded Linux `usbmuxd`.** Added pure-Rust Direct ADB (`--direct-adb` / `PHONE_CLI_DIRECT_ADB=1`) over USB (`nusb`) and Wireless ADB TLS 1.3 (`STLS`), `phone android pair` for TLS 1.3 + Ed25519 SPAKE2 Wireless Debugging pairing, and embedded Linux `usbmuxd` (`--embedded-usbmuxd` / `PHONE_CLI_EMBEDDED_USBMUXD=1`, auto-enabled on Linux when `/var/run/usbmuxd` is absent).
- **Streamable HTTP MCP and per-device TTL leases.** Added loopback-only Streamable HTTP MCP (`phone mcp --http [127.0.0.1:8788]`, optional `--bearer-token-env`) with `Mcp-Session-Id` session isolation and DNS-rebinding guards, `phone mcp add` (`phone add-mcp`) config snippet generation, and `phone lease acquire|renew|release|status` (`--lease`, `--wait-secs`) with fencing tokens and dead-PID reaping.
- **Opt-in zero-key local hybrid vision and Set-of-Mark overlays.** Added `phone setup vision` (`phone vision <setup|status>`) to install `SHA-256`-verified `Apache-2.0` and `MIT` ONNX models, plus `--read <tree|hybrid>` and `--som` / `--som-out` on `phone snapshot` and `phone read` combining native accessibility trees with macOS Apple Vision, optional ONNX Runtime, local `tesseract`, and a built-in contrast UI-box detector.
- **Tier 3 native macOS desktop control (`--platform macos`).** Added local-only macOS desktop inspection and control via `--platform macos` (aliases `mac`, `desktop`, or `-d macos`) using Apple's `AXUIElement`, `CGEvent`, and `/usr/sbin/screencapture` APIs with generational `{ ref, seq }` refs, `--som` overlays, and modifier key chords, requiring Bearer authentication over Streamable HTTP MCP.
- **Out-of-process Linux `x86sim` Apple Simulator driver.** Added auto-discovery of user-installed `x86sim` simulators across iOS, iPadOS, tvOS, watchOS, and visionOS on `x86_64` Linux via `X86SIM_BIN`, `--x86sim-bin`, loopback `--x86sim-url`, or `--x86sim-sock` with zero GPL code linked or bundled.
- **Pi package discovery manifest.** Added the `pi-package` npm keyword and `pi` skills manifest in `package.json` for direct `pi.dev/packages` indexing.

### Changed

- **Apple Simulator multi-device classification.** Preserved `xcrun simctl` `deviceTypeIdentifier` so renamed iPhone, iPad, Apple TV, Apple Watch, and Vision Pro Simulators keep accurate `formFactor` and `deviceOs` metadata in `phone devices`.
- **Cloud app launch by friendly name.** Resolved friendly app names (such as `settings`) in `phone --cloud open`.
- **IDE MCP configs and community files.** Updated IDE MCP snippets, added Gemini CLI support, and added `CHANGELOG.md`, `CONTRIBUTORS.md`, `AGENTS.md`, `CLAUDE.md`, and DCO/AI contributor templates.

### Fixed

- **Android open dropdown popup capture.** Captured open Android dropdown popup windows in UI accessibility snapshots so agents can read and tap menu items. ([#10](https://github.com/lusor-ai/phone-cli/pull/10) by [@juanjosezap](https://github.com/juanjosezap))
- **Android permission-prompt typing guard.** Refused bare untargeted Android `phone type` commands when a system permission dialog is in front instead of dropping text silently. (Reported by [@juanjosezap](https://github.com/juanjosezap))
- **Untargeted `phone type` focus warning.** Warned from the cached snapshot when bare `phone type` runs with no focused input field. ([#4](https://github.com/lusor-ai/phone-cli/issues/4) by [@Moinvyrn](https://github.com/Moinvyrn))
- **WebDriverAgent URL opening.** Tried `POST /inputs/open_url` before `/url` when opening URLs on WebDriverAgent to avoid HTTP 403 rejections. [#9](https://github.com/lusor-ai/phone-cli/issues/9) (Reported by [@rohitsux](https://github.com/rohitsux))
- **WebDriverAgent screenshot fallback.** Tried `/vision/screenshot` before falling back to `/screenshot` on WebDriverAgent connections. ([#6](https://github.com/lusor-ai/phone-cli/pull/6) by [@rohitsux](https://github.com/rohitsux))
- **Clippy cleanliness in `watch.rs`.** Removed a redundant `into_iter()` call in `watch.rs`. ([#7](https://github.com/lusor-ai/phone-cli/pull/7) by [@rohitsux](https://github.com/rohitsux))
- **Android shell diagnostics.** Preserved full `adb` exception details in Android shell error output.

## 0.6.1 (2026-12-28)

### Fixed

- **iOS Home Screen cross-turn `stale_ref` continuity.** Allowed cross-turn snapshot ref taps (`phone tap eN`) on screens where iOS reports no foreground app bundle ID (such as the iPhone Home Screen) while keeping structural continuity checks intact.
- **Unrelated sibling `value` ticks.** Ignored unrelated sibling `value` updates (such as the Clock icon ticking forward) when verifying cross-turn ref continuity, while still rejecting target `value` changes, app transitions, and layout drift with `stale_ref`.

## 0.6.0 (2026-12-27)

### Added

- **Live View overlays and stop control (`phone live`).** Rendered browser-only animated tap rings, directional swipe trails, and a top action banner for both browser and local CLI or MCP actions while keeping device screenshots clean, and added a one-click Stop button (`POST /stop`).
- **Multi-agent skill auto-detection (`phone skill install`).** Running `phone skill install` with no flags detects installed local agent roots (`.claude`, `.codex`, `.cursor`, `.gemini`, `.openclaw`, `.hermes`, `.pi/agent` or `.pi`, and `.agents`) and installs all four bundled skill files together, plus `--agent gemini` and `--dir`.
- **Android TV, Fire TV, and Wear OS over `adb`.** Added automatic `formFactor` and `deviceOs` detection in `phone devices` and `phone doctor`, TV D-pad and media keys plus Wear OS crown and stem keys in `phone press`, and `[focused]` state badges in snapshots.
- **Local `vphone-cli` 3.x virtual Apple device driver.** Auto-discovered running `vphone-cli` 3.x VMs from `~/.vphone/machines/*/vphone.sock` on Apple Silicon Macs with Full SIP enabled and zero Xcode, with explicit `--vphone-sock <path>` and loopback `--vphone-url http://127.0.0.1:<port>` overrides.
- **Korean README, 1-click MCP installs, and Claude Code plugin marketplace.** Added `README.ko.md`, 9-language docs links, 1-click Cursor and VS Code MCP deep links, `claude mcp add` and `codex mcp add` commands, and `.claude-plugin/marketplace.json`.

### Changed

- **Native iOS 27+ transport and file locking.** Upgraded `idevice` to `0.1.69` for native iOS 27+ CoreDevice support and secured device aliases, WDA state, and Live View event logs with OS `File::try_lock()` locks.

### Fixed

- **Live View badge and action label redaction.** Redacted nested URLs in Live View action labels and fixed `READ-ONLY` badge visibility.

## 0.5.0 (2026-12-26)

### Added

- **Mac Xcode WebDriverAgent auto-setup (`phone wda`).** Added `phone wda setup|start|stop|status` for pre-iOS 27 iPhones (such as iOS 26) and booted iOS Simulators, using a pure-Rust in-process `usbmuxd` forwarder with no `iproxy` dependency.
- **Real device display names and aliases (`phone devices rename`).** Showed real display names and OS versions in `phone devices`, added custom aliases stored in `~/.phone-cli/devices.json` (`0700`/`0600`), and supported `-d <id-or-alias-or-name>` resolution across commands.
- **Automatic iOS Wi-Fi lockdown enablement (`phone devices wifi`).** Enabled Wi-Fi lockdown on paired USB iPhones from the CLI without opening Finder so devices stay reachable over Wi-Fi after unplugging USB.
- **Combined snapshot and screenshot capture.** Added `phone snapshot --screenshot [path] [--base64]` and `phone read --screenshot [path] [--base64]` with atomic no-clobber default paths, plus inline `image` blocks in MCP `phone_snapshot` and `phone_read` when `screenshot: true`.

### Changed

- **Smart ready-device selection.** Bare local commands auto-select the sole ready phone when an unsupported pre-iOS 27 device without WDA is also connected.
- **Distribution manifests and bundled skills.** Updated `README.md`, `Formula/phone-cli.rb`, `server.json`, `install.sh`, `bin/phone.js`, and bundled agent skills (`SKILL.md`, `install.md`) for all 20 flat commands.

## 0.4.0 (2026-12-26)

### Added

- **Mobile browser and WebView inspection (`phone browser`, `phone cdp`).** Added `phone browser` and `phone browser call` with a local iOS 27+ WebKit WebSocket bridge, optional `--cdp-compat`, and Android Chrome or WebView CDP inspection.
- **Markdown screen output (`phone read`).** Added `phone read` and `--format <compact|markdown|json>` for clean Markdown output alongside compact text and strict JSON.
- **Zero-LLM-key app maps and walking (`phone map`, `phone walk`).** Added `phone map` (`show`, `route`, `validate`, `sanitize`, `record`), `phone walk`, starter sanitized `app_maps/`, and inline MCP map tools (`phone_map_show`, `phone_map_route`, `phone_map_validate`).
- **Local browser Live View (`phone live`).** Added loopback browser Live View over iOS 27+ and Android with interactive `e0..eN` overlays, `--read-only`, and copyable `phone` commands.
- **Session recording (`phone record`).** Added local timestamped `steps.json`, PNG keyframes, optional MP4 video and audio, `--sanitize` redaction, and replay scripts.
- **Local video watch and OCR (`phone watch`).** Added local loop and scene-change detection with pluggable offline Tesseract OCR, offline Whisper transcription, and opt-in BYOK vision OCR.
- **Standalone documentation source (`docs/`).** Added Mintlify docs source, contributor templates, and 19-command / 16-MCP-tool parity across `README.md` and embedded `SKILL.md`.

## 0.1.1 (2026-12-26)

### Added

- **MCP Registry and directory manifests.** Added `server.json` (`io.github.lusor-ai/phone-cli`), `glama.json`, `smithery.yaml`, and `"mcpName"` in `package.json`.
- **IDE and agent integration snippets (`integrations/`).** Added setup snippets for Claude Code, Cursor, VS Code, Windsurf, Zed, Cline, Roo Code, OpenClaw, Hermes, and Pi.
- **Third-party notices (`NOTICE`).** Added bundled third-party license attribution.

### Fixed

- **Bundled skill installation (`phone skill install`).** Embedded and installed all four agent skill files (`SKILL.md`, `onboarding.md`, `install.md`, and `setup-prompt.md`) together and prevented self-copy truncation when source and destination match.
- **Clickable Android `TextView` elements.** Kept clickable Android `TextView` controls in `phone snapshot -i` interactive output.
- **iOS 27 `front_app` runtime context.** Entered the Tokio runtime before invoking iOS 27 native `front_app` queries.
- **Android URL opening and session permissions.** Validated and shell-quoted Android `adb` URL opens and hardened local session directory permissions to `0700`.

## 0.1.0 (2026-12-25)

### Added

- **Unified single-binary CLI for iPhone, Android, and optional `--cloud`.** Shipped native zero-Xcode iOS 27+ accessibility tree, HID touch and keyboard input, and Safari WebInspector CDP alongside `--wda-url` fallback for older iOS and Simulators, Android `adb` (`uiautomator` tree, Unicode typing, Chrome CDP), and optional Lusor Cloud (`--cloud`) support.
- **Generational snapshot refs (`seq` + `e0..eN`).** Added `phone snapshot` (`-i` for interactive elements) with per-device session persistence in `~/.phone-cli/sessions/` and `--seq` stale-ref guards across turns.
- **Built-in stdio MCP server (`phone mcp`).** Exposed 11 `phone_*` tools with session reuse across calls for Claude Code, Codex, Cursor, OpenClaw, Hermes, and Pi.
- **Built-in agent skill installer (`phone skill install`).** Installed `SKILL.md`, `onboarding.md`, `install.md`, and `setup-prompt.md` for local coding agents.
