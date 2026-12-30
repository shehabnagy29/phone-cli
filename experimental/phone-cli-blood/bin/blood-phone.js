#!/usr/bin/env node
"use strict";

const { spawnSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const DEFAULT_BINARY_VERSION = "0.3.0";
const VERSION = process.env.BLOOD_PHONE_VERSION || DEFAULT_BINARY_VERSION;
const REPO_BASE =
  process.env.BLOOD_PHONE_BASE_URL ||
  "https://github.com/lusor-ai/blood-phone/releases";

const RAW_HELPER_VERSION =
  process.env.PHONE_CLI_HELPER_VERSION &&
  process.env.PHONE_CLI_HELPER_VERSION.trim();
const RAW_HELPER_BASE =
  process.env.PHONE_CLI_HELPER_BASE_URL &&
  process.env.PHONE_CLI_HELPER_BASE_URL.trim();
const HELPER_VERSION = RAW_HELPER_VERSION || "0.7.0";
const HELPER_BASE =
  RAW_HELPER_BASE || "https://github.com/lusor-ai/phone-cli/releases";
const HAS_CUSTOM_HELPER_OVERRIDE = Boolean(RAW_HELPER_VERSION || RAW_HELPER_BASE);

const TARGET_MAP = {
  "darwin-arm64": {
    archive: "blood-phone-darwin-arm64.tar.gz",
    bin: "blood-phone",
    helperTriple: "aarch64-apple-darwin",
    helperPrebuilt: true,
  },
  "darwin-x64": {
    archive: "blood-phone-darwin-x64.tar.gz",
    bin: "blood-phone",
    helperTriple: "x86_64-apple-darwin",
    helperPrebuilt: true,
  },
  "linux-x64": {
    archive: "blood-phone-linux-x64.tar.gz",
    bin: "blood-phone",
    helperTriple: "x86_64-unknown-linux-gnu",
    helperPrebuilt: true,
  },
  "linux-arm64": {
    archive: "blood-phone-linux-arm64.tar.gz",
    bin: "blood-phone",
    helperTriple: "aarch64-unknown-linux-gnu",
    helperPrebuilt: false,
  },
};

function fileExists(p) {
  try {
    return fs.statSync(p).isFile();
  } catch {
    return false;
  }
}

function isExecutableFile(p) {
  try {
    const st = fs.statSync(p);
    if (!st.isFile()) return false;
    if (process.platform === "win32") return true;
    return (st.mode & 0o111) !== 0;
  } catch {
    return false;
  }
}

function findOnPath(binName) {
  const pathEnv = process.env.PATH || "";
  for (const dir of pathEnv.split(path.delimiter)) {
    if (!dir) continue;
    const candidate = path.join(dir, binName);
    if (isExecutableFile(candidate)) {
      return candidate;
    }
  }
  return null;
}

function resolvePlatformTarget() {
  const key = `${process.platform}-${process.arch}`;
  const target = TARGET_MAP[key];
  if (!target) {
    throw new Error(
      `Unsupported platform ${key}. Supported prebuilt targets: ${Object.keys(TARGET_MAP).join(", ")}.`,
    );
  }
  return { key, ...target };
}

function findLocalBinary(binName) {
  const override = process.env.BLOOD_PHONE_BIN && process.env.BLOOD_PHONE_BIN.trim();
  if (override) {
    if (!fileExists(override)) {
      throw new Error(`BLOOD_PHONE_BIN does not point to an existing file: ${override}`);
    }
    return override;
  }

  const pkgDir = path.resolve(__dirname, "..");
  const candidates = [
    path.join(pkgDir, "bin", binName),
    path.join(pkgDir, binName),
    path.join(pkgDir, "phone-cli-blood"),
  ];

  for (const candidate of candidates) {
    if (fileExists(candidate)) {
      return candidate;
    }
  }
  return null;
}

async function fetchBuffer(url, timeoutMs) {
  const opts = { redirect: "follow" };
  if (timeoutMs && typeof AbortSignal !== "undefined" && AbortSignal.timeout) {
    opts.signal = AbortSignal.timeout(timeoutMs);
  }
  const res = await fetch(url, opts);
  if (!res.ok) {
    throw new Error(`Download failed (${res.status} ${res.statusText}): ${url}`);
  }
  const ab = await res.arrayBuffer();
  return Buffer.from(ab);
}

function parseExpectedSha256(checksumsText, archiveName) {
  for (const rawLine of checksumsText.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line || line.startsWith("#")) continue;
    const match = /^([0-9a-fA-F]{64})\s+\*?(.+)$/.exec(line);
    if (!match) continue;
    const [, hash, file] = match;
    if (file === archiveName || path.basename(file) === archiveName) {
      return hash.toLowerCase();
    }
  }
  throw new Error(`Missing SHA-256 entry for ${archiveName} in SHA256SUMS.txt`);
}

