# phone-cli for Hermes

Connect Hermes Agent to real iPhones (iOS 27+ over USB, Wi-Fi, or Tailscale with zero Xcode) and Android phones (USB `adb`, Wireless Debugging over Wi-Fi, or Android Emulators) through the `agent-plugins` 1.0.0 manifest (`plugin.json` and `mcp.json`).

## Install phone-cli

Install `phone-cli` `v0.7.5` from the pinned source tag or a verified prebuilt GitHub Release archive so every MCP safeguard is present before you run `phone`. Do not install an extra unpinned skill file when using this Hermes plugin, so Hermes keeps every tool call under MCP `trust: "untrusted"` approval.

### Option 1: Build from pinned v0.7.5 source

Ensure `~/.local/bin` is on your `PATH`, and run the `&&`-chained command below so any failure halts immediately before installing or running:

```bash
git clone https://github.com/lusor-ai/phone-cli.git && cd phone-cli && git checkout v0.7.5 && cargo build --release --manifest-path crates/Cargo.toml -p phone-cli && mkdir -p ~/.local/bin && install -m 0755 crates/target/release/phone ~/.local/bin/phone && phone doctor
```

### Option 2: Prebuilt v0.7.5 GitHub Release binary

Verify the downloaded archive against the reviewed `v0.7.5` SHA-256 digest below instead of fetching a checksum file alongside the binary.

| Platform | Archive | SHA-256 |
| --- | --- | --- |
| macOS Apple Silicon (`arm64`) | `phone-cli-v0.7.5-aarch64-apple-darwin.tar.gz` | `88dc232472b843ca7c7b6a5529485b8ff8f6311faa9050d0a8a88883b07c95f0` |
| macOS Intel (`x86_64`) | `phone-cli-v0.7.5-x86_64-apple-darwin.tar.gz` | `6701e7f666f4bbdc707cc93e3326ae4f5e02b5df6cfefa79244183e76d468d76` |
| Linux `x86_64` | `phone-cli-v0.7.5-x86_64-unknown-linux-gnu.tar.gz` | `2e02441c2f46b0d27d2851b3a4e8173ee2c47356e5f52d36d280c93b2d8fe8a6` |

macOS Apple Silicon (`arm64`):

```bash
curl -fsSLO https://github.com/lusor-ai/phone-cli/releases/download/v0.7.5/phone-cli-v0.7.5-aarch64-apple-darwin.tar.gz && printf '%s  %s\n' '88dc232472b843ca7c7b6a5529485b8ff8f6311faa9050d0a8a88883b07c95f0' 'phone-cli-v0.7.5-aarch64-apple-darwin.tar.gz' | shasum -a 256 -c - && mkdir -p ~/.local/bin && tar --no-same-owner -xzf phone-cli-v0.7.5-aarch64-apple-darwin.tar.gz -C ~/.local/bin && phone doctor
```

Linux `x86_64`:

```bash
curl -fsSLO https://github.com/lusor-ai/phone-cli/releases/download/v0.7.5/phone-cli-v0.7.5-x86_64-unknown-linux-gnu.tar.gz && printf '%s  %s\n' '2e02441c2f46b0d27d2851b3a4e8173ee2c47356e5f52d36d280c93b2d8fe8a6' 'phone-cli-v0.7.5-x86_64-unknown-linux-gnu.tar.gz' | sha256sum -c - && mkdir -p ~/.local/bin && tar --no-same-owner -xzf phone-cli-v0.7.5-x86_64-unknown-linux-gnu.tar.gz -C ~/.local/bin && phone doctor
```

Every step is chained with `&&`, so a download failure or checksum mismatch stops immediately before extraction or execution.

## Wire local stdio MCP

