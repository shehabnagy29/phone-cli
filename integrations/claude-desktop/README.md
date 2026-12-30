# Claude Desktop extension (`.mcpb`)

One-click Claude Desktop extension for `phone-cli`. It bundles the `phone` binary for each supported platform and runs the local stdio MCP server (`phone mcp`) on your machine, with no account, no model API key, and no cloud calls.

Claude Desktop runs a `.mcpb` extension as a local stdio process on your machine as your user, outside its Cowork sandbox and its network egress allowlist. That means the extension can reach `adb`, Android emulators, Xcode Simulators, and USB or Wi-Fi devices without any extra Claude Desktop network or firewall settings.

## What it runs

The bundle's `manifest.json` launches `node launcher/index.js mcp`. `launcher/index.js` picks the bundled `phone` binary for your platform and architecture, adds common Android SDK and Homebrew tool directories to `PATH` so `adb` is found when Claude Desktop starts the server with a small environment, and runs `phone mcp` with the stdio pipes Claude Desktop provides.

This exposes the same 15 local MCP tools as `phone mcp`:

`phone_devices`, `phone_doctor`, `phone_snapshot`, `phone_read`, `phone_tap`, `phone_type`, `phone_swipe`, `phone_scroll`, `phone_press`, `phone_open`, `phone_screenshot`, `phone_browser`, `phone_map_show`, `phone_map_route`, `phone_map_validate`.

## Platform support

| Platform | Bundle support | Notes |
| --- | --- | --- |
| macOS arm64 | Yes | Real iPhones (iOS 27+ over USB, Wi-Fi, or Tailscale), Xcode Simulators and pre-iOS 27 devices through WebDriverAgent, Android phones and emulators through `adb`, local `vphone-cli` guests, and macOS desktop apps |
| macOS x64 | Yes | Same as macOS arm64 |
| Linux x64 | Yes | Android phones and emulators through `adb`, real iPhones over USB or Wi-Fi, and local `vphone-cli` guests |
| Windows | Not yet | `phone-cli` does not publish a prebuilt Windows binary yet; build from source with Rust or use the hosted remote MCP at `https://mcp.phone-cli.dev/mcp` |

## Install

1. Build the bundle from this directory (the built `.mcpb` is not committed):

   ```bash
   bash build.sh
   ```

   `build.sh` reads the `phone-cli` version from `package.json`, downloads the matching release archives and `SHA256SUMS.txt` from `https://github.com/lusor-ai/phone-cli/releases`, verifies every checksum, and writes `dist/phone-cli.mcpb`.

2. Install into Claude Desktop in one of these ways:
   - Double-click `dist/phone-cli.mcpb`.
   - Drag and drop it into the Claude Desktop window.
   - Open **Settings > Extensions > Advanced settings > Install Extension...** and select the file.

3. Review the extension details, click **Install**, and enable **Phone CLI**.

4. Ask Claude to list phones, or run `phone_doctor` from the extension's tools.

Android devices need `adb` installed and either USB debugging enabled or an emulator running. iPhone support matches `phone-cli`'s local platform table in the repository [README](../../README.md).

## Build requirements

`build.sh` needs `curl`, `tar`, `zip`, and either `sha256sum` or `shasum`. It accepts:

- `--version <x.y.z>` to build against a release other than `package.json`'s version.
- `--out <path.mcpb>` (or `PHONE_CLI_MCPB_OUT`) to choose the output path.
- `PHONE_CLI_RELEASE_BASE_URL` to point at a mirror of the GitHub release assets.

The bundle includes `manifest.json`, `launcher/index.js`, `bin/phone-darwin-arm64`, `bin/phone-darwin-x64`, `bin/phone-linux-x64`, `icon.png` (copied at build time from `integrations/claude-directory/.claude-plugin/icon.png`), `LICENSE`, and `NOTICE`.

## Verify

`verify.mjs` needs Node.js 18 or newer and `unzip`. It unpacks the built bundle, reads `manifest.json`, launches the configured server exactly as Claude Desktop does (substituting `${__dirname}` and `${HOME}`), and runs a stdio MCP handshake:

```bash
node verify.mjs dist/phone-cli.mcpb
```

It is a startup check: it confirms the `initialize` response and that `tools/list` returns the 15 `phone_*` tools, calls `phone_devices`, and fails on JSON-RPC errors or non-JSON stdout. A `PASS` does not require a connected device. To verify a device interaction against a connected phone or emulator:

```bash
node verify.mjs dist/phone-cli.mcpb --call phone_snapshot --params '{"format":"json"}'
```

## Agent setup prompt and `AGENTS.md` snippet

- [`setup-prompt.md`](setup-prompt.md): one-paste prompt covering Claude Desktop plus Claude Code, Codex, and Cursor.
- [`agents-snippet.md`](agents-snippet.md): short drop-in block for a project `AGENTS.md` or `CLAUDE.md`.

The canonical cross-agent setup prompt also lives in [`skills/phone/setup-prompt.md`](../../skills/phone/setup-prompt.md).

## Release gating

This directory stores source only. Publishing the `.mcpb` to a release, the public `phone-cli` repository, npm, or any directory listing requires explicit approval; the bundle itself is distributed as a GitHub Release asset attached to the matching `phone-cli` version. The build script leaves the archive unsigned: personal installs accept it, and organizations that require signed desktop extensions sign it with `mcpb sign` before distribution.
