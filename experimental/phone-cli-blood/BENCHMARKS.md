# TypeScript vs Rust vs Blood benchmarks

Reproducible 3-way parity and performance benchmarks comparing TypeScript (`@lusor/format` via Bun and the Node `phone.js` wrapper), Rust (`phone-cli` and `lusor-format`), and Blood (`blood-phone`).

> Default `phone-cli` is pure Rust. Blood `0.0.22` is a pre-alpha compiler. `blood-phone` includes the flat local CLI, ADB and loopback WDA transports, generational snapshot refs, Markdown `read`, and the pure-Blood stdio MCP server, while omitting TLS, cryptography, native iOS 27 CoreDevice drivers, browser CDP, and cloud APIs on purpose.

## Machine and toolchains

Measured from `bash bench/run.sh`:

- **OS:** Linux `6.8.0-52-generic` x86_64 GNU/Linux
- **CPU:** AMD EPYC 7F72 24-Core Processor (48 vCPU)
- **Blood:** `blood 0.0.22 (#22a8a91f, store vintage #97d9c993)` (`blood build --release`)
- **Rust:** `rustc 1.94.1 (e408947bf 2026-03-25)` (`cargo build --release`)
- **TypeScript runtime:** `bun 1.4.4`
- **Node runtime:** `node v22.23.4`

## Reproduce

Run from this directory inside a `phone-cli` or `lusor` checkout (or set `LUSOR_REPO_ROOT` to the checkout path):

```bash
bash bench/run.sh
```

Optional environment variables let you point the startup and size checks at prebuilt artifacts:

```bash
PHONE_CLI_RUST_BIN=/path/to/target/release/phone \
PHONE_CLI_NODE_WRAPPER=/path/to/packages/phone-cli/bin/phone.js \
bash bench/run.sh
```

The script builds `blood-phone` and the Rust `lusor-format` benchmark binary in release mode inside a temporary directory, checks byte-exact SHA-256 parity across all fixtures before timing anything, and exits non-zero if any output differs by a single byte.

## Fixture provenance

All three XML inputs are committed under `bench/fixtures/` so anyone can reproduce exact counts and SHA-256 digests without an attached phone:

- `bench/fixtures/small_settings.xml` (11,573 B, 31 XML nodes, 30 visible, 14 interactive): synthetic Android `uiautomator dump` XML modeling a Settings screen (`1080x2400`) with a search bar, list rows, switches, and named XML entities.
- `bench/fixtures/medium_feed.xml` (27,623 B, 105 XML nodes, 104 visible, 59 interactive): synthetic Android `uiautomator dump` XML modeling a reader feed with single-quoted and double-quoted attributes, named and numeric entities, Korean Hangul labels, a `password="true"` input, and Android 16 `drawing-order` attributes.
- `bench/fixtures/large_catalog.xml` (111,397 B, 440 XML nodes, 390 visible, 152 interactive): synthetic dense e-commerce hierarchy (`1080x2400`) with a `com.android.systemui` status bar, filter chips, multi-column cards, and off-screen clipped nodes.

## 1. Byte-exact output parity

All three implementations parse the same XML fixtures (`1080x2400`) and emit identical UTF-8 output bytes in both `default` and `compact` modes.

| Fixture | Raw XML | Visible nodes | Interactive | Mode | Output bytes | SHA-256 prefix (TS = Rust = Blood) |
| --- | ---: | ---: | ---: | --- | ---: | --- |
| `small_settings.xml` | 11,573 B | 30 | 14 | `default` | 2,226 B | `4c53944a15bd234d` |
| `small_settings.xml` | 11,573 B | 30 | 14 | `compact` | 447 B | `7c011f4a57b10ab4` |
| `medium_feed.xml` | 27,623 B | 104 | 59 | `default` | 8,798 B | `ffae1870017cd6c4` |
| `medium_feed.xml` | 27,623 B | 104 | 59 | `compact` | 2,574 B | `8462ee4b5b7ac4df` |
| `large_catalog.xml` | 111,397 B | 390 | 152 | `default` | 32,667 B | `c7ec8cfd5364ed1a` |
| `large_catalog.xml` | 111,397 B | 390 | 152 | `compact` | 5,492 B | `3d7f85506b23b62b` |

`blood-phone format --parity-json` also passed **269/269** cases in `golden_parity.json` with 0 mismatches.

## 2. Stripped release binary sizes

| Artifact | Unstripped | Stripped | Scope |
| --- | ---: | ---: | --- |
| Blood CLI (`blood-phone`) | 1,518,992 B (1.45 MiB) | 1,518,992 B (1.45 MiB) | Flat local CLI, stdio MCP server (11 tools), Markdown `read`, ADB, loopback HTTP WDA, XML parser/formatter; zero TLS/crypto |
| Rust CLI (`phone` 0.1.1) | 6,921,080 B (6.60 MiB) | 6,921,080 B (6.60 MiB) | Full production CLI: iOS 27 native driver, ADB, WDA, `--cloud` (`rustls`), MCP, CDP, skills |
| Rust bench (`phone-cli-rust-bench`) | 752,192 B (0.72 MiB) | 556,032 B (0.53 MiB) | Minimal XML parse and format binary only; no CLI subcommands or networking |
| Bun runtime (`bun`) | 107,308,936 B (102.34 MiB) | n/a | Runtime required to execute TypeScript directly (excludes `node_modules`) |

