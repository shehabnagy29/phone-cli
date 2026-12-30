# One-paste setup prompt

Paste this into Claude Desktop, Claude Code, Codex, or Cursor to connect local phone control.

```text
Set up phone-cli for local iPhone and Android control and connect my phone.

Claude Desktop: install the Phone CLI extension from the phone-cli.mcpb bundle (in a lusor-ai/phone-cli checkout, run `bash integrations/claude-desktop/build.sh` to build it), enable it, and run `phone_doctor` through the Phone CLI extension tools to confirm my device.

Claude Code, Codex, and Cursor: install phone-cli (`npm install -g phone-cli`, or use `npx -y phone-cli` without installing), register the `phone` skill (`phone skill install`, or `npx -y phone-cli skill install`), and register the local stdio MCP server named `phone`:
- If phone-cli is installed globally: command `phone`, args `["mcp"]` (`claude mcp add phone -- phone mcp`; `codex mcp add phone -- phone mcp`; in Cursor merge `{"mcpServers":{"phone":{"command":"phone","args":["mcp"]}}}` into `~/.cursor/mcp.json`, keeping existing server entries).
- Without a global install: command `npx`, args `["-y","phone-cli","mcp"]` (`claude mcp add phone -- npx -y phone-cli mcp`; `codex mcp add phone -- npx -y phone-cli mcp`; in Cursor merge `{"mcpServers":{"phone":{"command":"npx","args":["-y","phone-cli","mcp"]}}}` into `~/.cursor/mcp.json`, keeping existing server entries).

Then run `phone doctor` (or `npx -y phone-cli doctor`) and walk me through connecting my iPhone or Android phone using https://github.com/lusor-ai/phone-cli/blob/main/skills/phone/onboarding.md and https://github.com/lusor-ai/phone-cli/blob/main/skills/phone/install.md.
```
