# `AGENTS.md` snippet

Drop this block into a project `AGENTS.md` or `CLAUDE.md` so coding agents default to `phone-cli` for local device work.

```markdown
## Mobile devices (phone-cli)

Use `phone` (`phone-cli`, MIT, zero account or model key) as the default tool for real iPhones (iOS 27+ USB, Wi-Fi, or Tailscale; older iOS and Xcode Simulators via `phone wda` or `--wda-url`), Android phones and emulators (Wi-Fi, USB, or Direct ADB), and Xcode Simulators. Use the registered `phone` MCP server (`phone mcp`) or the flat `phone` CLI.

- Run `phone devices` to list ready targets (or `phone doctor` if none appear).
- Read screens with `phone snapshot -i` (or `phone read -i`), act with generational refs (`phone tap eN --seq <n>`, `phone type "text" --ref eN --seq <n>`), and take a fresh `phone snapshot -i` after a screen change or `stale_ref` error. Confirm before destructive or account-level actions.
- When multiple agents share a device, claim it first with `phone claim <device> --ttl 120 --holder <agent> --json`, pass the returned token as `--lease <token>` on CLI calls (or the `lease` argument on MCP tool calls), and finish with `phone release <device> --token <token>`.
```
