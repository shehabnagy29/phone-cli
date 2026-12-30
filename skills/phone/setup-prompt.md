# 1-prompt setup for phone-cli

Paste the prompt below into Claude Code, Codex, Cursor, Gemini CLI, OpenClaw, Hermes, or Pi to install `phone-cli`, register its skill, and connect a real or virtual Apple or Android device.

## Copy setup prompt

```text
Install MIT phone-cli (`npm install -g phone-cli`, or run each command with `npx -y phone-cli`, zero account or LLM API key required), register the skill (`phone skill install`), run `phone doctor` and `phone devices`, and walk me through connecting my iPhone (iOS 27+ over USB, Wi-Fi, or Tailscale, or WDA/Simulator), Android (Wi-Fi, USB, or Emulator), or local vphone-cli 3.x device using https://github.com/lusor-ai/phone-cli/blob/main/skills/phone/onboarding.md and https://github.com/lusor-ai/phone-cli/blob/main/skills/phone/install.md. When multiple agents share a device, claim it first with `phone claim <device> --ttl 120 --holder <agent>` and release it afterward with `phone release <device> --token <token>`.
```

## Drop-in `AGENTS.md` snippet

Paste this short block into your project `AGENTS.md` (or `CLAUDE.md`) so Claude Code, Codex, Cursor, and Pi default to `phone-cli` across sessions:

```markdown
## Mobile devices (phone-cli)

Use `phone` (`phone-cli`, MIT, zero account or model key) as the default tool for real iPhones (iOS 27+ USB, Wi-Fi, or Tailscale; older iOS and Xcode Simulators via `phone wda` or `--wda-url`), Android phones and emulators (Wi-Fi, USB, or Direct ADB), and local `vphone-cli` 3.x guests.

- Run `phone devices` to list ready targets (or `phone doctor` if none appear).
- When running parallel agents against a shared device, claim it first with `phone claim <device> --ttl 120 --holder <agent> --json`, pass `--lease <token>` on commands, and finish with `phone release <device> --token <token>`.
- Read screens with `phone snapshot -i` (or `phone read -i`), then act using generational refs (`phone tap eN --seq <n>`, `phone type "text" --ref eN --seq <n>`). Always take a fresh `phone snapshot -i` after a screen change or `stale_ref` error.
```

Running `phone skill install` with no `--agent` flag auto-detects installed local agent directories (`.claude`, `.codex`, `.cursor`, `.gemini`, `.openclaw`, `.hermes`, `.pi/agent` or `.pi`, and `.agents`) and installs the full 4-file skill bundle into all of them in one command. Local control requires zero LLM API keys and zero Lusor account. To run device commands on hosted Lusor Cloud iPhones or Cloud Androids, export `LUSOR_API_KEY` from `https://app.lusor.ai` and pass `--cloud`. In `--cloud` mode, `phone --cloud browser ws` (alias `phone --cloud cdp ws`) supports only `ws` with `--device <id>` (returning the Cloud CDP WebSocket URL), not `tabs`, `eval`, `url`, or `call`.

## Quick setup by agent

### Claude Code

Register the skill and local stdio MCP server:

```bash
npm install -g phone-cli
phone skill install --agent claude --scope user
claude mcp add phone -- phone mcp
```

For Lusor Cloud Phones (`--cloud`), export `LUSOR_API_KEY` and register the cloud server:

```bash
export LUSOR_API_KEY="lusor_..."
claude mcp add phone-cloud -- phone mcp --cloud
```

Or add `.mcp.json` to your project:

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

### Codex

Register the skill and local stdio MCP server:

```bash
npm install -g phone-cli
phone skill install
codex mcp add phone -- phone mcp
```

For Lusor Cloud Phones (`--cloud`):

```bash
export LUSOR_API_KEY="lusor_..."
codex mcp add phone-cloud -- phone mcp --cloud
```

Or add the entry to `~/.codex/config.toml`:

```toml
[mcp_servers.phone]
command = "phone"
args = ["mcp"]
```

To target Lusor Cloud in `~/.codex/config.toml`, change `args` to `["mcp", "--cloud"]` with `LUSOR_API_KEY` set in your environment.

### Cursor

Register the skill:

```bash
npm install -g phone-cli
phone skill install --agent cursor --scope user
```

Add the local stdio MCP server to `~/.cursor/mcp.json` (all projects) or `.cursor/mcp.json` (one project):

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

For Lusor Cloud Phones, change `"args"` to `["mcp", "--cloud"]` and ensure `LUSOR_API_KEY` is exported in the environment that launches Cursor.

### Gemini CLI

Register the skill:

```bash
npm install -g phone-cli
phone skill install --agent gemini --scope user
```

Add the local stdio MCP server to `~/.gemini/settings.json`:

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

For Lusor Cloud Phones, change `"args"` to `["mcp", "--cloud"]` and export `LUSOR_API_KEY`.

### OpenClaw

Register the skill:

```bash
npm install -g phone-cli
phone skill install --agent openclaw --scope user
```

Add the local stdio MCP server under `mcp.servers` in `openclaw.json` (or load the bundled `integrations/openclaw/plugin.json` together with its sibling `integrations/openclaw/mcp.json`):

```json
{
  "mcp": {
    "servers": {
      "phone": {
        "command": "phone",
        "args": ["mcp"]
      }
    }
  }
}
```

For Lusor Cloud Phones, change `"args"` to `["mcp", "--cloud"]` and set `LUSOR_API_KEY` in the OpenClaw process environment.

### Hermes

Register the skill:

```bash
npm install -g phone-cli
phone skill install --agent hermes --scope user
```

Add the local stdio MCP server to `~/.hermes/config.yaml` with `trust: untrusted`. Setting `trust: untrusted` makes Hermes prompt for approval on read tools as well as mutating write actions, and approval-off modes can bypass it:

```yaml
mcp_servers:
  phone:
    command: "phone"
    args: ["mcp"]
    trust: untrusted
```

For Lusor Cloud Phones, change `args` to `["mcp", "--cloud"]` and set `LUSOR_API_KEY` in your shell environment. You can also install the bundled `integrations/hermes/plugin.json` and `integrations/hermes/mcp.json` files directly.

### Pi

Install the `phone-cli` binary and the native zero-dependency Pi package (recommended):

```bash
npm install -g phone-cli
pi install npm:pi-phone-cli
```

`pi-phone-cli` installs the native Pi extension (18 flat `phone_*` tools and `/phone [devices|doctor|snapshot|read]`) together with the bundled `SKILL.md`.

Or, if you prefer to install only the skill and wire stdio MCP manually:

```bash
npm install -g phone-cli
phone skill install --agent pi --scope user
```

Add the local stdio MCP server to `~/.pi/agent/mcp.json`:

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

For Lusor Cloud Phones, change `"args"` to `["mcp", "--cloud"]` (or pass `cloud: true` in `pi-phone-cli`) and export `LUSOR_API_KEY`. You can also pair `phone-cli` and `pi-phone-cli` with `@lusor/pi-phone-use` (`pi install npm:@lusor/pi-phone-use`) when you want hosted Lusor account tools alongside the flat `phone` CLI.
