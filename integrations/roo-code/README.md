# phone-cli for Roo Code

Connect Roo Code to real phones, simulators, emulators, and virtual Apple devices through direct local stdio configuration for `phone mcp`. Supported local targets in `phone-cli` `v0.6.0` include iOS 27+ iPhones over USB, Wi-Fi, or Tailscale with zero Xcode; pre-iOS 27 iPhones and booted iOS or iPhone Simulators on macOS via `phone wda` or `--wda-url`; local `vphone-cli` 3.x virtual Apple device VMs on Apple Silicon Macs (`~/.vphone/machines/*/vphone.sock`, `--vphone-sock`, or loopback `--vphone-url`); and Android phones, tablets, Android TV, Fire TV, Wear OS, and Android Emulators over USB `adb` or Wireless Debugging over Wi-Fi.

Local mode requires zero Lusor account and zero LLM API key. This integration uses local JSON files directly and does not depend on any external marketplace or hub.

## Install options

Zero-install mode runs directly through `npx -y phone-cli mcp` with no global install required. The bundled `mcp.json` and `mcp-cloud.json` files use `npx -y phone-cli mcp` by default.

Global install puts the `phone` binary (and `phone-cli` alias) on your `PATH` for faster startup:

```bash
npm install -g phone-cli
phone --version
phone doctor
```

If you install globally, replace `"command": "npx"` and `"args": ["-y", "phone-cli", "mcp"]` with `"command": "phone"` and `"args": ["mcp"]` in `.roo/mcp.json`.

## Exposed MCP tools

`phone mcp` runs a stdio JSON-RPC 2.0 MCP server exposing 16 MCP tool names (15 tools listed in `tools/list` plus the backwards-compatible `phone_cdp` alias):

- `phone_devices`: List attached local devices (with `formFactor` and `deviceOs` metadata) or Lusor Cloud devices.
- `phone_doctor`: Run local iOS, `vphone-cli`, and Android driver diagnostics or Lusor Cloud authentication checks.
- `phone_snapshot`: Read the current accessibility tree with monotonic `seq` and `e0..eN` refs, with optional inline PNG capture via `screenshot: true`.
- `phone_read`: Read the current screen as clean Markdown with monotonic `seq` and `e0..eN` refs, with optional inline PNG capture via `screenshot: true`.
- `phone_tap`: Tap a snapshot ref, coordinates, or 0-based declarative selector.
- `phone_type`: Type ASCII or Unicode text into the focused field or a targeted element.
- `phone_swipe`: Swipe by coordinates or direction.
- `phone_scroll`: Scroll by direction with an optional screen-fraction amount (`0.05..0.95`, default `0.6`).
- `phone_press`: Press a core navigation, hardware, TV D-pad or media remote, or Wear OS and Watch key.
- `phone_open`: Open an app by name, bundle ID, or package name, or open a URL.
- `phone_screenshot`: Capture a PNG screenshot (save to path or return base64).
- `phone_browser` (alias `phone_cdp`): Inspect or drive iOS 27+ Safari and WebViews (WebKit Inspector with optional `--cdp-compat` bridge) or Android Chrome and WebViews over CDP (`tabs`, `ws`, `url`, `eval`, and `call` locally; `--cloud` supports only `ws` with `--device <id>` for Cloud Android).
- `phone_map_show`: Render an inline canonical `app-map.json` object as compact text, Markdown, JSON, or Mermaid. Accepts inline `map` JSON only and rejects host file `path` arguments for safety.
- `phone_map_route`: Compute a read-only route across an inline canonical `app-map.json` object to a target control. Accepts inline `map` JSON only and rejects host file `path` arguments for safety.
- `phone_map_validate`: Validate schema, referential integrity, and PII or secret hygiene on an inline canonical `app-map.json` object. Accepts inline `map` JSON only and rejects host file `path` arguments for safety.

## Local stdio MCP setup

Copy `mcp.json` to `.roo/mcp.json` at your project root (or open the Roo Code MCP settings panel and select Edit Project MCP). To make `phone` available across all workspaces instead, select Edit Global MCP to edit `mcp_settings.json`. When both define `phone`, the project `.roo/mcp.json` entry takes precedence.

```json
{
  "mcpServers": {
    "phone": {
      "command": "npx",
      "args": ["-y", "phone-cli", "mcp"],
      "disabled": false,
      "alwaysAllow": []
    }
  }
}
```

With a global `npm install -g phone-cli` install:

```json
{
  "mcpServers": {
    "phone": {
      "command": "phone",
      "args": ["mcp"],
      "disabled": false,
      "alwaysAllow": []
    }
  }
}
```

Keep `alwaysAllow` empty until you choose which read-only tools (such as `phone_devices`, `phone_doctor`, `phone_snapshot`, or `phone_read`) can run without approval prompts.

## Optional Lusor Cloud Phone mode

Roo Code spawns stdio MCP servers using the MCP SDK default environment allowlist merged with the server's explicit `env` block, so `LUSOR_API_KEY` must be declared in `env` to reach `phone-cli`.

Export `LUSOR_API_KEY` from `https://app.lusor.ai` in your shell or OS environment before launching your editor, then copy `mcp-cloud.json` to `.roo/mcp.json`. Roo Code interpolates `${env:LUSOR_API_KEY}` from `process.env` when starting the server so no raw key is stored in JSON:

```json
{
  "mcpServers": {
    "phone": {
      "command": "npx",
      "args": ["-y", "phone-cli", "mcp", "--cloud"],
      "env": {
        "LUSOR_API_KEY": "${env:LUSOR_API_KEY}"
      },
      "disabled": false,
      "alwaysAllow": []
    }
  }
}
```

If `LUSOR_API_KEY` is not present in the editor's host environment, `${env:LUSOR_API_KEY}` stays unexpanded and cloud authentication fails.

In `--cloud` mode, `phone_browser` (and its `phone_cdp` alias) supports `ws` with `--device <id>` for Cloud Android (`tabs`, `eval`, `url`, and `call` are local-only).

## Verify the connection

Run read-only checks before starting a Roo Code task:

```bash
npx -y phone-cli devices
npx -y phone-cli snapshot
```

With a global install, run `phone devices` and `phone snapshot`. Confirm that `snapshot` prints a monotonic `seq` number and `e0..eN` element refs.
