#!/usr/bin/env bash
set -euo pipefail

export PATH="$HOME/.blood/bin:$HOME/.cargo/bin:$HOME/.bun/bin:$PATH"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BLOOD_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
WORKSPACE_ROOT="${LUSOR_REPO_ROOT:-$(cd "$BLOOD_DIR/../.." && pwd)}"

if [[ -d "$WORKSPACE_ROOT/crates/lusor-format" && -d "$WORKSPACE_ROOT/packages/format" ]]; then
  LUSOR_ROOT="$WORKSPACE_ROOT"
elif [[ -d "$WORKSPACE_ROOT/public/crates/lusor-format" && -d "$WORKSPACE_ROOT/public/packages/format" ]]; then
  LUSOR_ROOT="$WORKSPACE_ROOT/public"
else
  echo "error: could not locate crates/lusor-format and packages/format under $WORKSPACE_ROOT" >&2
  echo "hint: run from experimental/phone-cli-blood inside a phone-cli or lusor checkout, or set LUSOR_REPO_ROOT=/path/to/repo" >&2
  exit 1
fi

export LUSOR_PUBLIC_ROOT="$LUSOR_ROOT"

for cmd in blood cargo bun sha256sum strip; do
  if ! command -v "$cmd" >/dev/null 2>&1; then
    echo "error: required command '$cmd' not found on PATH" >&2
    exit 1
  fi
done

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/phone-cli-blood-bench.XXXXXX")"
RUST_TARGET_DIR="${PHONE_CLI_BLOOD_RUST_TARGET_DIR:-/tmp/phone-cli-blood-rust-bench}"
trap 'rm -rf "$WORK_DIR"' EXIT

echo "=== System & Toolchains ==="
echo "OS:    $(uname -srmo)"
echo "CPU:   $(lscpu | awk -F: '/Model name/{gsub(/^[ \t]+/, "", $2); print $2; exit}') ($(nproc) vCPU)"
echo "Blood: $(blood --version)"
echo "Rust:  $(rustc --version)"
echo "Bun:   bun $(bun --version)"
if command -v node >/dev/null 2>&1; then
  echo "Node:  node $(node --version)"
fi
echo ""

echo "=== Building Release Binaries ==="
BLOOD_BIN="$WORK_DIR/blood-phone"
(cd "$BLOOD_DIR" && blood build --release -o "$BLOOD_BIN")

mkdir -p "$WORK_DIR/rust-bench/src"
cp "$SCRIPT_DIR/rust-bench/src/main.rs" "$WORK_DIR/rust-bench/src/main.rs"
cat > "$WORK_DIR/rust-bench/Cargo.toml" <<EOF
[workspace]

[package]
name = "phone-cli-rust-bench"
version = "0.1.0"
edition = "2021"

[dependencies]
lusor-format = { path = "$LUSOR_ROOT/crates/lusor-format" }
lusor-drivers = { path = "$LUSOR_ROOT/crates/lusor-drivers" }
EOF

CARGO_TARGET_DIR="$RUST_TARGET_DIR" cargo build --release \
  --manifest-path "$WORK_DIR/rust-bench/Cargo.toml" \
  --bin phone-cli-rust-bench --jobs 2 >/dev/null
RUST_BENCH_BIN="$RUST_TARGET_DIR/release/phone-cli-rust-bench"

RUST_PHONE_BIN="${PHONE_CLI_RUST_BIN:-}"
if [[ -z "$RUST_PHONE_BIN" ]]; then
  if [[ -x "$LUSOR_ROOT/crates/target/release/phone" ]]; then
    RUST_PHONE_BIN="$LUSOR_ROOT/crates/target/release/phone"
  elif [[ -d "$LUSOR_ROOT/crates/phone-cli" ]]; then
    CARGO_TARGET_DIR="$RUST_TARGET_DIR" cargo build --release \
      --manifest-path "$LUSOR_ROOT/crates/Cargo.toml" \
      --bin phone --jobs 2 >/dev/null
    RUST_PHONE_BIN="$RUST_TARGET_DIR/release/phone"
  fi
fi

NODE_WRAPPER="${PHONE_CLI_NODE_WRAPPER:-}"
if [[ -z "$NODE_WRAPPER" && -f "$LUSOR_ROOT/packages/phone-cli/bin/phone.js" ]]; then
  NODE_WRAPPER="$LUSOR_ROOT/packages/phone-cli/bin/phone.js"
fi

echo "Built:"
echo "  Blood CLI:      $BLOOD_BIN ($("$BLOOD_BIN" --version))"
echo "  Rust bench bin: $RUST_BENCH_BIN ($("$RUST_BENCH_BIN" --version))"
if [[ -n "$RUST_PHONE_BIN" && -x "$RUST_PHONE_BIN" ]]; then
  echo "  Rust phone CLI: $RUST_PHONE_BIN ($("$RUST_PHONE_BIN" --version))"
