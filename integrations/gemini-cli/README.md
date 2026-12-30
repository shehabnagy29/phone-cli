# phone-cli for Gemini CLI

Connect Gemini CLI to real phones, simulators, emulators, and virtual Apple devices through the stdio `phone mcp` server and bundled `phone-cli` agent skill. Supported local targets in `phone-cli` `v0.6.0` include iOS 27+ iPhones over USB, Wi-Fi, or Tailscale with zero Xcode; pre-iOS 27 iPhones and booted iOS or iPhone Simulators on macOS via `phone wda` or `--wda-url`; local `vphone-cli` 3.x virtual Apple device VMs on Apple Silicon Macs (`~/.vphone/machines/*/vphone.sock`, `--vphone-sock`, or loopback `--vphone-url`); and Android phones, tablets, Android TV, Fire TV, Wear OS, and Android Emulators over USB `adb` or Wireless Debugging over Wi-Fi.

Local mode requires zero Lusor account and zero LLM API key.

## Install options

Zero-install mode runs directly through `npx -y phone-cli mcp` with no global install required. The bundled `settings.json` and `settings-cloud.json` files use `npx -y phone-cli mcp` by default.

Global install puts the `phone` binary (and `phone-cli` alias) on your `PATH` for faster startup:

```bash
npm install -g phone-cli
phone --version
phone doctor
```

If you install globally, replace `"command": "npx"` and `"args": ["-y", "phone-cli", "mcp"]` with `"command": "phone"` and `"args": ["mcp"]` in `~/.gemini/settings.json` or `.gemini/settings.json`.

## Install the Gemini CLI skill

`phone-cli` `v0.6.0` installs all 4 bundled skill files (`SKILL.md`, `onboarding.md`, `install.md`, and `setup-prompt.md`) directly into Gemini CLI's skills directory:

```bash
# User scope (~/.gemini/skills/phone/)
phone skill install --agent gemini --scope user

# Project scope (.gemini/skills/phone/)
phone skill install --agent gemini --scope project
```

Without installing globally, prefix the command with `npx -y phone-cli` (for example, `npx -y phone-cli skill install --agent gemini --scope user`). Running bare `phone skill install` also auto-detects an existing `.gemini` directory in your home folder (`--scope user`) or workspace (`--scope project`).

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

### Register with `gemini mcp add`

Register `phone` from your terminal. Pass `--` after the executable (`npx`) so Gemini CLI forwards `-y` and subsequent arguments to `npx`:

```bash
# User scope (~/.gemini/settings.json)
gemini mcp add --scope user phone npx -- -y phone-cli mcp

# Project scope (.gemini/settings.json, default)
gemini mcp add phone npx -- -y phone-cli mcp
```

With a global `npm install -g phone-cli` install:

```bash
gemini mcp add --scope user phone phone mcp
```

### Configure `settings.json` manually

Merge `settings.json` into `~/.gemini/settings.json` (all projects) or `.gemini/settings.json` at your project root (overrides user settings):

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

## Optional Lusor Cloud Phone mode

Gemini CLI strips sensitive host variables (including names matching `*KEY*`, `*AUTH*`, and `*CREDENTIAL*`) when spawning MCP servers unless you declare them in `env`. Gemini CLI expands `${VAR_NAME}` and `$VAR_NAME` references across macOS, Linux, and Windows from your host environment at runtime, so no raw secret is stored in JSON.

Export `LUSOR_API_KEY` from `https://app.lusor.ai` in your shell before launching Gemini CLI, then register the cloud server with single quotes around `-e` so your shell writes the `${LUSOR_API_KEY}` reference instead of the raw value:

```bash
gemini mcp add --scope user -e 'LUSOR_API_KEY=${LUSOR_API_KEY}' phone npx -- -y phone-cli mcp --cloud
```

Or merge `settings-cloud.json` into `~/.gemini/settings.json` or `.gemini/settings.json`:

```json
{
  "mcpServers": {
    "phone": {
      "command": "npx",
      "args": ["-y", "phone-cli", "mcp", "--cloud"],
      "env": {
        "LUSOR_API_KEY": "${LUSOR_API_KEY}"
      }
    }
  }
}
```

If `LUSOR_API_KEY` is not exported in your shell, `${LUSOR_API_KEY}` resolves to an empty string and cloud authentication fails.

In `--cloud` mode, `phone_browser` (and its `phone_cdp` alias) supports `ws` with `--device <id>` for Cloud Android (`tabs`, `eval`, `url`, and `call` are local-only).

## Verify the connection

Confirm that Gemini CLI sees the MCP server, then run read-only phone checks:

```bash
gemini mcp list
npx -y phone-cli devices
npx -y phone-cli snapshot
```

Inside an interactive Gemini CLI session, run `/mcp` to confirm `phone` is connected and exposes the 15 listed MCP tools. With a global install, run `phone devices` and `phone snapshot` and confirm that `snapshot` prints a monotonic `seq` number and `e0..eN` element refs.
