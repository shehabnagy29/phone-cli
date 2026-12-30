# Changelog

Full release notes are on [GitHub Releases](https://github.com/lusor-ai/blood-phone/releases).

## 0.3.0 (2026-12-29)

### Added

- **Local virtual Apple device support over `vphone.sock`.** Added native `vphone` 3.x (verified through `3.5.1`) and `vphone-blood` (`3.5.1` ABI) Unix domain socket discovery and control (`--vphone-sock`, `VPHONE_SOCK`, `~/.vphone/machines/*/vphone.sock`) for virtual iOS, iPadOS, tvOS, watchOS, and visionOS guests, including `apps` guest listing (`--filter all|user|system|running`), `long-tap` (`phone_long_tap` MCP tool, 12 stdio MCP tools total), multi-device `formFactor` and `deviceOs` classification, and cross-turn session binding.
- **Pure-Blood native ADB socket and Apple wire-protocol engine.** Added a native local ADB TCP client (`src/adb_socket.blood`) with automatic `adb` CLI fallback, XML and binary (`bplist00`) plist codecs (`src/plist.blood`), native `usbmuxd` discovery (`src/usbmuxd.blood`), and pure-Blood `CDTunnel` IPv6/TCP, HTTP/2, RemoteXPC, RSD, and `NSKeyedArchiver` AX/IOHID/DVT framing (`src/apple_wire.blood`).
- **Pi package discovery and community files.** Added the `pi-package` npm keyword and `pi` skills manifest in `package.json` for direct `pi.dev/packages` indexing, plus `CONTRIBUTORS.md`, `AGENTS.md`, `CLAUDE.md`, and DCO/AI contributor templates.

### Changed

- **Default companion `phone-cli` helper updated to `0.7.0`.** Updated `install.sh` and `bin/blood-phone.js` to fetch and SHA-256-verify `phone-cli v0.7.0` by default, enabling authenticated zero-Xcode iOS 27+ RemotePairing over Wi-Fi and Tailscale.

### Fixed

- **Android permission-prompt typing guard.** Refused bare untargeted Android `blood-phone type` commands when a system permission dialog is in front instead of dropping text silently. (Reported by [@juanjosezap](https://github.com/juanjosezap))
- **WebDriverAgent URL opening and `long-tap` duration.** Tried `POST /inputs/open_url` before `/url` when opening URLs on WebDriverAgent to avoid HTTP 403 rejections ([lusor-ai/phone-cli#9](https://github.com/lusor-ai/phone-cli/issues/9), Reported by [@rohitsux](https://github.com/rohitsux)), and aligned WebDriverAgent `long-tap` duration handling and connect timeouts.
- **iOS Home Screen cross-turn `stale_ref` continuity and wire-protocol hardening.** Allowed cross-turn snapshot ref taps on screens reporting an empty foreground app bundle ID and ignored unrelated sibling value ticks, while tightening TCP out-of-order drain, window and sequence validation, AX depth and budget bounds, and ADB EOF handling.

## 0.2.0 (2026-12-27)

### Added

- **Zero-Xcode iOS 27+ iPhone control (`src/ios_native.blood`).** Added a pure-Blood companion helper driver that invokes the local `phone` binary from [phone-cli](https://github.com/lusor-ai/phone-cli) with fixed-argv `std.sys.Process` calls over USB, Wi-Fi, or Tailscale while keeping `blood-phone`'s session ref store, `stale_ref` recovery, Markdown output, and 11-tool stdio MCP server.
- **Automatic SHA-256-verified helper setup (`install.sh`, `bin/blood-phone.js`).** Fetched and verified the companion `phone` helper into `~/.blood-phone/bin/phone` when missing (fail-soft when offline; set `BLOOD_PHONE_NO_IOS_HELPER=1` to opt out), following Homebrew and npm symlinks.

### Fixed

- **macOS confined session paths.** Resolved `/tmp` to `/private/tmp` symlink handling in confined session storage on macOS while preserving zero `std.Unsafe`, zero C FFI, zero third-party Blood packages, and zero Blood TLS.

## 0.1.0 (2026-12-26)

### Added

- **Standalone pure-Blood phone CLI.** Shipped local Android control over `adb` (USB, Wi-Fi, and Android Emulators) and iPhone control over WebDriverAgent (`--wda-url` via an isolated tunnel, USB `iproxy`, or iOS Simulators) in a single stripped binary with zero external Blood packages, zero `std.Unsafe`, and zero C FFI.
- **Built-in stdio MCP server (`blood-phone mcp`).** Exposed 11 flat zero-LLM-key JSON-RPC 2.0 tools (`phone_devices`, `phone_doctor`, `phone_snapshot`, `phone_read`, `phone_tap`, `phone_type`, `phone_swipe`, `phone_scroll`, `phone_press`, `phone_open`, `phone_screenshot`).
- **Generational snapshot refs and Markdown output.** Added `{ ref, seq }` snapshot refs with `StaleRefError` protection, `blood-phone read` and `--format markdown` output, and confined `0700` session storage under `~/.blood-phone/sessions/`.
- **Prebuilt binaries and installers.** Shipped `SHA256SUMS.txt`-verified `darwin-arm64` and `linux-x64` release archives alongside `install.sh` and `npx blood-phone`.