fi
if [[ -n "$NODE_WRAPPER" && -f "$NODE_WRAPPER" ]]; then
  echo "  Node wrapper:   $NODE_WRAPPER"
fi
echo "  TS bench:       $SCRIPT_DIR/ts-bench.ts ($(bun "$SCRIPT_DIR/ts-bench.ts" --version))"
echo ""

echo "=== 1. Byte-Exact Parity Check (XML Fixtures: TS vs Rust vs Blood) ==="
FIXTURES=(
  "small_settings.xml"
  "medium_feed.xml"
  "large_catalog.xml"
)
MODES=("default" "compact")

for fx in "${FIXTURES[@]}"; do
  fx_path="$SCRIPT_DIR/fixtures/$fx"
  for mode in "${MODES[@]}"; do
    bun "$SCRIPT_DIR/ts-bench.ts" --file "$fx_path" --format "$mode" > "$WORK_DIR/ts.out"
    "$RUST_BENCH_BIN" --file "$fx_path" --format "$mode" > "$WORK_DIR/rust.out"
    "$BLOOD_BIN" format --file "$fx_path" --format "$mode" > "$WORK_DIR/blood.out"

    sha_ts="$(sha256sum "$WORK_DIR/ts.out" | awk '{print $1}')"
    sha_rs="$(sha256sum "$WORK_DIR/rust.out" | awk '{print $1}')"
    sha_bl="$(sha256sum "$WORK_DIR/blood.out" | awk '{print $1}')"
    bytes_out="$(wc -c < "$WORK_DIR/blood.out")"

    if [[ "$sha_ts" != "$sha_rs" || "$sha_ts" != "$sha_bl" ]]; then
      echo "PARITY MISMATCH on $fx ($mode):" >&2
      echo "  TS:    $sha_ts" >&2
      echo "  Rust:  $sha_rs" >&2
      echo "  Blood: $sha_bl" >&2
      diff -u "$WORK_DIR/ts.out" "$WORK_DIR/blood.out" | head -n 40 >&2 || true
      exit 1
    fi
    printf "  PASS %-20s %-8s %6s bytes  sha256=%s\n" "$fx" "$mode" "$bytes_out" "${sha_bl:0:16}"
  done
done

GOLDEN_JSON="$LUSOR_ROOT/crates/lusor-format/tests/fixtures/golden_parity.json"
if [[ -f "$GOLDEN_JSON" ]]; then
  echo ""
  echo "=== 1b. Golden Formatter Parity Suite (golden_parity.json) ==="
  bun -e '
import { readFileSync } from "node:fs";
import { spawnSync } from "node:child_process";

const goldenPath = process.argv[1];
const bloodBin = process.argv[2];
const cases = JSON.parse(readFileSync(goldenPath, "utf8"));

const proc = spawnSync(bloodBin, ["format", "--parity-json", "--file", goldenPath], {
  encoding: "utf8",
  maxBuffer: 64 * 1024 * 1024,
});
if (proc.status !== 0) {
  console.error("blood --parity-json failed:", proc.stderr || proc.stdout);
  process.exit(1);
}
const actual = JSON.parse(proc.stdout);
if (actual.length !== cases.length) {
  console.error(`FAIL: length mismatch (${actual.length} vs ${cases.length})`);
  process.exit(1);
}
let mismatches = 0;
for (let i = 0; i < cases.length; i += 1) {
  const c = cases[i];
  const exp = c.op === "filter" ? c.expected.map((n: any) => n.stable_id) : c.expected;
  const e = JSON.stringify(exp);
  const a = JSON.stringify(actual[i]);
  if (e !== a) {
    mismatches += 1;
    if (mismatches <= 5) console.error(`MISMATCH [${c.name}]:\n  expected=${e}\n  actual=${a}`);
  }
}
if (mismatches > 0) {
  console.error(`FAIL: ${mismatches}/${cases.length} mismatches`);
  process.exit(1);
}
console.log(`  PASS golden_parity.json: ${cases.length}/${cases.length} exact byte matches (0 mismatches)`);
' "$GOLDEN_JSON" "$BLOOD_BIN"
fi

echo ""
echo "=== 2. Binary Sizes ==="
cp "$BLOOD_BIN" "$WORK_DIR/blood-phone.stripped" && strip "$WORK_DIR/blood-phone.stripped"
cp "$RUST_BENCH_BIN" "$WORK_DIR/rust-bench.stripped" && strip "$WORK_DIR/rust-bench.stripped"
RUST_PHONE_STRIPPED=""
if [[ -n "$RUST_PHONE_BIN" && -x "$RUST_PHONE_BIN" ]]; then
  cp "$RUST_PHONE_BIN" "$WORK_DIR/phone.stripped" && strip "$WORK_DIR/phone.stripped"
  RUST_PHONE_STRIPPED="$WORK_DIR/phone.stripped"