function extractTarGz(archivePath, destDir) {
  const res = spawnSync("tar", ["-xzf", archivePath, "-C", destDir], {
    stdio: "pipe",
    encoding: "utf8",
  });
  if (res.status !== 0) {
    throw new Error(`tar extraction failed: ${res.stderr || res.stdout || res.status}`);
  }
}

function resolveDownloadDir() {
  const cleanBase = REPO_BASE.replace(/\/+$/, "");
  if (VERSION === "latest") {
    return cleanBase.endsWith("/latest/download")
      ? cleanBase
      : `${cleanBase}/latest/download`;
  }
  const tag = VERSION.startsWith("v") ? VERSION : `v${VERSION}`;
  return cleanBase.endsWith("/download")
    ? `${cleanBase}/${tag}`
    : `${cleanBase}/download/${tag}`;
}

function resolveHelperDownloadDir() {
  const cleanBase = HELPER_BASE.replace(/\/+$/, "");
  const tag = HELPER_VERSION.startsWith("v")
    ? HELPER_VERSION
    : `v${HELPER_VERSION}`;
  const dir = cleanBase.endsWith("/download")
    ? `${cleanBase}/${tag}`
    : `${cleanBase}/download/${tag}`;
  return { tag, dir };
}

const GLOBAL_VALUE_FLAGS = new Set([
  "-d",
  "--device",
  "--wda-url",
  "--session",
  "--id",
  "--format",
  "--timeout",
]);
const GLOBAL_BOOL_FLAGS = new Set(["--json"]);

function isNonDeviceInvocation(argv) {
  if (argv.length === 0) return true;
  let subcommand = null;
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--") break;
    if (arg === "-V" || arg === "--version" || arg === "-h" || arg === "--help") {
      return true;
    }
    if (GLOBAL_BOOL_FLAGS.has(arg)) {
      continue;
    }
    if (GLOBAL_VALUE_FLAGS.has(arg)) {
      i += 1;
      continue;
    }
    const eqIdx = arg.indexOf("=");
    if (eqIdx > 0 && GLOBAL_VALUE_FLAGS.has(arg.slice(0, eqIdx))) {
      continue;
    }
    if (subcommand === null && !arg.startsWith("-")) {
      subcommand = arg;
    }
  }
  return subcommand === null || subcommand === "format";
}

