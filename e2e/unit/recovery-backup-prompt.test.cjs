const assert = require("node:assert/strict");
const test = require("node:test");
const { loadBundle } = require("./bundle.cjs");

function fakeElement(hidden = false) {
  const classes = new Set(hidden ? ["is-hidden"] : []);
  return {
    textContent: "",
    disabled: false,
    dataset: {},
    classList: {
      add: (...ns) => ns.forEach((n) => classes.add(n)),
      remove: (...ns) => ns.forEach((n) => classes.delete(n)),
      contains: (n) => classes.has(n),
      toggle: (n, on) => (on ? classes.add(n) : classes.delete(n)),
    },
    replaceChildren() {},
  };
}

test("showEntrySuccess reveals recovery prompt and links Show my recovery key for password accounts", () => {
  const elements = {
    entryForm: fakeElement(),
    submitEntry: fakeElement(),
    errorMessage: fakeElement(false),
    successMessage: fakeElement(false),
    entryRecoveryPrompt: fakeElement(true),
    entryShowRecoveryKey: fakeElement(true),
    accountBadge: fakeElement(false),
  };
  elements.entryForm.dataset.competitionId = "comp-1";
  elements.successMessage.classList.add("hidden");
  elements.accountBadge.dataset.username = "alice";

  const bundle = loadBundle(
    ["fragments/entry_form/entry_form.js"],
    {
      document: {
        body: { dataset: { recoveryEnabled: "true" } },
        getElementById: (id) => elements[id] ?? null,
        querySelector: () => null,
        querySelectorAll: () => [],
        addEventListener() {},
      },
      window: {},
      navigator: {},
      console: { error() {}, warn() {} },
    },
    ["showEntrySuccess"],
  );

  bundle.showEntrySuccess("comp-1");
  assert.ok(!elements.successMessage.classList.contains("hidden"));
  assert.ok(!elements.entryRecoveryPrompt.classList.contains("is-hidden"));
  assert.ok(!elements.entryShowRecoveryKey.classList.contains("is-hidden"));
  assert.equal(elements.entryShowRecoveryKey.dataset.username, "alice");

  // Extension accounts (no username) do not show "Show my recovery key".
  delete elements.accountBadge.dataset.username;
  bundle.showEntrySuccess("comp-1");
  assert.ok(elements.entryShowRecoveryKey.classList.contains("is-hidden"));
  assert.equal(elements.entryShowRecoveryKey.dataset.username, undefined);
});

test("downloadRecoveryFile works off the Wallet page and clears the stale backup notice", async () => {
  const notice = fakeElement(false);
  const status = fakeElement(true);
  const downloaded = [];
  const bundle = loadBundle(
    ["pages/payouts/payouts.js"],
    {
      document: {
        body: {
          dataset: { apiBase: "https://5day4cast.example" },
          appendChild() {},
        },
        getElementById: (id) =>
          id === "recoveryBackupNotice" ? notice : id === "recoveryFileStatus" ? status : null,
        createElement: () => ({
          href: "",
          download: "",
          click() {
            downloaded.push(this.download);
          },
          remove() {},
        }),
        addEventListener() {},
      },
      window: {},
      URL: {
        createObjectURL: () => "blob:kit",
        revokeObjectURL() {},
      },
      AuthorizedClient: class {
        constructor(_signer, base) {
          this.base = base;
        }
        async get(url) {
          assert.equal(url, "https://5day4cast.example/api/v1/recovery/kit");
          return {
            headers: {
              get: () => 'attachment; filename="coordinator-recovery-npub1alice.json"',
            },
            blob: async () => "{}",
          };
        }
      },
      session: {
        nostrClient: { isSignerReady: () => true },
      },
      setTimeout() {},
      console: { error() {}, warn() {} },
    },
    ["downloadRecoveryFile"],
  );

  await bundle.downloadRecoveryFile();
  assert.deepEqual(downloaded, ["coordinator-recovery-npub1alice.json"]);
  assert.ok(notice.classList.contains("is-hidden"));
  assert.ok(!status.classList.contains("is-hidden"));
  assert.match(status.textContent, /coordinator-recovery-npub1alice\.json/);
});