fi

bun -e '
import { statSync } from "node:fs";
const rows: [string, string][] = [
  ["Blood CLI (blood-phone, unstripped)", process.argv[1]],
  ["Blood CLI (blood-phone, stripped)", process.argv[2]],
  ["Rust bench (lusor-format+drivers, unstripped)", process.argv[3]],
  ["Rust bench (lusor-format+drivers, stripped)", process.argv[4]],
];
if (process.argv[5] && process.argv[6]) {
  rows.push(["Rust phone CLI (phone, unstripped)", process.argv[5]]);
  rows.push(["Rust phone CLI (phone, stripped)", process.argv[6]]);
}
rows.push(["Bun runtime binary (for TS context)", process.argv[7]]);
for (const [label, p] of rows) {
  const bytes = statSync(p).size;
  const mb = (bytes / (1024 * 1024)).toFixed(2);
  console.log(`  ${label.padEnd(50)} ${String(bytes).padStart(10)} bytes  (${mb} MiB)`);
}
' "$BLOOD_BIN" "$WORK_DIR/blood-phone.stripped" \
  "$RUST_BENCH_BIN" "$WORK_DIR/rust-bench.stripped" \
  "${RUST_PHONE_BIN:-}" "${RUST_PHONE_STRIPPED:-}" \
  "$(command -v bun)"

echo ""
echo "=== 3. Cold --version Startup Latency (25 runs, 3 warmup) ==="
bun -e '
import { spawnSync } from "node:child_process";

function measure(label: string, cmd: string, args: string[], env?: Record<string, string>, runs = 25) {
  const mergedEnv = env ? { ...process.env, ...env } : process.env;
  for (let w = 0; w < 3; w += 1) {
    const r = spawnSync(cmd, args, { stdio: "ignore", env: mergedEnv });
    if (r.status !== 0) throw new Error(`${label} failed with status ${r.status}`);
  }
  const timesMs: number[] = [];
  for (let i = 0; i < runs; i += 1) {
    const t0 = Bun.nanoseconds();
    const r = spawnSync(cmd, args, { stdio: "ignore", env: mergedEnv });
    const dt = (Bun.nanoseconds() - t0) / 1e6;
    if (r.status !== 0) throw new Error(`${label} failed with status ${r.status}`);
    timesMs.push(dt);
  }
  timesMs.sort((a, b) => a - b);
  const median = timesMs[Math.floor((runs - 1) / 2)];
  const p95 = timesMs[Math.min(Math.ceil(runs * 0.95) - 1, runs - 1)];
  const min = timesMs[0];
  const max = timesMs[runs - 1];
  console.log(
    `  ${label.padEnd(44)} median=${median.toFixed(2).padStart(6)} ms  p95=${p95.toFixed(2).padStart(6)} ms  min=${min.toFixed(2).padStart(6)} ms  max=${max.toFixed(2).padStart(6)} ms`
  );
}

const tsScript = process.argv[1];
const bloodBin = process.argv[2];
const rustBenchBin = process.argv[3];
const rustPhoneBin = process.argv[4];
const nodeWrapper = process.argv[5];

measure("Blood CLI (blood-phone --version)", bloodBin, ["--version"]);
if (rustPhoneBin) {
  measure("Rust CLI (phone --version)", rustPhoneBin, ["--version"]);
}
measure("Rust bench (phone-cli-rust-bench --version)", rustBenchBin, ["--version"]);
measure("TypeScript (bun ts-bench.ts --version)", "bun", [tsScript, "--version"]);
if (nodeWrapper && rustPhoneBin) {
  measure("Node wrapper (node phone.js --version)", "node", [nodeWrapper, "--version"], { PHONE_CLI_BIN: rustPhoneBin });
}
' "$SCRIPT_DIR/ts-bench.ts" "$BLOOD_BIN" "$RUST_BENCH_BIN" "${RUST_PHONE_BIN:-}" "${NODE_WRAPPER:-}"

echo ""
echo "=== 4. In-Process XML Parse + Format Latency (median / p95) ==="
bun -e '
import { spawnSync } from "node:child_process";
import { statSync } from "node:fs";

const tsScript = process.argv[1];
const rustBin = process.argv[2];
const bloodBin = process.argv[3];
const fixtureDir = process.argv[4];

