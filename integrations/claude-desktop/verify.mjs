#!/usr/bin/env node
import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

function usage() {
  console.error("Usage: node verify.mjs <phone-cli.mcpb> [--call <tool>] [--params <json>] [--timeout <seconds>]");
  process.exit(2);
}

const argv = process.argv.slice(2);
if (argv.length === 0) usage();

let bundlePath = "";
let extraCall = "";
let extraParams = {};
let timeoutSec = 60;

for (let i = 0; i < argv.length; i++) {
  const arg = argv[i];
  if (arg === "--call") extraCall = argv[++i] || "";
  else if (arg === "--params") extraParams = JSON.parse(argv[++i] || "{}");
  else if (arg === "--timeout") timeoutSec = Number(argv[++i] || "60");
  else if (arg.startsWith("-")) usage();
  else bundlePath = arg;
}

if (!bundlePath) usage();
bundlePath = path.resolve(bundlePath);
if (!fs.existsSync(bundlePath)) {
  console.error(`Bundle not found: ${bundlePath}`);
  process.exit(1);
}

const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "phone-cli-mcpb-"));
process.on("exit", () => {
  try {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  } catch {}
});
const unpack = spawnSync("unzip", ["-q", bundlePath, "-d", tmpDir], { encoding: "utf8" });
if (unpack.status !== 0) {
  console.error(`Failed to unzip bundle: ${unpack.stderr || unpack.stdout}`);
  process.exit(1);
}

const manifestPath = path.join(tmpDir, "manifest.json");
if (!fs.existsSync(manifestPath)) {
  console.error("Bundle is missing manifest.json");
  process.exit(1);
}
const manifest = JSON.parse(fs.readFileSync(manifestPath, "utf8"));
const mcpConfig = manifest?.server?.mcp_config;
if (!mcpConfig || typeof mcpConfig.command !== "string") {
  console.error("manifest.json is missing server.mcp_config.command");
  process.exit(1);
}

function substitute(value) {
  return String(value)
    .replaceAll("${__dirname}", tmpDir)
    .replaceAll("${HOME}", os.homedir());
}

const command = substitute(mcpConfig.command);
const args = (mcpConfig.args || []).map(substitute);
const env = { ...process.env };
for (const [key, value] of Object.entries(mcpConfig.env || {})) {
  env[key] = substitute(value);
}

const unresolved = [command, ...args, ...Object.values(mcpConfig.env || {})].find((value) => /\$\{/.test(String(value)));
if (unresolved) {
  console.error(`Unresolved manifest variable in ${unresolved}`);
  process.exit(1);
}

const child = spawn(command, args, { cwd: tmpDir, env, stdio: ["pipe", "pipe", "pipe"] });
let stderr = "";
let stdoutNoise = "";
let buffer = "";
const pending = new Map();
let nextId = 1;

function fail(message) {
  console.error(`FAIL: ${message}`);
  try {
    child.kill("SIGKILL");
  } catch {}
  process.exit(1);
}

const timer = setTimeout(() => fail(`timed out after ${timeoutSec}s`), timeoutSec * 1000);

child.stderr.on("data", (chunk) => {
  stderr += chunk.toString();
});
child.on("error", (err) => fail(`failed to launch server: ${err.message}`));
child.on("exit", (code, signal) => {
  if (pending.size > 0) fail(`server exited before answering (code=${code}, signal=${signal})`);
});

child.stdout.on("data", (chunk) => {
  buffer += chunk.toString();
  let index;
  while ((index = buffer.indexOf("\n")) >= 0) {
    const line = buffer.slice(0, index).trim();
    buffer = buffer.slice(index + 1);
    if (!line) continue;
    let message;
    try {
      message = JSON.parse(line);
    } catch {
      stdoutNoise += `${line}\n`;
      continue;
    }
    if (message.id !== undefined && pending.has(message.id)) {
      const { resolve, reject } = pending.get(message.id);
      pending.delete(message.id);
      if (message.error) reject(new Error(JSON.stringify(message.error)));
      else resolve(message.result);
    }
  }
});

function request(method, params) {
  const id = nextId++;
  return new Promise((resolve, reject) => {
    pending.set(id, { resolve, reject });
    child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id, method, params })}\n`);
  });
}

function notify(method, params) {
  child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", method, params })}\n`);
}

function textOf(result) {
  const blocks = result?.content || [];
  return blocks
    .filter((block) => block.type === "text")
    .map((block) => block.text)
    .join("\n");
}

try {
  const init = await request("initialize", {
    protocolVersion: "2024-11-05",
    capabilities: {},
    clientInfo: { name: "phone-cli-mcpb-verify", version: "1.0.0" },
  });
  notify("notifications/initialized", {});
  const listed = await request("tools/list", {});
  const tools = listed?.tools || [];
  const names = tools.map((tool) => tool.name);
  if (names.length !== 15) {
    throw new Error(`expected 15 tools, got ${names.length}: ${names.join(", ")}`);
  }
  if (!names.every((name) => name.startsWith("phone_"))) {
    throw new Error(`unexpected tool name: ${names.join(", ")}`);
  }

  const devices = await request("tools/call", { name: "phone_devices", arguments: {} });
  if (devices?.isError) {
    throw new Error(`phone_devices returned an error: ${textOf(devices)}`);
  }
  console.log(`manifest: ${manifest.name} ${manifest.version} (manifest_version ${manifest.manifest_version})`);
  console.log(`server: ${init?.serverInfo?.name || "unknown"} ${init?.serverInfo?.version || ""}`.trim());
  console.log(`tools (${names.length}): ${names.join(", ")}`);
  console.log(`phone_devices: ${textOf(devices).slice(0, 500)}`);

  if (extraCall) {
    const extra = await request("tools/call", { name: extraCall, arguments: extraParams });
    if (extra?.isError) {
      throw new Error(`${extraCall} returned an error: ${textOf(extra)}`);
    }
    console.log(`call ${extraCall}: ok`);
    console.log(textOf(extra).slice(0, 2000));
  }

  if (stdoutNoise) {
    throw new Error(`server wrote non-JSON to stdout:\n${stdoutNoise}`);
  }
  if (stderr.trim()) {
    console.log(`stderr: ${stderr.trim().slice(0, 500)}`);
  }
  console.log("PASS");
  clearTimeout(timer);
  child.kill("SIGTERM");
  process.exit(0);
} catch (err) {
  clearTimeout(timer);
  fail(err instanceof Error ? err.message : String(err));
}
