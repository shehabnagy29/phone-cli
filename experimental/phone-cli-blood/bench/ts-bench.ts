import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const args = process.argv.slice(2);
if (args.includes("--version") || args.includes("-V")) {
  console.log("phone-cli-ts-bench 0.1.0");
  process.exit(0);
}

let filePath = "";
let fmt: "compact" | "default" | "full" = "default";
let width = 1080;
let height = 2400;
let benchIters = 0;

for (let i = 0; i < args.length; i += 1) {
  const a = args[i];
  if (a === "--file" && args[i + 1]) {
    filePath = args[++i];
  } else if (a === "--format" && args[i + 1]) {
    const v = args[++i];
    if (v === "compact" || v === "full" || v === "default") fmt = v;
  } else if (a === "--width" && args[i + 1]) {
    width = Number(args[++i]);
  } else if (a === "--height" && args[i + 1]) {
    height = Number(args[++i]);
  } else if (a === "--bench-iters" && args[i + 1]) {
    benchIters = Number(args[++i]);
  }
}

if (!filePath) {
  console.error(
    "Usage: bun ts-bench.ts --file <path> [--format default|compact|full] [--bench-iters <n>]",
  );
  process.exit(2);
}

const lusorRoot = process.env.LUSOR_PUBLIC_ROOT
  ? resolve(process.env.LUSOR_PUBLIC_ROOT)
  : resolve(import.meta.dir, "../../..");

const formatMod = await import(
  pathToFileURL(resolve(lusorRoot, "packages/format/src/index.ts")).href
);
const uiaMod = await import(
  pathToFileURL(resolve(lusorRoot, "packages/local/src/drivers/uiautomator.ts")).href
);

const xml = readFileSync(resolve(filePath), "utf8");
const screen = { width, height };

if (benchIters > 0) {
  for (let w = 0; w < 3; w += 1) {
    const n0 = uiaMod.parseUiautomatorXml(xml, screen);
    formatMod.formatElements(n0, { verbosity: fmt });
  }
  const samplesNs: number[] = [];
  const start = Bun.nanoseconds();
  let lastNodes = 0;
  let lastElements = 0;
  let lastBytes = 0;
  let totalBytes = 0;
  for (let iter = 0; iter < benchIters; iter += 1) {
    const t0 = Bun.nanoseconds();
    const nodes = uiaMod.parseUiautomatorXml(xml, screen);
    lastNodes = nodes.length;
    const res = formatMod.formatElements(nodes, { verbosity: fmt });
    samplesNs.push(Bun.nanoseconds() - t0);
    lastElements = res.element_count;
    lastBytes = Buffer.byteLength(res.elements, "utf8");
    totalBytes += lastBytes;
  }
  const elapsedNs = Bun.nanoseconds() - start;
  samplesNs.sort((a, b) => a - b);
  const p50Ns = samplesNs[Math.floor((samplesNs.length - 1) / 2)];
  const p95Idx = Math.min(
    Math.ceil(samplesNs.length * 0.95) - 1,
    samplesNs.length - 1,
  );
  const p95Ns = samplesNs[p95Idx];
  const perIterUs = elapsedNs / (benchIters * 1000);
  console.log(
    JSON.stringify({
      iterations: benchIters,
      elapsed_ns: elapsedNs,
      per_iter_us: Number(perIterUs.toFixed(3)),
      median_us: Number((p50Ns / 1000).toFixed(3)),
      p95_us: Number((p95Ns / 1000).toFixed(3)),
      node_count: lastNodes,
      element_count: lastElements,
      output_bytes: lastBytes,
      total_bytes: totalBytes,
    }),
  );
  process.exit(0);
}

const nodes = uiaMod.parseUiautomatorXml(xml, screen);
const res = formatMod.formatElements(nodes, { verbosity: fmt });
process.stdout.write(`${res.elements}\n`);
