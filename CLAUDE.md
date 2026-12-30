# Contributor guide for Claude Code

Read [`AGENTS.md`](AGENTS.md) and [`CONTRIBUTING.md`](CONTRIBUTING.md) before making changes in `github.com/lusor-ai/phone-cli`.

## Core rules

- **Repository layout:** `crates/` (Rust workspace), `app_maps/` (sanitized screen graphs), `docs/` (Mintlify docs), `skills/phone/` (bundled agent skills), `bin/`, `Formula/`, and `integrations/`.
- **Local phone control:** Covers native zero-Xcode iOS 27+ over USB, Wi-Fi, and Tailscale; pre-iOS 27 iPhone and Simulators via WebDriverAgent (`phone wda` or `--wda-url`) over an isolated tunnel or USB; local `vphone-cli` 3.x VMs (`vphone.sock`); and Android over Wi-Fi (`adb connect` and Wireless Debugging), USB `adb`, and Android Emulators (never describe local control as limited to wired USB).
- **Small PRs and checks:** Keep each PR to one clear change and run `cargo fmt --all -- --check`, `cargo clippy -p phone-cli --all-targets -- -D warnings`, and `cargo test -p phone-cli -p lusor-format -p lusor-drivers` before pushing (plus `phone map validate <path> --strict` for app maps).
- **Legal and sign-off:** Sign off every commit with `git commit -s` (DCO) and sign the Lusor CLA v1.0 at `https://lusor.ai/cla`.
- **Clean prose:** Never use em dashes or en dashes in docs, changelogs, or user-facing copy, and avoid double hyphens (`--`) in `SKILL.md` files.
- **Honest AI disclosure:** Disclose AI tool usage in the pull request description and confirm you reviewed and tested every line.
- **Safety and privacy:** Keep local phone control free of model API keys and default telemetry, and never commit secrets, pairing records, personal data, or security bypasses.
