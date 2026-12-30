# Contributing to blood-phone

Thanks for helping improve `blood-phone`. Issues and pull requests are welcome. Please read our [Code of Conduct](CODE_OF_CONDUCT.md) before participating.

This repository holds the standalone pure-Blood CLI, stdio MCP server, and benchmark suite for local Android (`adb` over Wi-Fi, USB, and emulators), zero-Xcode iOS 27+ (companion `phone` helper over USB, Wi-Fi, and Tailscale), local `vphone.sock` sockets, and loopback iPhone WebDriverAgent (`--wda-url` over an isolated tunnel, USB `iproxy`, or iOS Simulators).

For browser CDP, local Live View, recording, app skills, or sanitized App Maps, contribute to [lusor-ai/phone-cli](https://github.com/lusor-ai/phone-cli).

## How changes reach this repository

This repository is published from Lusor's internal repository as snapshots.

- **Code and docs pull requests:** Accepted changes are applied internally on single-change pull requests with your `Co-authored-by:` attribution and published onto `main` here as per-contributor commits carrying `Co-authored-by:` trailers. That gives you real git authorship on the [GitHub Contributors](https://github.com/lusor-ai/blood-phone/graphs/contributors) page while keeping release snapshot commits free of unrelated co-authors. Your pull request is then closed with a link to your public commit, and your handle is credited on the matching bullet in [CHANGELOG.md](CHANGELOG.md) and [CONTRIBUTORS.md](CONTRIBUTORS.md).
- **Automated triage:** Pull request triage replies, review checklists, and closeout links are posted by `lusor-bot[bot]`.

## Design invariants

All code under `src/` preserves these boundaries:

- Zero external packages or crates
- Zero `std.Unsafe` and zero C FFI
- Zero Blood TLS or cryptographic code (`wda.blood` accepts loopback `http://` URLs only)
- Fixed-argv `adb` and companion helper execution through `std.sys.Process`
- Confined `0700`/`0600` session storage with symlink rejection

## Development workflow

Requires the Blood `0.0.22` toolchain (`blood` on `PATH`) and Node.js 18+ for wrapper checks.

```bash
blood --all-errors check
blood lint
blood test
blood build --release -o ./blood-phone
bash -n install.sh bench/run.sh
node --check bin/blood-phone.js
```

Run benchmarks and verify byte-exact parity against the XML fixtures:

```bash
bash bench/run.sh
```

## Pull requests

- Keep each pull request to one clear change, and explain what it fixes or adds and how you tested it.
- Add or update unit tests in `src/*_tests.blood` using the typed `DeviceTransport` and `McpExecutor` effects.
- Avoid em dashes and en dashes in documentation, changelogs, and user-facing copy.
- Sign off every commit (`git commit -s`) to certify the [Developer Certificate of Origin](https://developercertificate.org/): that you wrote the change or otherwise have the right to submit it under this repository's licence.
- If you use coding agents, see [`AGENTS.md`](AGENTS.md) and [`CLAUDE.md`](CLAUDE.md) for quick repository guidelines.

## AI-assisted pull requests

AI coding tools are welcome when you understand, review, and test every line you submit. Disclose AI assistance honestly in the pull request description, run the Blood compiler checks and tests yourself, and avoid submitting unverified AI-guessed changes or speculative refactors.

## Contributor License Agreement

Signing the [Lusor Contributor License Agreement (v1.0)](CLA.md) at [https://lusor.ai/cla](https://lusor.ai/cla) is required before Lusor can merge or publish your contribution. The v1.0 CLA covers contributions submitted to any Lusor repository, including `github.com/lusor-ai/blood-phone`, so contributors who have already signed it on another Lusor repository do not need to sign again. After signing, comment `@cla-bot check` on your pull request if the check does not update automatically.

## Privacy and security issues

Never commit secrets, device tokens, personal data, raw screen dumps containing private content, or security bypasses.

Do not open a public issue for a vulnerability; see [.github/SECURITY.md](.github/SECURITY.md).

## License

`blood-phone` is licensed under the [MIT License](./LICENSE).
