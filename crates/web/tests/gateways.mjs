// Run with node --test crates/web/tests/gateways.mjs. Only the browser APIs
// are simulated. Each load runs the bundled client with fresh in-memory state.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { setImmediate } from "node:timers/promises";
import vm from "node:vm";

const script = readFileSync(new URL("../static/gateways.js", import.meta.url), "utf8");
const home = "https://home.test";
const backup = "https://backup.test";

function browser() {
  const saved = new Map();
  const state = {
    now: 1000,
    fleet: { gateways: [backup], machines: [] },
    down: new Set(),
    calls: [],
    ready: 204,
  };
  function result(value) {
    const req = { result: value };
    queueMicrotask(() => req.onsuccess());
    return req;
  }
  const store = { get: () => result({ enrolled: true, publicKey: "test" }) };
  const db = { close() {}, transaction: () => ({ objectStore: () => store }) };
  const node = { append() {}, replaceChildren() {} };
  state.load = () => vm.runInNewContext(script + "\ngatewayClient", {
    URL, TextEncoder, AbortSignal, btoa,
    location: { origin: home },
    Date: { now: () => state.now },
    document: { getElementById: () => node, createElement: () => node },
    localStorage: {
      getItem: (key) => saved.get(key),
      setItem: (key, value) => saved.set(key, value),
    },
    indexedDB: { open: () => result(db) },
    crypto: { subtle: { digest: async () => [], sign: async () => [] } },
    async fetch(url) {
      const { origin, pathname } = new URL(url);
      state.calls.push(url);
      if (state.down.has(origin)) throw Error("offline");
      const status = pathname === "/api/ready" ? await state.ready : 200;
      return {
        ok: status < 400,
        status,
        json: async () => pathname === "/api/fleet" ? state.fleet : "nonce",
      };
    },
  });
  return state;
}

async function verifiedBrowser() {
  const state = browser();
  const client = state.load();
  await client.discover();
  await setImmediate(); // Let the background readiness check finish.
  assert.ok(state.calls.includes(backup + "/api/ready"));
  state.calls.length = 0;
  return { state, client };
}

for (const offlineGateways of [[backup], undefined, null]) {
  test("resume through a missing standby after reload, offline list " +
    JSON.stringify(offlineGateways), async () => {
    const { state, client } = await verifiedBrowser();
    state.down.add(backup);
    state.fleet = { gateways: [], offlineGateways, machines: [] };
    state.now += 61000;
    await client.discover();
    await setImmediate();
    state.down.clear();
    state.down.add(home);
    const reloaded = state.load();
    const result = await reloaded.discover();
    assert.equal(result.changed, true);
    assert.equal(reloaded.origin, backup);
  });
}

test("a late readiness result cannot restore a removed member", async () => {
  const state = browser();
  const client = state.load();
  let finish;
  state.ready = new Promise((resolve) => { finish = resolve; });
  await client.discover();
  await setImmediate();
  assert.ok(state.calls.includes(backup + "/api/ready"));
  state.fleet = { gateways: [], offlineGateways: [] };
  await client.discover();
  finish(204);
  await setImmediate();
  state.down.add(home);
  state.calls.length = 0;
  await assert.rejects(state.load().discover());
  assert.deepEqual(state.calls, [home + "/api/challenge"]);
});

for (const reason of ["withdrawn", "expired", "denied", "unverified"]) {
  test("do not restore backup when " + reason, async () => {
    const { state, client } = await verifiedBrowser();
    state.now += 61000;
    if (reason === "unverified") {
      state.fleet.gateways = ["https://unknown.test"];
      state.fleet.offlineGateways = [];
      state.down.add("https://unknown.test");
    } else if (reason === "withdrawn") {
      state.fleet = { gateways: [], offlineGateways: [] };
    } else if (reason === "denied") state.ready = 401;
    await client.discover();
    await setImmediate();
    if (reason === "expired") state.now += 24 * 60 * 60 * 1000;
    state.down.add(home);
    state.calls.length = 0;
    await assert.rejects(state.load().discover());
    assert.deepEqual(state.calls, [home + "/api/challenge"]);
  });
}
