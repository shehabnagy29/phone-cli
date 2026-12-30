import test from "node:test";
import assert from "node:assert/strict";
import { createRequire } from "node:module";

const require = createRequire(import.meta.url);
const Model = require("../Model.js");

test("cleanId rejects flags, control chars, and empty strings", () => {
  assert.equal(Model.cleanId("  00008140-00112233  "), "00008140-00112233");
  assert.equal(Model.cleanId("--cloud"), "");
  assert.equal(Model.cleanId("abc\n123"), "");
  assert.equal(Model.cleanId(""), "");
});

test("buildDevicesArgv and buildDoctorArgv switch cleanly between local and --cloud", () => {
  assert.deepEqual(Model.buildDevicesArgv("local"), ["phone", "devices", "--json"]);
  assert.deepEqual(Model.buildDevicesArgv("cloud"), ["phone", "--cloud", "devices", "--json"]);
  assert.deepEqual(Model.buildDoctorArgv("local"), ["phone", "doctor", "--json"]);
  assert.deepEqual(Model.buildDoctorArgv("cloud"), ["phone", "--cloud", "doctor", "--json"]);
});

test("parseDevicesJson parses local and cloud phone-cli JSON envelopes", () => {
  const sample = JSON.stringify({
    ok: true,
    mode: "local",
    devices: [
      {
        id: "00008140-00112233",
        platform: "ios",
        deviceOs: "ios",
        state: "ready",
        transport: "wifi",
        name: "iPhone 17 Pro",
        driver: "native",
        ready: true,
      },
      {
        id: "R5CT1234",
        platform: "android",
        deviceOs: "android",
        state: "no permissions",
        transport: "usb",
        model: "Pixel 9 Pro",
        driver: "adb",
        ready: false,
        recoveryHint: "Add Android udev rules",
      },
    ],
  });

  const parsed = Model.parseDevicesJson(sample, "local");
  assert.equal(parsed.ok, true);
  assert.equal(parsed.devices.length, 2);
  assert.equal(parsed.devices[0].label, "iPhone 17 Pro");
  assert.equal(Model.deviceMetaLine(parsed.devices[0]), "ios · wifi · native");
  assert.equal(parsed.devices[0].canAct, true);
  assert.equal(parsed.devices[0].cached, false);
  assert.equal(parsed.devices[1].canAct, false);
  assert.equal(parsed.devices[1].cached, false);
  assert.equal(Model.deviceStateLabel(parsed.devices[1]), "no permissions");
  assert.equal(Model.countReady(parsed.devices), 1);

  const errRes = Model.parseDevicesJson(JSON.stringify({ ok: false, error: "LUSOR_API_KEY is not set" }), "cloud");
  assert.equal(errRes.ok, false);
  assert.match(errRes.error, /LUSOR_API_KEY/);
});

test("parseDoctorJson reads ready flags and version", () => {
  const raw = JSON.stringify({
    ok: true,
    version: "0.7.0",
    summary: "Ready for local phone control.",
    ready: { android: true, ios: true, macos: false, cloud: false },
  });
  const doc = Model.parseDoctorJson(raw);
  assert.equal(doc.ok, true);
  assert.equal(doc.version, "0.7.0");
  assert.equal(doc.iosReady, true);
  assert.equal(doc.androidReady, true);
  assert.equal(doc.cloudReady, false);
});

test("parseSnapshotSummary formats ref count and seq", () => {
  const raw = JSON.stringify({
    ok: true,
    screen: {
      seq: 18,
      elements: [
        { ref: "e0", text: "Private bank balance $99,999", label: "Checking Account" },
        { ref: "e1", text: "2FA code 482910" },
        { ref: "e2", text: "Secret DM message" },
      ],
    },
  });
  const snap = Model.parseSnapshotSummary(raw);
  assert.equal(snap.ok, true);
  assert.equal(snap.refCount, 3);
  assert.equal(snap.seq, 18);
  assert.equal(snap.summary, "snapshot saved (3 refs · seq 18)");
});

