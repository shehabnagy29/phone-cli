# Contributor guide for coding agents

Follow these rules when contributing to `github.com/lusor-ai/phone-cli`. See [`CONTRIBUTING.md`](CONTRIBUTING.md) for full details.

## Repository layout

- `crates/`: Rust workspace for the `phone` binary, platform drivers, screen-tree formatter, and MCP server (`phone-cli`, `lusor-format`, `lusor-drivers`).
- `app_maps/`: Sanitized app screen graphs (`app_maps/<app>/app-map.json`) validated against [`app_maps/SCHEMA.md`](app_maps/SCHEMA.md).
- `docs/`: Standalone Mintlify documentation source for `docs.phone-cli.dev`.
- `skills/phone/`: Bundled `phone-cli` agent skill docs (`SKILL.md`, `onboarding.md`, `install.md`, `setup-prompt.md`).
- `bin/` and `install.sh`: npm wrapper (`bin/phone.js`) and prebuilt binary installer.
- `Formula/`: Homebrew formula (`Formula/phone-cli.rb`).
- `integrations/`: IDE and coding-agent MCP configuration snippets.

## Local phone control accuracy

Local phone control supports multiple connection methods beyond wired USB:

- iPhone (iOS 27+): native CoreDevice control over USB, Wi-Fi, and Tailscale with zero Xcode.
- iPhone (pre-iOS 27 and Simulators): WebDriverAgent (`phone wda` or `--wda-url`) over an isolated tunnel, USB `usbmuxd`/`iproxy`, or iOS Simulators, plus local `vphone-cli` 3.x virtual Apple devices (`vphone.sock`).
- Android: Wi-Fi (`adb connect` and Wireless Debugging), USB `adb`, and Android Emulators (phones, tablets, Android TV, Fire TV, and Wear OS).

Never describe local phone control as limited to wired USB.

## Pull request rules

- **Small, focused PRs.** Keep each pull request to one clear change. Avoid mixing unrelated refactors, formatting churn, or multiple fixes in one PR.
- **Run checks first.** Verify the Rust workspace before pushing:
  - `cargo fmt --all -- --check`
  - `cargo clippy -p phone-cli --all-targets -- -D warnings`
  - `cargo test -p phone-cli -p lusor-format -p lusor-drivers`
  - For app maps, run `phone map sanitize` and `phone map validate <path> --strict`.
- **Keep local control clean.** Avoid `unsafe` code and `.unwrap()` calls in production paths, and keep local control free of model API keys and default telemetry.
- **DCO sign-off.** Sign off every commit with `git commit -s` (`Signed-off-by:`).
- **CLA v1.0.** Sign the Lusor Contributor License Agreement at `https://lusor.ai/cla` before a PR can be merged or adopted.
- **Plain punctuation.** Never use em dashes or en dashes in docs, PR descriptions, changelogs, or user-facing copy. In `SKILL.md` files, also avoid double hyphens (`--`).
- **Honest AI disclosure.** AI coding tools are welcome when you understand, review, and test every line you submit. Disclose AI assistance honestly in the pull request description.
- **Safety and privacy.** Never commit secrets, pairing records, credentials, personal data, or security bypasses (no CAPTCHA solving, 2FA/SMS interception, or rate-limit evasion).
