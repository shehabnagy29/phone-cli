# Contributing to phone-cli

Thanks for helping improve `phone-cli`. Issues and pull requests are welcome. Please read our [Code of Conduct](CODE_OF_CONDUCT.md) before participating.

`github.com/lusor-ai/phone-cli` is the pull request home for the Rust `phone` CLI, platform drivers, MCP server, sanitized app maps under `app_maps/`, and documentation under `docs/`. Until the app skills catalog cutover completes, mobile app skill pull requests go to [github.com/lusor-ai/lusor](https://github.com/lusor-ai/lusor) (`skills-unverified/<app>/SKILL.md` for new skills and hiring challenges, and `skills/<app>/` for verified updates). `browseapps.sh` renders interactive visual App Maps and verified guides from the catalog.

## How changes reach this repository

This repository is published from Lusor's internal repository as snapshots.

- **Code, docs, and app map pull requests:** Accepted changes are applied internally on single-change pull requests with your `Co-authored-by:` attribution and published onto `main` here as per-contributor commits carrying `Co-authored-by:` trailers. That gives you real git authorship on the [GitHub Contributors](https://github.com/lusor-ai/phone-cli/graphs/contributors) page while keeping release snapshot commits free of unrelated co-authors. Your pull request is then closed with a link to your public commit, and your handle is credited on the matching bullet in [CHANGELOG.md](CHANGELOG.md) and [CONTRIBUTORS.md](CONTRIBUTORS.md).
- **Automated triage:** Pull request triage replies, review checklists, and closeout links are posted by `lusor-bot[bot]`.

## Pull requests

- Keep each pull request to one clear change, and explain what it fixes or adds and how you tested it.
- Run the formatting, lint, and test checks for every crate or map you touch before pushing.
- Avoid em dashes and en dashes in documentation, changelogs, and user-facing copy. In `SKILL.md` files, also avoid double hyphens (`--`).
- Sign off every commit (`git commit -s`) to certify the [Developer Certificate of Origin](https://developercertificate.org/): that you wrote the change or otherwise have the right to submit it under this repository's licence.
- If you use coding agents, see [`AGENTS.md`](AGENTS.md) and [`CLAUDE.md`](CLAUDE.md) for quick repository guidelines.

## AI-assisted pull requests

AI coding tools are welcome when you understand, review, and test every line you submit. Disclose AI assistance honestly in the pull request description, run the relevant crate checks or device tasks yourself, and avoid submitting unverified AI-guessed changes or speculative refactors.

## Contributor License Agreement

Before a pull request can be merged or published, contributors sign the Lusor Contributor License Agreement (v1.0) at [https://lusor.ai/cla](https://lusor.ai/cla) (full text in [CLA.md](./CLA.md)). The v1.0 CLA covers contributions submitted to any Lusor repository, including `github.com/lusor-ai/phone-cli`, so contributors who have already signed it on another Lusor repository do not need to sign again. After signing, comment `@cla-bot check` on your pull request if the check does not update automatically.

## Pull request types

### 1. CLI, drivers, and MCP server

The Rust workspace lives under `crates/`. Keep changes focused, avoid `unsafe` code and `.unwrap()` calls in production paths, and keep local control free of model API keys and default telemetry.

Verify your branch from `crates/` before opening a pull request:

```bash
cargo fmt --all -- --check
cargo clippy -p phone-cli --all-targets -- -D warnings
cargo test -p phone-cli -p lusor-format -p lusor-drivers
```

Include a short note in your pull request describing the real device, emulator, or simulator and OS version you tested against. Local phone control supports iPhone over USB, Wi-Fi, Tailscale, isolated WebDriverAgent tunnels (`--wda-url`), local `vphone-cli` 3.x VMs (`vphone.sock`), and iOS Simulators, and Android over Wi-Fi (`adb connect` and Wireless Debugging), USB `adb`, and Android Emulators.

### 2. Mobile app skills (transition routing)

Until the app skills catalog cutover completes, open mobile app skill pull requests on [github.com/lusor-ai/lusor](https://github.com/lusor-ai/lusor) following [lusor-ai/lusor CONTRIBUTING.md](https://github.com/lusor-ai/lusor/blob/main/CONTRIBUTING.md):

- **New app skills and hiring challenges.** Submit under `skills-unverified/<app>/SKILL.md` in `github.com/lusor-ai/lusor`.
- **Verified updates to existing app skills.** Submit under `skills/<app>/` in `github.com/lusor-ai/lusor` (with optional `references/*.md` files when needed).
- Write clear, concise steps that work with `phone snapshot`, `phone tap`, `phone type`, `phone scroll`, and `phone press`.
- Never include personal account credentials, emails, phone numbers, session IDs, or private tokens.
- Note the app version, platform (`ios` or `android`), and device, emulator, or simulator used to verify the skill.

### 3. Sanitized app maps (`app_maps/<app>/app-map.json`)

App maps store sanitized screen graphs that power `phone map route` and visual App Maps on `browseapps.sh`. Every submitted file must follow [app_maps/SCHEMA.md](./app_maps/SCHEMA.md).

Capture, sanitize, and verify your map locally before committing:

```bash
# 1. Explore an app locally with zero LLM API keys (supports --checkpoint and --resume)
phone walk --app com.android.settings --max-steps 20 --max-depth 3 \
  --checkpoint /tmp/walk.checkpoint.json \
  --out /tmp/raw-map.json

# Or record transitions while navigating manually on your phone:
phone map record --steps 15 --interval-ms 1000 --out /tmp/raw-map.json

# 2. Scrub PII, secrets, session IDs, and raw coordinate-only point edges
phone map sanitize /tmp/raw-map.json --out app_maps/android-settings/app-map.json

# 3. Verify strict schema compliance and route lookup
phone map validate app_maps/android-settings/app-map.json --strict
phone map show app_maps/android-settings/app-map.json --format mermaid
phone map route app_maps/android-settings/app-map.json --to "Wi-Fi"
```

Pull requests adding or modifying `app_maps/<app>/app-map.json` must pass `phone map validate <path> --strict` with zero errors.

## Privacy and security rules

Never commit personal emails, phone numbers, payment card numbers, bearer tokens, JWTs, API keys, pairing records, or raw `session_id` fields in code, fixtures, skills, or app maps. Do not add security bypasses, private hostnames, or vendor-specific glue.

Do not open a public issue for a security vulnerability; see [.github/SECURITY.md](.github/SECURITY.md).

## License

`phone-cli` is licensed under the [MIT License](./LICENSE).