const cases: [string, string, number][] = [
  ["small_settings.xml", "default", 500],
  ["small_settings.xml", "compact", 500],
  ["medium_feed.xml", "default", 200],
  ["medium_feed.xml", "compact", 200],
  ["large_catalog.xml", "default", 100],
  ["large_catalog.xml", "compact", 100],
];

function runJson(cmd: string, args: string[]) {
  const r = spawnSync(cmd, args, { encoding: "utf8" });
  if (r.status !== 0) throw new Error(`${cmd} ${args.join(" ")} failed: ${r.stderr || r.stdout}`);
  return JSON.parse(r.stdout.trim());
}

for (const [fx, mode, iters] of cases) {
  const path = `${fixtureDir}/${fx}`;
  const xmlBytes = statSync(path).size;
  const ts = runJson("bun", [tsScript, "--file", path, "--format", mode, "--bench-iters", String(iters)]);
  const rs = runJson(rustBin, ["--file", path, "--format", mode, "--bench-iters", String(iters)]);
  const bl = runJson(bloodBin, ["format", "--file", path, "--format", mode, "--bench-iters", String(iters)]);

  if (ts.node_count !== rs.node_count || ts.node_count !== bl.node_count ||
      ts.element_count !== rs.element_count || ts.element_count !== bl.element_count ||
      ts.total_bytes !== rs.total_bytes || ts.total_bytes !== bl.total_bytes) {
    throw new Error(`Count mismatch on ${fx} (${mode}): ts=${JSON.stringify(ts)} rs=${JSON.stringify(rs)} bl=${JSON.stringify(bl)}`);
  }

  console.log(
    `  ${fx} (${mode}, ${xmlBytes} B XML, ${bl.node_count} vis nodes, ${bl.element_count} interactive, ${iters} iters):`
  );
  console.log(
    `    TS (Bun):  median=${ts.median_us.toFixed(1).padStart(7)} us  p95=${ts.p95_us.toFixed(1).padStart(7)} us  mean=${ts.per_iter_us.toFixed(1).padStart(7)} us`
  );
  console.log(
    `    Rust:      median=${rs.median_us.toFixed(1).padStart(7)} us  p95=${rs.p95_us.toFixed(1).padStart(7)} us  mean=${rs.per_iter_us.toFixed(1).padStart(7)} us`
  );
  console.log(
    `    Blood:     median=${bl.median_us.toFixed(1).padStart(7)} us  p95=${bl.p95_us.toFixed(1).padStart(7)} us  mean=${bl.per_iter_us.toFixed(1).padStart(7)} us`
  );
}
' "$SCRIPT_DIR/ts-bench.ts" "$RUST_BENCH_BIN" "$BLOOD_BIN" "$SCRIPT_DIR/fixtures"

echo ""
echo "=== 5. End-to-End Single-Shot CLI Parse + Format (medium_feed.xml default, 25 runs) ==="
bun -e '
import { spawnSync } from "node:child_process";

function measure(label: string, cmd: string, args: string[], runs = 25) {
  for (let w = 0; w < 3; w += 1) {
    const r = spawnSync(cmd, args, { stdio: "ignore" });
    if (r.status !== 0) throw new Error(`${label} failed with status ${r.status}`);
  }
  const timesMs: number[] = [];
  for (let i = 0; i < runs; i += 1) {
    const t0 = Bun.nanoseconds();
    const r = spawnSync(cmd, args, { stdio: "ignore" });
    const dt = (Bun.nanoseconds() - t0) / 1e6;
    if (r.status !== 0) throw new Error(`${label} failed with status ${r.status}`);
    timesMs.push(dt);
  }
  timesMs.sort((a, b) => a - b);
  const median = timesMs[Math.floor((runs - 1) / 2)];
  const p95 = timesMs[Math.min(Math.ceil(runs * 0.95) - 1, runs - 1)];
  const min = timesMs[0];
  const max = timesMs[runs - 1];
  console.log(
    `  ${label.padEnd(46)} median=${median.toFixed(2).padStart(6)} ms  p95=${p95.toFixed(2).padStart(6)} ms  min=${min.toFixed(2).padStart(6)} ms`
  );
}

const fx = `${process.argv[4]}/medium_feed.xml`;
measure("TypeScript (bun ts-bench.ts --file ...)", "bun", [process.argv[1], "--file", fx, "--format", "default"]);
measure("Rust (phone-cli-rust-bench --file ...)", process.argv[2], ["--file", fx, "--format", "default"]);
measure("Blood (blood-phone format --file ...)", process.argv[3], ["format", "--file", fx, "--format", "default"]);
' "$SCRIPT_DIR/ts-bench.ts" "$RUST_BENCH_BIN" "$BLOOD_BIN" "$SCRIPT_DIR/fixtures"
