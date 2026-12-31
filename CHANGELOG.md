# Changelog

Full release notes are on [GitHub Releases](https://github.com/lusor-ai/phone-cli/releases).

## 0.7.5 (2026-12-31)

### Changed

- **Hermes Agent plugin guide and manifest.** Updated `integrations/hermes/README.md` and bumped `integrations/hermes/plugin.json` to `0.7.5`, dropping the unpinned skill install step, documenting pinned `v0.7.5` source builds and `&&`-chained hardcoded SHA-256 release verification, and clarifying MIT/`NOTICE` licensing, first-run local iOS 27+ DDI and Apple TSS network contacts, Direct ADB `~/.android/adbkey` creation, screenshot and accessibility model exposure, and operator-locked local versus cloud routing.

### Fixed

- **Operator-locked local and cloud MCP routing.** Locked `phone mcp` (local) and `phone mcp --cloud` across every MCP tool including `phone_doctor`, rejecting conflicting per-call `cloud` booleans and `phone_doctor` targets with `mode_locked`, updating mode-aware `tools/list` schemas, and ensuring saved logins (`LUSOR_API_KEY` or `~/.lusor/config.json`) never turn local use into cloud use.
- **Bytes-only MCP screenshots and fd-anchored `--screenshot-dir` confinement.** Changed MCP `phone_screenshot` to return inline PNG image bytes only by default (rejecting `path` and `base64: false` with `screenshot_path_disabled`), and added opt-in operator `--screenshot-dir <dir>` (`PHONE_CLI_MCP_SCREENSHOT_DIR`) with Unix directory-descriptor traversal (`openat`/`mkdirat`/`unlinkat`), `O_CREAT|O_EXCL|O_NOFOLLOW` `0600` exclusive file creation, and path-based exclusive confinement on non-Unix hosts.

## 0.7.4 (2026-12-31)

### Added

- **Cloud map recording and autonomous walking (`phone --cloud map record` and `phone --cloud walk`).** Routed `phone map record` and `phone walk` over `/v1/interact` direct sessions with generational `{ ref, seq }` targeting, server-side `stale_ref` refresh, multilingual danger-control guardlists (including iOS `Back` controls), checkpoints, resume, dry-run, and strict `app-map.json` v1 validation.
- **Canonical `chrome:v1` app-map fingerprinting and 17-screen Android YouTube app map.** Mirrored `chrome:v1` stable-chrome screen fingerprinting across `phone map record` and `phone walk` with cross-language golden vectors (`app_maps/fingerprint-vectors.json`), updated `app_maps/SCHEMA.md`, and upgraded `app_maps/android-youtube/app-map.json` to a 17-screen, 22-edge real-phone sanitized YouTube navigation map ([#45](https://github.com/lusor-ai/phone-cli/pull/45) by [@jaggureddy11](https://github.com/jaggureddy11)).
- **Android sticky-overlay occlusion hints (`[occluded by eN]`).** Annotated obstructed Android snapshot elements in compact text, Markdown, and JSON (`occluded_by`) purely in memory with zero extra ADB calls or tap latency (Reported by [@jaggureddy11](https://github.com/jaggureddy11), fixes [#40](https://github.com/lusor-ai/phone-cli/issues/40)).
- **`vphone-cli 3.6.0` compatibility.** Added `apps.list` `bundle_id` filter support with automatic `3.5.x` fallback.

### Fixed

- **Live View stale element selection across snapshot refreshes.** Cleared stale selected element refs when a snapshot refresh changes the target, guarded against late in-flight polls on `409 stale_ref`, required an active selection for targeted typing, preserved failed drafts, and added 8 browser regression tests ([#48](https://github.com/lusor-ai/phone-cli/pull/48) by [@farazkhaf](https://github.com/farazkhaf)).
- **Rootless container and GitHub Codespaces tarball extraction.** Passed `--no-same-owner` before `-xzf` in `bin/phone.js` and `install.sh` so GNU `tar` and macOS `bsdtar` extract cleanly under mapped container user namespaces ([#47](https://github.com/lusor-ai/phone-cli/pull/47) by [@Sch476](https://github.com/Sch476)).
- **Android Helper DEX physical display sizing.** Reported rotation-adjusted physical display dimensions via `DisplaySize` instead of focused root node bounds so Spinner dropdowns, popups, and tall scroll containers keep valid element frames (Reported by [@jaggureddy11](https://github.com/jaggureddy11), fixes [#39](https://github.com/lusor-ai/phone-cli/issues/39) and [#41](https://github.com/lusor-ai/phone-cli/issues/41)).
- **Android media key dispatch via `cmd media_session dispatch`.** Routed `play_pause`, `media_play`, `media_pause`, `media_next`, `media_prev`, `rewind`, and `fast_forward` through `cmd media_session dispatch` across `adb`, Direct ADB, and `LocalAdbBackend` with automatic `input keyevent` fallback (Reported by [@jaggureddy11](https://github.com/jaggureddy11), fixes [#42](https://github.com/lusor-ai/phone-cli/issues/42)).
- **Cold `type --res` recovery and unfocused-type warning accuracy.** Added a single fast retry only on transient empty, chrome-only, or IME-only `not_found` reads, preserved persisted session snapshots on failed selector lookups, suppressed false unfocused warnings on chrome/IME snapshots, and ignored transient Android system-bar chrome in continuity checks (Reported by [@jaggureddy11](https://github.com/jaggureddy11), fixes [#43](https://github.com/lusor-ai/phone-cli/issues/43)).
- **Global install + warm `--daemon` guidance and `--wda-url` Lusor runner clarity.** Documented global install plus `phone daemon start` / `--daemon` over per-call `npx` for auto-hiding overlays ([#46](https://github.com/lusor-ai/phone-cli/pull/46) by [@jaggureddy11](https://github.com/jaggureddy11), fixes [#44](https://github.com/lusor-ai/phone-cli/issues/44)), and clarified across docs and HTTP 404 errors that `--wda-url` connects to Lusor's `apps/ios-wda` runner rather than stock Appium WebDriverAgent (Reported by [@Christopher4113](https://github.com/Christopher4113)).

## 0.7.3 (2026-12-30)

### Added

- **Optional `--humanize` natural touch motion and `swipe_catch`.** Added MIT `--humanize` natural touch motion (`tap`, `type`, `swipe`, `scroll`, and `swipe-catch`) and guarded `swipe_catch` momentum braking across iOS and Android.
- **Multilingual `phone walk` danger-control coverage.** Expanded `phone walk` denylist coverage with localized danger terms, force-stop protections, and resource-ID matching. ([#22](https://github.com/lusor-ai/phone-cli/pull/22) by [@SakifAzwad](https://github.com/SakifAzwad), fixes [#21](https://github.com/lusor-ai/phone-cli/issues/21))

### Fixed

- **Android `phone snapshot -i` button, row, and overlay label recovery.** Recovered labels for single-child wrapped controls ([#20](https://github.com/lusor-ai/phone-cli/pull/20) by [@r-scheele](https://github.com/r-scheele)), named Android buttons and list rows across Helper DEX and plain ADB ([#27](https://github.com/lusor-ai/phone-cli/pull/27) by [@SakifAzwad](https://github.com/SakifAzwad), fixes [#26](https://github.com/lusor-ai/phone-cli/issues/26)), and identical-bounds sibling overlay labels (Reported by [@tamatar-23](https://github.com/tamatar-23), fixes [#29](https://github.com/lusor-ai/phone-cli/issues/29)).
- **Privacy redaction in `phone map sanitize` and `phone map validate`.** Added international and local phone number redaction ([#24](https://github.com/lusor-ai/phone-cli/pull/24) by [@SakifAzwad](https://github.com/SakifAzwad), fixes [#23](https://github.com/lusor-ai/phone-cli/issues/23)) and GitHub, GitLab, AWS, payment-provider, npm, and Hugging Face token redaction ([#25](https://github.com/lusor-ai/phone-cli/pull/25) by [@SakifAzwad](https://github.com/SakifAzwad)).
- **Spotify URI links and `uiautomator dump` recovery.** Accepted `spotify:` URI links, explained `uiautomator dump` idle-state failures, and cleaned up stale `/sdcard/window_dump.xml` files on Direct ADB. ([#32](https://github.com/lusor-ai/phone-cli/pull/32) by [@FUNGI432](https://github.com/FUNGI432))
- **Android text input safety and reliability.** Refused horizontal tab (`\t`) upfront on Android before tap, clear, or type while preserving Apple routes (Reported by [@juanjosezap](https://github.com/juanjosezap), fixes [#33](https://github.com/lusor-ai/phone-cli/issues/33)); hardened plain-ADB long ASCII typing with clipboard paste and paced 12-character chunks (Reported by [@Anas-Saifi](https://github.com/Anas-Saifi), fixes [#28](https://github.com/lusor-ai/phone-cli/issues/28)); added Direct ADB shell and Binder error checks, `%s` splitting, and SDK-aware clipboard paste with strict non-ASCII refusal (Reported by [@juanjosezap](https://github.com/juanjosezap), fixes [#34](https://github.com/lusor-ai/phone-cli/issues/34) and [#35](https://github.com/lusor-ai/phone-cli/issues/35)); and added Android Helper DEX per-request timeout scaling, 200 UTF-16 unit plain-text chunking, and bounded automatic helper restart (Reported by [@juanjosezap](https://github.com/juanjosezap), fixes [#36](https://github.com/lusor-ai/phone-cli/issues/36)).
- **Direct Wireless ADB ephemeral TLS 1.3 certificates and Linux USB recovery.** Accepted Android `adbd`'s rotating ephemeral TLS 1.3 server certificates on paired Wireless Debugging hosts while preserving mandatory `STLS`, mutual `~/.android/adbkey` auth, fail-closed unconfigured upgrades, and explicit `PHONE_CLI_ADB_TLS_PIN_SHA256` pinning (Reported by [@natasha-tullos](https://github.com/natasha-tullos), fixes [#37](https://github.com/lusor-ai/phone-cli/issues/37)); and added Linux Direct ADB USB `clear_halt` retry plus non-intrusive `phone devices --json` passive readiness probing (Reported by [@tamatar-23](https://github.com/tamatar-23), fixes [#30](https://github.com/lusor-ai/phone-cli/issues/30)).
- **`phone doctor android` Direct ADB key permissions check and `phone daemon status` exit code.** Surfaced owner-only `~/.android` (`0700`) and `~/.android/adbkey` (`0600`) permission warnings labeled for built-in Direct ADB and Wireless Debugging pairing even when system `adb` is installed (Reported by [@natasha-tullos](https://github.com/natasha-tullos), fixes [#38](https://github.com/lusor-ai/phone-cli/issues/38)); and returned exit code `1` from `phone daemon status` when stopped while preserving structured JSON `"ok": true, "running": false` (Reported by [@tamatar-23](https://github.com/tamatar-23), fixes [#31](https://github.com/lusor-ai/phone-cli/issues/31)).
- **Inline README hero banner and Linux CI stability.** Restored the inline hero image in `README.md` and `README.ko.md` and serialized stub-ADB unit tests to eliminate Linux `ETXTBSY` flakes.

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
