// Run the script served by LiveServer with deterministic snapshots and no device.
const assert = require("node:assert/strict");
const test = require("node:test");
const vm = require("node:vm");
const html = require("node:fs").readFileSync(0, "utf8");
const script = new vm.Script(html.match(/<script>([\s\S]*?)<\/script>/)[1]);
const tick = () => new Promise(resolve => setImmediate(resolve));

function element() {
  return {
    children: [], style: {}, listeners: {},
    replaceChildren() { this.children = []; },
    appendChild(child) { this.children.push(child); },
    addEventListener(name, fn) { this.listeners[name] = fn; },
    click() { if (!this.disabled) this.listeners.click(); },
  };
}

function screen(seq, names = ["Alpha", "Beta"]) {
  const elements = names.map((label, i) => ({
    ref: "e" + i, label, interactive: true, frame: [10, 50 * i, 100, 40],
  }));
  return { ok: true, app: "demo", seq, screenWidth: 320, screenHeight: 640, elements };
}

async function view() {
  const nodes = new Map();
  const get = id => {
    if (!nodes.has(id)) nodes.set(id, element());
    return nodes.get(id);
  };
  get("overlay-toggle").checked = true;
  const ui = {
    actions: [], reads: 0, next: screen(1), reply: { ok: true },
    list: get("el-list"), tap: get("btn-tap-selected"), type: get("btn-type"),
    input: get("type-input"), targeted: get("type-use-ref"), get,
  };
  async function fetch(url, options) {
    if (url === "/frame.png") return { ok: true, blob: async () => ({}) };
    let data = { ok: true, events: [] };
    if (url === "/snapshot.json") {
      ui.reads++;
      data = await ui.next;
    } else if (url === "/action") {
      ui.actions.push(JSON.parse(options.body));
      data = await ui.reply;
    }
    return { ok: data.ok, status: data.ok ? 200 : 409, json: async () => data };
  }
  script.runInNewContext({
    fetch, URL: { createObjectURL: () => "frame", revokeObjectURL() {} },
    document: { getElementById: get, createElement: element, querySelector() {}, addEventListener() {} },
    window: { setTimeout(fn) { ui.poll = fn; }, clearTimeout() {}, addEventListener() {} },
  });
  await tick();
  ui.list.children[1].click();
  ui.targeted.checked = true;
  ui.input.value = "draft";
  return ui;
}

function assertCleared(ui) {
  assert.equal(ui.tap.disabled, true);
  assert.equal(ui.get("inspector-body").className, "empty");
  for (const node of [...ui.list.children, ...ui.get("overlay-layer").children]) {
    assert.doesNotMatch(node.className, /selected/);
  }
}

test("a stable selection tolerates one pixel from its original frame, without drift", async () => {
  const ui = await view();
  for (const seq of [2, 3]) {
    ui.next = screen(seq, ["Other", "Beta"]);
    ui.next.elements[1].frame[0] += seq - 1;
    await ui.poll();
    if (seq === 2) assert.equal(ui.tap.disabled, false);
  }
  assertCleared(ui);
  assert.equal(ui.reads, 3);
});

test("changed targets cannot be tapped or typed into without reselection", async () => {
  for (const change of [
    s => s.elements.pop(), s => { s.elements[1].interactive = false; },
    s => { s.app = "other"; }, s => { s.screenWidth = 0; },
    s => { s.elements[1].res = "different"; }, s => { s.elements[1].label = "Gamma"; },
  ]) {
    const ui = await view();
    ui.next = screen(2);
    change(ui.next);
    await ui.poll();
    ui.tap.click();
    ui.type.click();
    assert.deepEqual(ui.actions, []);
    assert.equal(ui.input.value, "draft");
    assertCleared(ui);
  }
});

test("reordered rows require explicit selection of the new ref", async () => {
  const ui = await view();
  ui.next = screen(2, ["Beta", "Alpha"]);
  await ui.poll();
  assertCleared(ui);
  ui.list.children[0].click();
  ui.tap.click();
  assert.deepEqual(ui.actions, [{ action: "tap", ref: "e0", seq: 2 }]);
});

test("unchanged polls use the new sequence but older polls cannot roll it back", async () => {
  const ui = await view();
  ui.next = screen(3);
  await ui.poll();
  ui.next = screen(2, ["Beta", "Alpha"]);
  await ui.poll();
  ui.tap.click();
  assert.deepEqual(ui.actions, [{ action: "tap", ref: "e1", seq: 3 }]);
});

test("a rejected type keeps the draft and clears even a similar replacement", async () => {
  const ui = await view();
  ui.next = screen(2);
  await ui.poll();
  ui.reply = { code: "stale_ref", screen: screen(3) };
  ui.type.click();
  await tick();
  assert.deepEqual(ui.actions, [{ action: "type", text: "draft", submit: false, ref: "e1", seq: 2 }]);
  assertCleared(ui);
  assert.equal(ui.input.value, "draft");
  ui.type.click();
  assert.equal(ui.actions.length, 1);
  ui.targeted.checked = false;
  ui.reply = { ok: true };
  ui.type.click();
  await tick();
  assert.deepEqual(ui.actions[1], { action: "type", text: "draft", submit: false });
  assert.equal(ui.input.value, "");
});

test("a late poll cannot restore rows invalidated by a stale response", async () => {
  for (const replacement of [screen(3), undefined]) {
    const ui = await view();
    let resolveSnapshot;
    ui.next = new Promise(resolve => { resolveSnapshot = resolve; });
    const poll = ui.poll();
    await tick();
    ui.get("pause-btn").click();
    ui.reply = { code: "stale_ref", screen: replacement };
    ui.tap.click();
    await tick();
    resolveSnapshot(screen(2));
    await poll;
    assertCleared(ui);
    assert.match(ui.get("seq-text").textContent, replacement ? /^seq=3 / : /^seq=-$/);
    if (!replacement) {
      assert.equal(ui.list.children.length, 0);
      assert.equal(ui.get("overlay-layer").children.length, 0);
    }
  }
});

test("a missing screen requests one fresh poll without replaying the action", async () => {
  const ui = await view();
  ui.reply = { code: "stale_ref" };
  ui.next = screen(2);
  ui.tap.click();
  await tick();
  assertCleared(ui);
  assert.equal(ui.actions.length, 1);
  assert.equal(ui.reads, 2);
  assert.match(ui.get("seq-text").textContent, /^seq=2 /);
});

test("a successful type cannot erase a newer draft", async () => {
  const ui = await view();
  ui.type.click();
  assert.equal(ui.input.value, "draft");
  ui.input.value = "next";
  await tick();
  assert.equal(ui.input.value, "next");
});
