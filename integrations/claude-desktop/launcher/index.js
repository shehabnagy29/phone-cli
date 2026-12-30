#!/usr/bin/env node
"use strict";

const { spawn } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const BUNDLED = {
  darwin: {
    arm64: "phone-darwin-arm64",
    x64: "phone-darwin-x64",
  },
  linux: {
    x64: "phone-linux-x64",
  },
};

const EXTRA_PATH = [
  "/opt/homebrew/bin",
  "/usr/local/bin",
  path.join(os.homedir(), ".local", "bin"),
  path.join(os.homedir(), "Library", "Android", "sdk", "platform-tools"),
  path.join(os.homedir(), "Android", "Sdk", "platform-tools"),
  path.join(os.homedir(), "platform-tools"),
];

function fail(message) {
  process.stderr.write(`phone-cli MCP bundle: ${message}\n`);
  process.exit(1);
}

const binaryName = BUNDLED[process.platform]?.[process.arch];
if (!binaryName) {
  fail(
    `unsupported platform ${process.platform}-${process.arch}. This bundle ships macOS arm64, macOS x64, and Linux x64 builds.`,
  );
}

const binaryPath = path.join(__dirname, "..", "bin", binaryName);
if (!fs.existsSync(binaryPath)) {
  fail(`missing bundled binary ${binaryPath}`);
}

const env = { ...process.env };
const pathDirs = EXTRA_PATH.filter((dir) => fs.existsSync(dir));
const existingPath = env.PATH || env.Path || "";
env.PATH = [...pathDirs, existingPath].filter(Boolean).join(path.delimiter);
delete env.Path;

const child = spawn(binaryPath, process.argv.slice(2), {
  stdio: "inherit",
  env,
});

for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"]) {
  process.on(signal, () => {
    if (!child.killed) {
      child.kill(signal);
    }
  });
}

child.on("error", (err) => fail(`failed to start ${binaryName}: ${err.message}`));
child.on("exit", (code, signal) => {
  if (signal) {
    process.kill(process.pid, signal);
    return;
  }
  process.exit(code === null ? 1 : code);
});