## 3. Cold `--version` CLI startup latency

25 sequential process spawns after 3 warmups.

| Command | Median | p95 | Min | Max |
| --- | ---: | ---: | ---: | ---: |
| Blood CLI (`blood-phone --version`) | 1.17 ms | 1.68 ms | 0.97 ms | 2.48 ms |
| Rust CLI (`phone --version`) | 1.76 ms | 2.68 ms | 1.51 ms | 2.74 ms |
| Rust bench (`phone-cli-rust-bench --version`) | 1.32 ms | 2.09 ms | 0.99 ms | 2.35 ms |
| TypeScript (`bun bench/ts-bench.ts --version`) | 13.24 ms | 15.02 ms | 10.09 ms | 15.09 ms |
| Node npm wrapper (`node phone.js --version`, `PHONE_CLI_BIN=phone`) | 45.48 ms | 53.42 ms | 36.90 ms | 76.49 ms |

Direct native execution avoids roughly 44 ms of Node wrapper startup overhead on every command.

## 4. In-process XML parse and format latency

Each runtime warms up 3 iterations, then times each individual parse-and-format iteration in memory across `N` iterations while accumulating total output bytes to prevent dead-code elimination.

| Fixture and mode | Iters | TS (Bun) median / p95 | Rust median / p95 | Blood median / p95 | Blood vs TS (median) | Rust vs Blood (median) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `small_settings.xml` (`default`) | 500 | 522.9 / 885.6 us | 81.2 / 95.1 us | 172.8 / 217.4 us | 3.03x faster | 2.13x faster |
| `small_settings.xml` (`compact`) | 500 | 381.2 / 671.9 us | 64.7 / 73.1 us | 141.0 / 153.7 us | 2.70x faster | 2.18x faster |
| `medium_feed.xml` (`default`) | 200 | 1,470.8 / 2,239.1 us | 278.0 / 349.5 us | 585.4 / 618.0 us | 2.51x faster | 2.11x faster |
| `medium_feed.xml` (`compact`) | 200 | 1,066.1 / 1,819.4 us | 143.7 / 204.7 us | 402.3 / 442.6 us | 2.65x faster | 2.80x faster |
| `large_catalog.xml` (`default`) | 100 | 5,957.5 / 8,583.8 us | 763.5 / 947.9 us | 1,547.9 / 2,091.1 us | 3.85x faster | 2.03x faster |
| `large_catalog.xml` (`compact`) | 100 | 3,494.2 / 4,820.5 us | 496.2 / 561.0 us | 990.3 / 1,350.7 us | 3.53x faster | 2.00x faster |

## 5. End-to-end single-shot CLI latency

25 sequential process spawns after 3 warmups reading `medium_feed.xml` (27.6 KB, 105 nodes) from disk, parsing XML, formatting in `default` mode, and writing to stdout.

| Command | Median | p95 | Min | Speedup vs TS (median) |
| --- | ---: | ---: | ---: | ---: |
| TypeScript (`bun bench/ts-bench.ts --file ...`) | 30.61 ms | 35.55 ms | 26.48 ms | 1.0x |
| Rust (`phone-cli-rust-bench --file ...`) | 1.48 ms | 2.20 ms | 1.24 ms | 20.7x |
| Blood (`blood-phone format --file ...`) | 1.92 ms | 2.58 ms | 1.55 ms | 15.9x |

## Caveats

1. **Feature scope drives binary size.** The 6.60 MiB Rust `phone` binary includes the built-in zero-Xcode iOS 27 native driver, `rustls`/`aws-lc-rs` for `--cloud`, CDP, and the skill installer. `blood-phone` (1.45 MiB) includes the full local CLI and 11-tool stdio MCP server while omitting TLS, cryptography, native iOS 27 CoreDevice, and CDP. The minimal Rust parse-and-format binary (`phone-cli-rust-bench`) is 0.53 MiB stripped.
2. **Rust leads in-process XML throughput.** `lusor-format` and `lusor-drivers` in Rust run 2.00x to 2.80x faster than Blood in-process across all 6 fixture/mode combinations, while Blood runs 2.51x to 3.85x faster than TypeScript on Bun and avoids JIT/GC tail spikes.
3. **Device I/O dominates live phone turns.** Real `adb shell uiautomator dump` or iPhone WDA `/state` calls take tens to hundreds of milliseconds on the device itself. Sub-2 ms native startup and sub-millisecond XML formatting matter most for short-lived CLI calls (`devices`, `doctor`, sequential shell turns) and offline tree formatting.
4. **Pre-alpha compiler status.** Blood `0.0.22` is early-stage software and may introduce breaking syntax or standard library changes across versions. Use the Rust `phone-cli` binary for production work.
