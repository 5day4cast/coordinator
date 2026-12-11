const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const PAYOUTS_JS = fs.readFileSync(
  path.join(__dirname, "../../crates/coordinator/src/templates/pages/payouts/payouts.js"),
  "utf8",
);

function makeElement(tag = "div") {
  const listeners = new Map();
  const children = [];
  const classSet = new Set();
  let text = "";
  const el = {
    tagName: tag.toUpperCase(),
    id: "",
    get textContent() {
      return text;
    },
    set textContent(v) {
      text = String(v);
      children.length = 0;
    },
    value: "",
    disabled: false,
    dataset: {},
    children,
    classList: {
      add(...names) {
        for (const n of names) classSet.add(n);
      },
      remove(...names) {
        for (const n of names) classSet.delete(n);
      },
      toggle(name, force) {
        if (force === undefined) {
          if (classSet.has(name)) classSet.delete(name);
          else classSet.add(name);
        } else if (force) {
          classSet.add(name);
        } else {
          classSet.delete(name);
        }
      },
      contains(name) {
        return classSet.has(name);
      },
    },
    set className(v) {
      classSet.clear();
      for (const n of String(v).split(/\s+/).filter(Boolean)) classSet.add(n);
    },
    get className() {
      return Array.from(classSet).join(" ");
    },
    appendChild(child) {
      children.push(child);
      return child;
    },
    addEventListener(type, fn) {
      listeners.set(type, fn);
    },
    querySelectorAll(selector) {
      if (selector === "li[data-relay-url]") {
        return children.filter((c) => c.tagName === "LI" && c.dataset.relayUrl);
      }
      return [];
    },
  };
  return el;
}

function makeHarness({ nip65Relays = [] } = {}) {
  const byId = new Map();
  const register = (id, tag = "div") => {
    const el = makeElement(tag);
    el.id = id;
    byId.set(id, el);
    return el;
  };
  const container = register("playerRecoveryRelays");
  container.dataset.maxRelays = "3";
  const list = register("playerRecoveryRelaysList", "ul");
  const input = register("playerRecoveryRelayInput", "input");
  const statusEl = register("playerRecoveryRelaysStatus", "p");
  statusEl.classList.add("is-hidden");
  const errorEl = register("playerRecoveryRelaysError", "p");

  const calls = [];
  let serverRelays = [];
  const fakeClient = {
    async get(url) {
      calls.push({ method: "GET", url });
      return { ok: true, json: async () => ({ max_relays: 3, relays: serverRelays }) };
    },
    async put(url, body) {
      calls.push({ method: "PUT", url, body });
      serverRelays = body.relays.map((u) => {
        const prev = serverRelays.find((r) => r.url === u);
        return prev || { url: u, created_at: 1_700_000_000, last_accepted_at: null, last_error: null };
      });
      return { ok: true, json: async () => ({ max_relays: 3, relays: serverRelays }) };
    },
    async post(url, body) {
      calls.push({ method: "POST", url, body });
      const row = serverRelays.find((r) => r.url === body.url);
      if (body.url.includes("good")) {
        row.last_accepted_at = 1_700_000_200;
        row.last_error = null;
        return {
          ok: true,
          json: async () => ({
            url: body.url,
            ok: true,
            last_accepted_at: 1_700_000_200,
            last_error: null,
          }),
        };
      }
      row.last_error = "restricted: paid relay";
      return {
        ok: true,
        json: async () => ({
          url: body.url,
          ok: false,
          last_accepted_at: row.last_accepted_at,
          last_error: "restricted: paid relay",
        }),
      };
    },
  };

  const sandbox = {
    console,
    Date,
    Number,
    Array,
    String,
    Object,
    Set,
    URL,
    setTimeout,
    clearTimeout,
    document: {
      body: { dataset: { apiBase: "https://5day4cast.example" } },
      getElementById: (id) => byId.get(id) || null,
      createElement: (tag) => makeElement(tag),
      createTextNode: (text) => ({ nodeType: 3, textContent: text }),
      addEventListener: () => {},
    },
    window: {},
    session: {
      nostrClient: {
        isSignerReady: () => true,
        getPublicKeyHex: () => "ab".repeat(32),
      },
    },
    AuthorizedClient: class {
      constructor() {
        return fakeClient;
      }
    },
    requestErrorMessage: async (err, fallback) => err?.message || fallback,
    readPlayerNip65Relays: async () => nip65Relays,
  };
  vm.createContext(sandbox);
  vm.runInContext(PAYOUTS_JS, sandbox);

  return { sandbox, list, input, statusEl, errorEl, calls };
}

test("add, test (accept & refuse), and remove player recovery relays", async () => {
  const h = makeHarness();

  // Rejects non-wss before calling the API.
  h.input.value = "ws://plain.example";
  await h.sandbox.addPlayerRecoveryRelay();
  assert.match(h.errorEl.textContent, /wss:\/\//i);
  assert.equal(h.calls.length, 0);

  // Add a good relay and a picky relay.
  h.input.value = "wss://good.example";
  await h.sandbox.addPlayerRecoveryRelay();
  assert.equal(h.list.children.length, 1);
  assert.equal(h.input.value, "");

  h.input.value = "wss://picky.example";
  await h.sandbox.addPlayerRecoveryRelay();
  assert.equal(h.list.children.length, 2);

  // Test good relay -> accepted.
  await h.sandbox.testPlayerRecoveryRelay("wss://good.example");
  assert.match(h.statusEl.textContent, /accepted and returned/i);
  assert.equal(h.errorEl.textContent, "");

  // Test picky relay -> refusal reason surfaced.
  await h.sandbox.testPlayerRecoveryRelay("wss://picky.example");
  assert.match(h.errorEl.textContent, /restricted: paid relay/);

  // Remove picky relay -> only good remains.
  await h.sandbox.removePlayerRecoveryRelay("wss://picky.example");
  assert.equal(h.list.children.length, 1);
  assert.equal(h.list.children[0].dataset.relayUrl, "wss://good.example");
});

test("Use my Nostr relays imports NIP-65 relays capped at 3", async () => {
  const h = makeHarness({
    nip65Relays: [
      "wss://r1.example",
      "wss://r2.example",
      "wss://r3.example",
      "wss://r4.example",
    ],
  });
  await h.sandbox.importNip65RecoveryRelays();
  assert.equal(h.list.children.length, 3);
  assert.deepEqual(
    h.list.children.map((li) => li.dataset.relayUrl),
    ["wss://r1.example", "wss://r2.example", "wss://r3.example"],
  );
  assert.match(h.statusEl.textContent, /Imported 3 relay/i);
});