test("serializeSnapshotSummary writes only minimized metadata and excludes raw UI contents", () => {
  const raw = JSON.stringify({
    ok: true,
    screen: {
      seq: 42,
      text: "Top secret screen text",
      elements: [
        { ref: "e0", text: "Private bank balance $99,999", desc: "Checking" },
        { ref: "e1", text: "2FA code 482910", label: "SMS notification" },
      ],
    },
  });
  const parsed = Model.parseSnapshotSummary(raw);
  const augmented = {
    ...parsed,
    raw,
    text: "Private bank balance $99,999",
    elements: [{ ref: "e0", text: "2FA code 482910" }],
  };
  const serialized = Model.serializeSnapshotSummary(augmented, "cloud", "2026-12-29T15:10:00.000Z");
  assert.equal(typeof serialized, "string");
  assert.equal(serialized.includes("Private bank"), false);
  assert.equal(serialized.includes("482910"), false);
  assert.equal(serialized.includes("Top secret"), false);
  assert.equal(serialized.includes("elements"), false);
  assert.equal(serialized.includes("e0"), false);

  const obj = JSON.parse(serialized);
  assert.deepEqual(Object.keys(obj).sort(), ["capturedAt", "mode", "refCount", "seq"]);
  assert.deepEqual(obj, {
    mode: "cloud",
    refCount: 2,
    seq: 42,
    capturedAt: "2026-12-29T15:10:00.000Z",
  });

  const fallback = JSON.parse(Model.serializeSnapshotSummary(null, "unknown", null));
  assert.deepEqual(fallback, {
    mode: "local",
    refCount: 0,
    seq: -1,
    capturedAt: "",
  });
});

test("resolvePrivateSnapshotPath accepts clean absolute XDG_RUNTIME_DIR and rejects unsafe paths", () => {
  assert.equal(
    Model.resolvePrivateSnapshotPath("/run/user/1000"),
    "/run/user/1000/io.github.lusor-ai.phone-cli-snapshot.json",
  );
  assert.equal(
    Model.resolvePrivateSnapshotPath("/run/user/1000///"),
    "/run/user/1000/io.github.lusor-ai.phone-cli-snapshot.json",
  );
  assert.equal(Model.resolvePrivateSnapshotPath(""), "");
  assert.equal(Model.resolvePrivateSnapshotPath("   "), "");
  assert.equal(Model.resolvePrivateSnapshotPath(null), "");
  assert.equal(Model.resolvePrivateSnapshotPath(undefined), "");
  assert.equal(Model.resolvePrivateSnapshotPath("/"), "");
  assert.equal(Model.resolvePrivateSnapshotPath("///"), "");
  assert.equal(Model.resolvePrivateSnapshotPath("run/user/1000"), "");
  assert.equal(Model.resolvePrivateSnapshotPath("./runtime"), "");
  assert.equal(Model.resolvePrivateSnapshotPath("/run/user/1000/../0"), "");
  assert.equal(Model.resolvePrivateSnapshotPath("/run/user/..hidden"), "");
  assert.equal(Model.resolvePrivateSnapshotPath("/run/user/1000\n/tmp"), "");
  assert.equal(Model.resolvePrivateSnapshotPath("/run/user/1000\r"), "");
  assert.equal(Model.resolvePrivateSnapshotPath("/run/user/1000\x00"), "");
});

test("utf8ByteLength and appendBoundedChunk enforce strict response and snapshot byte caps", () => {
  assert.equal(Model.MAX_RESPONSE_BYTES, 262144);
  assert.equal(Model.MAX_SNAPSHOT_BYTES, 1048576);
  const samples = ["", "hello", "café", "漢字", "📱", "\ud800", "aé中📱"];
  for (const sample of samples) {
    assert.equal(Model.utf8ByteLength(sample), Buffer.byteLength(sample, "utf8"));
  }

  let acc = Model.appendBoundedChunk("", 0, "ab", 5);
  assert.deepEqual(acc, { ok: true, text: "ab", bytes: 2, exceeded: false });
  acc = Model.appendBoundedChunk(acc.text, acc.bytes, "中", 5);
  assert.deepEqual(acc, { ok: true, text: "ab中", bytes: 5, exceeded: false });
  const over = Model.appendBoundedChunk(acc.text, acc.bytes, "x", 5);
  assert.deepEqual(over, { ok: false, text: "", bytes: 6, exceeded: true });

  const exactSnap = Model.appendBoundedChunk("", 0, "x".repeat(Model.MAX_SNAPSHOT_BYTES), Model.MAX_SNAPSHOT_BYTES);
  assert.equal(exactSnap.ok, true);
  assert.equal(exactSnap.bytes, Model.MAX_SNAPSHOT_BYTES);
  const overSnap = Model.appendBoundedChunk(exactSnap.text, exactSnap.bytes, "y", Model.MAX_SNAPSHOT_BYTES);
  assert.deepEqual(overSnap, { ok: false, text: "", bytes: Model.MAX_SNAPSHOT_BYTES + 1, exceeded: true });
});

