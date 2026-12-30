# phone-cli for Windsurf

Connect Windsurf Cascade to real phones, simulators, emulators, and virtual Apple devices through the stdio `phone mcp` server. Supported local targets in `phone-cli` `v0.6.0` include iOS 27+ iPhones over USB, Wi-Fi, or Tailscale with zero Xcode; pre-iOS 27 iPhones and booted iOS or iPhone Simulators on macOS via `phone wda` or `--wda-url`; local `vphone-cli` 3.x virtual Apple device VMs on Apple Silicon Macs (`~/.vphone/machines/*/vphone.sock`, `--vphone-sock`, or loopback `--vphone-url`); and Android phones, tablets, Android TV, Fire TV, Wear OS, and Android Emulators over USB `adb` or Wireless Debugging over Wi-Fi.

Local mode requires zero Lusor account and zero LLM API key.

## Install options

Zero-install mode runs directly through `npx -y phone-cli mcp` with no global install required. The bundled `mcp.json` and `mcp-cloud.json` files use `npx -y phone-cli mcp` by default.

Global install puts the `phone` binary (and `phone-cli` alias) on your `PATH` for faster startup:

```bash
npm install -g phone-cli
phone --version
phone doctor
```

If you install globally, replace `"command": "npx"` and `"args": ["-y", "phone-cli", "mcp"]` with `"command": "phone"` and `"args": ["mcp"]` in your Windsurf MCP config file.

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

Open the MCP config file from Cascade using **Open MCP config file** (or **View Raw Config**). Current Windsurf Cascade and Devin Desktop builds use `~/.config/devin/mcp_config.json` (or project `.devin/mcp_config.json`); legacy Windsurf builds use `~/.codeium/windsurf/mcp_config.json`. Merge `mcp.json` into that file:

```json
{
  "mcpServers": {
    "phone": {
      "command": "npx",
      "args": ["-y", "phone-cli", "mcp"]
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
      "args": ["mcp"]
    }
  }
}
```

Refresh MCP servers in Windsurf after saving your MCP config file.

## Optional Lusor Cloud Phone mode

To run the MCP tools on hosted Lusor Cloud iPhones or Cloud Androids, export `LUSOR_API_KEY` from `https://app.lusor.ai` in your shell environment before launching Windsurf and merge `mcp-cloud.json` into your Windsurf MCP config file (`~/.config/devin/mcp_config.json` on current builds, or `~/.codeium/windsurf/mcp_config.json` on legacy builds). Windsurf interpolates `${env:LUSOR_API_KEY}` from the host environment so no raw key is stored in JSON:

```json
{
  "mcpServers": {
    "phone": {
      "command": "npx",
      "args": ["-y", "phone-cli", "mcp", "--cloud"],
      "env": {
        "LUSOR_API_KEY": "${env:LUSOR_API_KEY}"
      }
    }
  }
}
```

In `--cloud` mode, `phone_browser` (and its `phone_cdp` alias) supports `ws` with `--device <id>` for Cloud Android (`tabs`, `eval`, `url`, and `call` are local-only).

## Verify the connection

Run read-only checks before starting a Cascade session:

```bash
npx -y phone-cli devices
npx -y phone-cli snapshot
```

With a global install, run `phone devices` and `phone snapshot`. Confirm that `snapshot` prints a monotonic `seq` number and `e0..eN` element refs.
