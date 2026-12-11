const assert = require("node:assert/strict");
const test = require("node:test");
const { loadBundle } = require("./bundle.cjs");

function fakeElement(value = "") {
  const listeners = new Map();
  const classes = new Set();
  return {
    value,
    textContent: "",
    checked: false,
    disabled: true,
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

function loadModals({ withPasswordCredential = true } = {}) {
  const elements = Object.fromEntries(
    [
      "usernameNsecDisplay",
      "usernameManagerUsername",
      "usernameManagerPassword",
      "usernamePasswordManagerForm",
      "usernameDownloadButton",
      "copyUsernameNsec",
      "usernameNsecSavedCheckbox",
      "usernameRegisterStep2Button",
      "usernameSaveStatus",
      "usernameRegisterStep1",
      "usernameRegisterStep2",
      "usernameRegisterStep3",
    ].map((id) => [id, fakeElement()]),
  );

  const storedCreds = [];
  const downloads = [];
  const clipboard = [];
  const createdLinks = [];

  class FakePasswordCredential {
    constructor(init) {
      Object.assign(this, init);
    }
  }

  const win = withPasswordCredential
    ? { PasswordCredential: FakePasswordCredential }
    : {};

  const bundle = loadBundle(
    ["shared/satchel.js", "components/modals/modals.js"],
    {
      document: {
        body: { dataset: {}, appendChild(el) { createdLinks.push(el); } },
        getElementById: (id) => elements[id] ?? null,
        querySelector: (sel) => elements[sel.slice(1)] ?? null,
        querySelectorAll: () => [],
        createElement: (tag) => {
          const el = {
            tag,
            href: "",
            download: "",
            click() {
              downloads.push({ href: el.href, download: el.download });
            },
            remove() {},
          };
          return el;
        },
      },
      window: win,
      navigator: {
        credentials: withPasswordCredential
          ? { store: async (cred) => { storedCreds.push(cred); } }
          : undefined,
        clipboard: {
          writeText: async (text) => { clipboard.push(text); },
        },
      },
      Blob: class {
        constructor(parts, opts) {
          this.parts = parts;
          this.opts = opts;
        }
      },
      URL: {
        createObjectURL: (blob) => `blob:test:${blob.parts.join("")}`,
        revokeObjectURL: () => {},
      },
      session: { nostrClient: null, wasm: null },
      console: { error() {}, warn() {} },
      setTimeout() {},
    },
    [
      "AuthManager",
      "recoveryKeyManagerLabel",
      "recoveryKeyFileName",
      "buildRecoveryKeyFileContents",
      "populateRecoveryKeyControls",
      "clearRecoveryKeyControls",
      "saveRecoveryKeyToPasswordManager",
      "downloadRecoveryKeyFile",
      "resetRegisterModal",
    ],
  );

  const manager = new bundle.AuthManager("https://game.example.org", "signet");
  win.authManager = manager;
  manager.attachEventListeners();
  return { ...bundle, manager, elements, storedCreds, downloads, clipboard };
}

test("recovery key download file has nsec on line 1 followed by two explanation lines", () => {
  const { recoveryKeyFileName, buildRecoveryKeyFileContents, recoveryKeyManagerLabel } = loadModals();
  assert.equal(recoveryKeyManagerLabel("alice"), "alice recovery key");
  assert.equal(recoveryKeyFileName("alice"), "5day4cast-recovery-key-alice.txt");
  assert.equal(recoveryKeyFileName("alice.smith/1"), "5day4cast-recovery-key-alice-smith-1.txt");

  const nsec = "nsec1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqsmhltgl";
  const content = buildRecoveryKeyFileContents(nsec);
  const lines = content.trimEnd().split("\n");
  assert.equal(lines.length, 3);
  assert.equal(lines[0], nsec);
  assert.match(lines[1], /5day4cast recovery key/i);
  assert.match(lines[2], /5day4cast\.com\/recover/);
});

test("Complete Registration requires both a save action and the confirmation checkbox", async () => {
  const { manager, elements, populateRecoveryKeyControls, storedCreds, downloads, clipboard } = loadModals();
  const nsec = "nsec1examplekeyvalue";
  manager.pendingRegistration = { username: "alice" };
  populateRecoveryKeyControls("username", "usernameNsecDisplay", "alice", nsec);
  manager.updateStep2CompleteButton();

  assert.equal(elements.usernameManagerUsername.value, "alice recovery key");
  assert.equal(elements.usernameManagerPassword.value, nsec);
  assert.equal(elements.usernameRegisterStep2Button.disabled, true);

  // Ticking checkbox alone leaves button disabled.
  elements.usernameNsecSavedCheckbox.checked = true;
  await elements.usernameNsecSavedCheckbox.dispatch("change");
  assert.equal(elements.usernameRegisterStep2Button.disabled, true);

  // Unticking and submitting password manager form alone leaves button disabled.
  elements.usernameNsecSavedCheckbox.checked = false;
  await elements.usernameNsecSavedCheckbox.dispatch("change");

  let prevented = false;
  await elements.usernamePasswordManagerForm.dispatch("submit", {
    preventDefault() { prevented = true; },
  });
  assert.equal(prevented, true);
  assert.equal(storedCreds.length, 1);
  assert.equal(storedCreds[0].id, "alice recovery key");
  assert.equal(storedCreds[0].password, nsec);
  assert.equal(elements.usernameRegisterStep2Button.disabled, true);

  // Checking the box after saving enables completion.
  elements.usernameNsecSavedCheckbox.checked = true;
  await elements.usernameNsecSavedCheckbox.dispatch("change");
  assert.equal(elements.usernameRegisterStep2Button.disabled, false);

  // Download and copy also count as save actions.
  manager.recoveryKeySavedAction = false;
  manager.updateStep2CompleteButton();
  assert.equal(elements.usernameRegisterStep2Button.disabled, true);

  await elements.usernameDownloadButton.dispatch("click");
  assert.equal(downloads.length, 1);
  assert.equal(downloads[0].download, "5day4cast-recovery-key-alice.txt");
  assert.equal(elements.usernameRegisterStep2Button.disabled, false);

  manager.recoveryKeySavedAction = false;
  manager.updateStep2CompleteButton();
  await elements.copyUsernameNsec.dispatch("click");
  assert.deepEqual(clipboard, [nsec]);
  assert.equal(elements.usernameRegisterStep2Button.disabled, false);
});

test("password manager save works without PasswordCredential (Firefox)", async () => {
  const { manager, elements, populateRecoveryKeyControls, storedCreds } = loadModals({
    withPasswordCredential: false,
  });
  const nsec = "nsec1firefoxkeyvalue";
  manager.pendingRegistration = { username: "bob" };
  populateRecoveryKeyControls("username", "usernameNsecDisplay", "bob", nsec);

  let prevented = false;
  await elements.usernamePasswordManagerForm.dispatch("submit", {
    preventDefault() { prevented = true; },
  });
  assert.equal(prevented, true);
  assert.equal(storedCreds.length, 0);
  assert.equal(manager.recoveryKeySavedAction, true);
  assert.match(elements.usernameSaveStatus.textContent, /bob recovery key/);
});