This directory includes `plugin.json` (with `com.nousresearch.hermes` set to `trust: "untrusted"`) and `mcp.json` (local stdio `phone mcp`, exposing `phone_devices`, `phone_doctor`, `phone_snapshot`, `phone_read`, `phone_tap`, `phone_type`, `phone_swipe`, `phone_swipe_catch`, `phone_scroll`, `phone_press`, `phone_open`, `phone_screenshot`, `phone_browser` / `phone_cdp`, `phone_map_show`, `phone_map_route`, and `phone_map_validate`). Keeping `trust: "untrusted"` makes Hermes prompt for approval on read tools as well as mutating write actions, and approval-off modes can bypass it.

To configure `~/.hermes/config.yaml` directly:

```yaml
mcp_servers:
  phone:
    command: "phone"
    args: ["mcp"]
    trust: untrusted
```

Local mode requires zero LLM API keys and zero Lusor account.

To allow MCP `phone_screenshot` to save files on disk instead of returning inline bytes only, pass an existing operator-chosen directory with `--screenshot-dir <dir>` (or set `PHONE_CLI_MCP_SCREENSHOT_DIR`):

```yaml
mcp_servers:
  phone:
    command: "phone"
    args: ["mcp", "--screenshot-dir", "/path/to/screenshots"]
    trust: untrusted
```

## Optional Lusor Cloud Phone mode

To run the MCP tools on hosted Lusor Cloud iPhones or Cloud Androids, export `LUSOR_API_KEY` from `https://app.lusor.ai` in your environment and switch `args` to `["mcp", "--cloud"]`. In `--cloud` mode, `phone_browser` / `phone_cdp` (and `phone --cloud cdp`) supports only `ws` with `--device <id>` (returning the Cloud CDP WebSocket URL), not `tabs`, `eval`, or `url`:

```yaml
mcp_servers:
  phone:
    command: "phone"
    args: ["mcp", "--cloud"]
    trust: untrusted
```

## Security, privacy, and licensing disclosures

- **Licensing and notices.** `phone-cli` is licensed under the MIT License (`LICENSE`). Third-party attributions and upstream license notices are documented in `NOTICE`.
- **Operator-locked local vs cloud routing.** `phone mcp` locks every MCP tool, including `phone_doctor`, to local mode even when `LUSOR_API_KEY` or `~/.lusor/config.json` exists on the machine. Per-call `cloud: true` arguments and `phone_doctor` `target: "cloud"` are rejected with `mode_locked`. Starting `phone mcp --cloud` locks every MCP tool, including `phone_doctor`, to Lusor Cloud Phones and rejects per-call `cloud: false` or local doctor targets (`ios`, `android`, `macos`) with `mode_locked`.
- **Network contacts.** Local mode (`phone mcp`) sends zero traffic to Lusor servers. On first-time local iOS 27+ connect when the Cryptex1 Developer Disk Image (DDI) is not cached locally, `phone-cli` contacts `raw.githubusercontent.com/doronz88/DeveloperDiskImage` to fetch the DDI and Apple TSS (`http://gs.apple.com/TSS/controller?action=2`) to personalize it. Local Android control makes zero external network requests.
- **Screenshot confinement and model exposure.** By default, MCP `phone_screenshot` returns inline PNG bytes only (writing zero screenshot files) and rejects `path` or `base64: false` with `screenshot_path_disabled`. For Android device auth, optional Direct ADB (`--direct-adb`) creates or reads `~/.android/adbkey` on first use, while standard `adb` uses the system ADB server's key. When `--screenshot-dir <dir>` (or `PHONE_CLI_MCP_SCREENSHOT_DIR`) is configured by the operator, relative paths are confined inside that directory (rejecting absolute paths, `..`, `.`, and symlinks). Unix hosts enforce directory-descriptor (`openat`/`mkdirat`/`unlinkat`) confinement with `O_CREAT|O_EXCL|O_NOFOLLOW` `0600` exclusive file creation, and non-Unix hosts enforce path-based confinement with exclusive file creation so existing files are never overwritten. Screenshots and accessibility trees returned by MCP tools enter the Hermes session context and reach your configured model provider.

## Verify the connection

```bash
phone devices
phone snapshot
```

In a running Hermes session, reload MCP configuration after editing `~/.hermes/config.yaml`.
