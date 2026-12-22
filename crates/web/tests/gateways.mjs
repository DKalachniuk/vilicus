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
    URL, TextEncoder, AbortSignal, AbortController, setTimeout, clearTimeout, btoa,
    location: { origin: home },
    Date: { now: () => state.now },
    document: { getElementById: () => node, createElement: () => node },
    localStorage: {
      getItem: (key) => saved.get(key),
      setItem: (key, value) => saved.set(key, value),
    },
    indexedDB: {
      open() {
        if (state.noStorage) throw Error("unavailable");
        return result(db);
      },
    },
    WebSocket: class { constructor(url) { this.url = url; } },
    crypto: { subtle: { digest: async () => [], sign: async () => [] } },
    async fetch(url, { signal, body }) {
      const { origin, pathname } = new URL(url, home);
      if (body) state.body = JSON.parse(body);
      state.calls.push(url);
      if (state.down.has(origin)) throw Error("offline");
      const status = await state.respond?.(origin, pathname, signal) ??
        (pathname === "/api/ready" ? await state.ready : 200);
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

function stall(signal) {
  return new Promise((_, reject) => {
    signal.throwIfAborted();
    signal.addEventListener("abort", () => reject(signal.reason), { once: true });
  });
}

test("a slow challenge and session list can both finish", async () => {
  const state = browser();
  state.fleet.gateways = [];
  state.respond = async (_, path, signal) => {
    await new Promise((resolve) => setTimeout(resolve, 1900));
    signal.throwIfAborted();
  };
  await state.load().discover();
  assert.deepEqual(state.calls, [home + "/api/challenge", home + "/api/fleet"]);
});

test("slow pairing and terminal proofs finish without replaying requests", async () => {
  const state = browser();
  const device = state.load();
  state.respond = async (_, path, signal) => {
    await new Promise((resolve) => setTimeout(resolve, 4200));
    signal.throwIfAborted();
    return path === "/api/challenge" ? 200 : 401;
  };
  // Return a denial so the browser has no enrollment to persist.
  const pairing = device.enroll("test");
  const terminal = device.connect("test");
  const cookies = browser();
  cookies.noStorage = true;
  cookies.respond = state.respond;
  const [reply, socket, fallback] = await Promise.all([
    pairing, terminal, cookies.load().enroll("test"),
  ]);
  assert.equal(reply.status, 401);
  assert.equal(fallback.status, 401);
  assert.equal(socket.url, "wss://home.test/api/session/test");
  assert.deepEqual(state.calls.sort(), ["/api/enroll", home + "/api/challenge"]);
  assert.deepEqual(cookies.calls, ["/api/login"]);
  assert.deepEqual(state.body, { code: "test", key: "test" });
  assert.deepEqual(cookies.body, { code: "test" });
});

test("do not contact a backup when the active gateway is fast", async () => {
  const { state, client } = await verifiedBrowser();
  await client.discover();
  assert.deepEqual(state.calls, [home + "/api/challenge", home + "/api/fleet"]);
});

test("a slow gateway gets a head start, then the backup wins and cancels it", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const { state, client } = await verifiedBrowser();
  let primary;
  state.respond = (origin, path, signal) => {
    if (origin === home && path === "/api/fleet") {
      primary = signal;
      return stall(signal);
    }
  };
  const pending = client.discover();
  await setImmediate();
  t.mock.timers.tick(1999);
  await setImmediate();
  assert.deepEqual(state.calls, [home + "/api/challenge", home + "/api/fleet"]);
  t.mock.timers.tick(1);
  await pending;
  assert.equal(client.origin, backup);
  assert.equal(primary.aborted, true);
});

test("a failed backup cannot cut short a slow primary", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const { state, client } = await verifiedBrowser();
  state.down.add(backup);
  let finish;
  state.respond = () => new Promise((resolve) => { finish = resolve; });
  const pending = client.discover();
  await setImmediate();
  t.mock.timers.tick(5000);
  await setImmediate();
  assert.ok(state.calls.includes(backup + "/api/challenge"));
  state.respond = undefined;
  finish(200);
  await pending;
  assert.equal(client.origin, home);
});

test("all reads share one deadline and the next refresh can recover", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const { state, client } = await verifiedBrowser();
  state.respond = (_, __, signal) => stall(signal);
  const pending = client.discover();
  await setImmediate();
  t.mock.timers.tick(2000);
  await setImmediate();
  t.mock.timers.tick(10000);
  await assert.rejects(pending, { name: "AbortError" });
  state.respond = undefined;
  await client.discover();
  assert.equal(client.origin, home);
});

test("immediate errors skip the delay and preserve a home pairing denial", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const { state, client } = await verifiedBrowser();
  state.respond = (_, path) => path === "/api/fleet" ? 401 : 200;
  await assert.rejects(client.discover(), { origin: home, status: 401 });
  assert.ok(state.calls.includes(backup + "/api/fleet"));
});
