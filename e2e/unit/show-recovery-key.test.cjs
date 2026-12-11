const assert = require("node:assert/strict");
const test = require("node:test");
const { loadBundle } = require("./bundle.cjs");

function fakeElement(value = "", hidden = false) {
  const listeners = new Map();
  const classes = new Set(hidden ? ["is-hidden"] : []);
  return {
    value,
    textContent: "",
    disabled: false,
    dataset: {},
    classList: {
      add: (n) => classes.add(n),
      remove: (n) => classes.delete(n),
      contains: (n) => classes.has(n),
      toggle: (n, on) => (on ? classes.add(n) : classes.delete(n)),
    },
    addEventListener(type, fn) {
      listeners.set(type, fn);
    },
    async dispatch(type, event = {}) {
      const fn = listeners.get(type);
      if (fn) return await fn(event);
    },
  };
}

function setupShowRecoveryKey({
  status = 200,
  sealed = "sealed-alice-nsec",
  nsec = "nsec1unsealedkey",
  npub = "npub1alice000000000000000000000000000000000000000000000000000",
  responseNpub = npub,
} = {}) {
  const elements = {
    showRecoveryKeyModal: fakeElement(),
    showRecoveryKeyStep1: fakeElement("", false),
    showRecoveryKeyStep2: fakeElement("", true),
    showRecoveryKeyUsernameNote: fakeElement(),
    showRecoveryKeyPassword: fakeElement(),
    showRecoveryKeySubmit: fakeElement(),
    showRecoveryKeyError: fakeElement(),
    cancelShowRecoveryKey: fakeElement(),
    doneShowRecoveryKey: fakeElement(),
    revealNsecDisplay: fakeElement(),
    revealManagerUsername: fakeElement(),
    revealManagerPassword: fakeElement(),
    revealPasswordManagerForm: fakeElement(),
    revealDownloadButton: fakeElement(),
    copyRevealNsec: fakeElement(),
    revealSaveStatus: fakeElement(),
  };

  const requests = [];
  let openedModal = null;
  let freedTempClients = 0;

  class FakeNostrClientWrapper {
    constructor() {
      this._nsec = "";
    }
    unlockWithLogin(creds, encrypted) {
      if (encrypted !== sealed || creds.vaultKey !== "vault:SecretPass123!") {
        throw new Error("wrong password");
      }
      this._nsec = nsec;
    }
    async getPublicKey() {
      return responseNpub;
    }
    recoveryKey() {
      return this._nsec;
    }
    free() {
      freedTempClients += 1;
    }
  }

  const win = {};
  const bundle = loadBundle(
    ["shared/satchel.js", "components/modals/modals.js"],
    {
      document: {
        body: { dataset: {}, appendChild() {} },
        getElementById: (id) => elements[id] ?? null,
        querySelector: (sel) => elements[sel.slice(1)] ?? null,
        querySelectorAll: () => [],
      },
      window: win,
      navigator: { clipboard: { writeText: async () => {} } },
      openModal: (modal) => { openedModal = modal; },
      closeModal: (modal) => {
        if (modal) modal.dispatch("fw:modal-closed");
      },
      deriveLoginCredentials: async (username, password) => ({
        authKey: `derived-auth:${username}:${password === "SecretPass123!" ? "ok" : "bad"}`,
        vaultKey: `vault:${password}`,
        free() {},
      }),
      fetch: async (url, options) => {
        requests.push({ url, method: options.method, body: options.body });
        if (status !== 200) {
          return { ok: false, status, json: async () => ({}) };
        }
        return {
          ok: true,
          status: 200,
          json: async () => ({ encrypted_nsec: sealed, nostr_pubkey: responseNpub }),
        };
      },
      session: {
        nostrClient: {
          isSignerReady: () => true,
          getPublicKey: async () => npub,
          getPublicKeyHex: async () => "aa".repeat(32),
        },
        wasm: { NostrClientWrapper: FakeNostrClientWrapper },
      },
      console: { error() {}, warn() {} },
      setTimeout() {},
    },
    ["AuthManager", "resetShowRecoveryKeyModal"],
  );

  const manager = new bundle.AuthManager("https://game.example.org", "signet");
  win.authManager = manager;
  manager.walletReady = async () => true;
  manager.attachEventListeners();
  return { manager, elements, requests, getOpened: () => openedModal, getFreed: () => freedTempClients };
}