async function ensureDownloadedBinary(target) {
  const cacheRoot =
    process.env.BLOOD_PHONE_CACHE_DIR ||
    path.join(os.homedir(), ".blood-phone", "bin", VERSION, target.key);
  const cachedBin = path.join(cacheRoot, target.bin);
  if (fileExists(cachedBin)) {
    return cachedBin;
  }

  const downloadDir = resolveDownloadDir();
  const archiveUrl = `${downloadDir}/${target.archive}`;
  const checksumsUrl = `${downloadDir}/SHA256SUMS.txt`;

  const [archiveBuf, checksumsBuf] = await Promise.all([
    fetchBuffer(archiveUrl, 30000),
    fetchBuffer(checksumsUrl, 30000),
  ]);

  const expected = parseExpectedSha256(checksumsBuf.toString("utf8"), target.archive);
  const actual = createHash("sha256").update(archiveBuf).digest("hex");
  if (actual !== expected) {
    throw new Error(
      `SHA-256 mismatch for ${target.archive}: expected ${expected}, got ${actual}`,
    );
  }

  fs.mkdirSync(cacheRoot, { recursive: true, mode: 0o700 });
  const tmpDir = fs.mkdtempSync(path.join(cacheRoot, ".extract-"));
  const archivePath = path.join(tmpDir, target.archive);

  try {
    fs.writeFileSync(archivePath, archiveBuf);
    extractTarGz(archivePath, tmpDir);

    const extractedBin = path.join(tmpDir, target.bin);
    if (!fileExists(extractedBin)) {
      throw new Error(`Archive ${target.archive} did not contain ${target.bin}`);
    }
    fs.renameSync(extractedBin, cachedBin);
    fs.chmodSync(cachedBin, 0o755);
    return cachedBin;
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

async function ensureCompanionIosHelper(target, argv) {
  if (process.env.BLOOD_PHONE_NO_IOS_HELPER === "1") {
    return null;
  }
  if (process.env.BLOOD_PHONE_IOS_HELPER && process.env.BLOOD_PHONE_IOS_HELPER.trim()) {
    return null;
  }
  if (isNonDeviceInvocation(argv)) {
    return null;
  }

  const customHelperDir =
    process.env.BLOOD_PHONE_HELPER_DIR && process.env.BLOOD_PHONE_HELPER_DIR.trim();
  const helperDir = customHelperDir || path.join(os.homedir(), ".blood-phone", "bin");
  const helperDest = path.join(helperDir, "phone");
  if (isExecutableFile(helperDest)) {
    return customHelperDir ? helperDest : null;
  }
  if (findOnPath("phone") || findOnPath("phone-cli")) {
    return null;
  }
  if (!target.helperTriple || (!target.helperPrebuilt && !HAS_CUSTOM_HELPER_OVERRIDE)) {
    return null;
  }

  const { tag, dir } = resolveHelperDownloadDir();
  const archiveName = `phone-cli-${tag}-${target.helperTriple}.tar.gz`;
  const archiveUrl = `${dir}/${archiveName}`;
  const checksumsUrl = `${dir}/SHA256SUMS.txt`;

  try {
    const [archiveBuf, checksumsBuf] = await Promise.all([
      fetchBuffer(archiveUrl, 30000),
      fetchBuffer(checksumsUrl, 30000),
    ]);
    const expected = parseExpectedSha256(checksumsBuf.toString("utf8"), archiveName);
    const actual = createHash("sha256").update(archiveBuf).digest("hex");
    if (actual !== expected) {
      throw new Error(
        `SHA-256 mismatch for ${archiveName}: expected ${expected}, got ${actual}`,
      );
    }

    fs.mkdirSync(helperDir, { recursive: true, mode: 0o700 });
    const tmpDir = fs.mkdtempSync(path.join(helperDir, ".helper-extract-"));
    const archivePath = path.join(tmpDir, archiveName);

    try {
      fs.writeFileSync(archivePath, archiveBuf);
      extractTarGz(archivePath, tmpDir);

      const extractedBin = path.join(tmpDir, "phone");
      if (!fileExists(extractedBin)) {
        throw new Error(`Archive ${archiveName} did not contain phone binary`);
      }
      fs.renameSync(extractedBin, helperDest);
      fs.chmodSync(helperDest, 0o755);
      return customHelperDir ? helperDest : null;
    } finally {
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  } catch (err) {
    const msg = err && err.message ? err.message : String(err);
    console.error(
      `blood-phone: warning: could not fetch companion iOS 27+ helper (${msg}); continuing without zero-Xcode iOS 27+ helper`,
    );
    return null;
  }
}

async function main() {
  const argv = process.argv.slice(2);
  const target = resolvePlatformTarget();
  const binPath = findLocalBinary(target.bin) || (await ensureDownloadedBinary(target));
  const resolvedCustomHelper = await ensureCompanionIosHelper(target, argv);
  const childEnv =
    resolvedCustomHelper &&
    !(process.env.BLOOD_PHONE_IOS_HELPER && process.env.BLOOD_PHONE_IOS_HELPER.trim())
      ? { ...process.env, BLOOD_PHONE_IOS_HELPER: resolvedCustomHelper }
      : process.env;

  const res = spawnSync(binPath, argv, {
    stdio: "inherit",
    env: childEnv,
  });

  if (res.error) {
    console.error(`blood-phone: failed to launch ${binPath}: ${res.error.message}`);
    process.exit(1);
  }
  if (res.signal) {
    process.kill(process.pid, res.signal);
  }
  process.exit(res.status === null ? 1 : res.status);
}

if (require.main === module) {
  main().catch((err) => {
    console.error(`blood-phone: ${err && err.message ? err.message : String(err)}`);
    process.exit(1);
  });
}

module.exports = { isNonDeviceInvocation };