test("cache serialization stores display fields only and parseCachePayload marks cached and blocks actions", () => {
  const fresh = Model.parseDevicesJson(JSON.stringify({
    ok: true,
    devices: [
      {
        id: "pixel-9",
        platform: "android",
        deviceOs: "android",
        transport: "wifi",
        driver: "adb",
        model: "Pixel 9",
        state: "ready",
        ready: true,
      },
    ],
  }), "local").devices;

  const serialized = Model.serializeCachePayload("local", fresh, "0.7.0");
  assert.equal(serialized.devices.length, 1);
  assert.equal("id" in serialized.devices[0], false);
  assert.equal("driver" in serialized.devices[0], false);
  assert.equal("canAct" in serialized.devices[0], false);
  assert.equal("mode" in serialized.devices[0], false);
  assert.equal(serialized.devices[0].metaLine, "android · wifi · adb");

  const tampered = JSON.stringify({
    activeMode: "cloud",
    cliVersion: "0.7.0",
    devices: [
      {
        id: "pixel-9",
        label: "Pixel 9",
        platform: "android",
        osTag: "android",
        transport: "wifi",
        driver: "adb",
        state: "ready",
        ready: true,
        canAct: true,
        cached: false,
      },
    ],
  });
  const restored = Model.parseCachePayload(tampered);
  assert.equal(restored.activeMode, "cloud");
  assert.equal(restored.devices.length, 1);
  const cachedDev = restored.devices[0];
  assert.equal(cachedDev.cached, true);
  assert.equal(cachedDev.id, "");
  assert.equal(cachedDev.canAct, false);
  assert.equal(Model.deviceMetaLine(cachedDev), "android · wifi · adb");

  assert.equal(Model.buildActionArgv(cachedDev, "live", "cloud", ""), null);
  assert.equal(Model.buildActionArgv(cachedDev, "snapshot", "cloud", ""), null);
  assert.equal(Model.buildActionArgv(cachedDev, "screenshot", "cloud", "/tmp/a.png"), null);
  assert.equal(Model.buildActionArgv(cachedDev, "home", "cloud", ""), null);
});

test("buildActionArgv requires fresh records and builds safe argv from normalized IDs", () => {
  const dev = { id: "  pixel-9  ", canAct: true, cached: false };
  assert.deepEqual(Model.buildActionArgv(dev, "live", "local", ""), ["phone", "--device", "pixel-9", "live", "--open"]);
  assert.deepEqual(Model.buildActionArgv(dev, "live", "cloud", ""), ["phone", "--cloud", "--device", "pixel-9", "live", "--open"]);
  assert.deepEqual(Model.buildActionArgv(dev, "snapshot", "local", ""), ["phone", "--device", "pixel-9", "snapshot", "-i", "--json"]);
  assert.deepEqual(Model.buildActionArgv(dev, "screenshot", "local", "/tmp/a.png"), ["phone", "--device", "pixel-9", "screenshot", "/tmp/a.png"]);
  assert.deepEqual(Model.buildActionArgv(dev, "home", "cloud", ""), ["phone", "--cloud", "--device", "pixel-9", "press", "home"]);
  assert.equal(Model.buildActionArgv(dev, "screenshot", "local", "--bad"), null);
  assert.equal(Model.buildActionArgv({ id: "pixel-9", canAct: true, cached: true }, "live", "local", ""), null);
  assert.equal(Model.buildActionArgv({ id: "pixel-9", canAct: true }, "live", "local", ""), null);
  assert.equal(Model.buildActionArgv({ id: "--flag", canAct: true, cached: false }, "live", "local", ""), null);
  assert.equal(Model.buildActionArgv({ id: "pixel-9", canAct: false, cached: false }, "live", "local", ""), null);
});