test("wrong password shows an error and reveals nothing", async () => {
  const { manager, elements, requests } = setupShowRecoveryKey({ status: 401 });
  manager.openShowRecoveryKeyModal("alice");
  elements.showRecoveryKeyPassword.value = "WrongPassword99!";

  await manager.handleShowRecoveryKey();

  assert.equal(requests.length, 1);
  assert.equal(requests[0].url, "https://game.example.org/api/v1/users/username/login");
  assert.ok(!requests[0].body.includes("WrongPassword99!"));
  assert.match(elements.showRecoveryKeyError.textContent, /Invalid password/);
  assert.equal(elements.revealNsecDisplay.value, "");
  assert.ok(elements.showRecoveryKeyStep2.classList.contains("is-hidden"));
  assert.ok(!elements.showRecoveryKeyStep1.classList.contains("is-hidden"));
});

test("rate-limited attempts surface the rate limit error", async () => {
  const { manager, elements } = setupShowRecoveryKey({ status: 429 });
  manager.openShowRecoveryKeyModal("alice");
  elements.showRecoveryKeyPassword.value = "WrongPassword99!";

  await manager.handleShowRecoveryKey();

  assert.match(elements.showRecoveryKeyError.textContent, /Too many attempts/i);
  assert.equal(elements.revealNsecDisplay.value, "");
  assert.ok(elements.showRecoveryKeyStep2.classList.contains("is-hidden"));
});

test("right password unseals nsec in WASM, populates save controls, and clears on close", async () => {
  const { manager, elements, requests, getFreed } = setupShowRecoveryKey();
  manager.openShowRecoveryKeyModal("alice");
  elements.showRecoveryKeyPassword.value = "SecretPass123!";

  await manager.handleShowRecoveryKey();

  assert.equal(requests.length, 1);
  assert.ok(!requests[0].body.includes("SecretPass123!"));
  assert.ok(!requests[0].body.includes("nsec1unsealedkey"));
  assert.equal(getFreed(), 1);
  assert.equal(elements.showRecoveryKeyPassword.value, "");
  assert.equal(elements.revealNsecDisplay.value, "nsec1unsealedkey");
  assert.equal(elements.revealManagerUsername.value, "alice recovery key");
  assert.equal(elements.revealManagerPassword.value, "nsec1unsealedkey");
  assert.ok(elements.showRecoveryKeyStep1.classList.contains("is-hidden"));
  assert.ok(!elements.showRecoveryKeyStep2.classList.contains("is-hidden"));

  // Clicking Done closes the dialog and clears every sensitive field back to step 1.
  await elements.doneShowRecoveryKey.dispatch("click");
  assert.equal(elements.revealNsecDisplay.value, "");
  assert.equal(elements.revealManagerUsername.value, "");
  assert.equal(elements.revealManagerPassword.value, "");
  assert.equal(elements.showRecoveryKeyPassword.value, "");
  assert.ok(!elements.showRecoveryKeyStep1.classList.contains("is-hidden"));
  assert.ok(elements.showRecoveryKeyStep2.classList.contains("is-hidden"));
});

test("mismatched account npub refuses to reveal the key", async () => {
  const { manager, elements } = setupShowRecoveryKey({
    npub: "npub1alice000000000000000000000000000000000000000000000000000",
    responseNpub: "npub1bob00000000000000000000000000000000000000000000000000000",
  });
  manager.openShowRecoveryKeyModal("alice");
  elements.showRecoveryKeyPassword.value = "SecretPass123!";

  await manager.handleShowRecoveryKey();

  assert.match(elements.showRecoveryKeyError.textContent, /Signed-in account changed/);
  assert.equal(elements.revealNsecDisplay.value, "");
  assert.ok(elements.showRecoveryKeyStep2.classList.contains("is-hidden"));
});
