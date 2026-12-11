const assert = require("node:assert/strict");
const test = require("node:test");
const crypto = require("node:crypto");
const { loadBundle } = require("./bundle.cjs");

function fakeElement(value = "", hidden = false, checked = false) {
  const listeners = new Map();
  const classes = new Set(hidden ? ["is-hidden"] : []);
  return {
    value,
    checked,
    textContent: "",
    disabled: false,
    dataset: {},
    classList: {
      add: (...ns) => ns.forEach((n) => classes.add(n)),
      remove: (...ns) => ns.forEach((n) => classes.delete(n)),
      contains: (n) => classes.has(n),
      toggle: (n, on) => (on ? classes.add(n) : classes.delete(n)),
    },
    addEventListener(type, fn) {
      listeners.set(type, fn);
    },
    async dispatch(type, event = {}) {
      const fn = listeners.get(type);
      if (fn) return await fn({ target: this, preventDefault() {}, ...event });
    },
  };
}

function setupDriveBackup({
  configured = true,
  existingFileId = null,
  driveToken = "ya29.stub-google-drive-token-secret",
} = {}) {
  const elements = {
    usernameNsecDisplay: fakeElement("nsec1testrecoverykey000000000000000000000000000000000000000000"),
    usernameManagerUsername: fakeElement(),
    usernameManagerPassword: fakeElement(),
    usernamePasswordManagerForm: fakeElement(),
    usernameDownloadButton: fakeElement(),
    copyUsernameNsec: fakeElement(),
    usernameSaveStatus: fakeElement(),
    usernameNsecSavedCheckbox: fakeElement("", false, false),
    usernameRegisterStep2Button: fakeElement("", false, false),
    usernameDriveBackupOption: fakeElement("", true),
    usernameDriveBackupToggle: fakeElement("", false, true),
    usernameDriveBackupFields: fakeElement("", false),
    usernameDrivePassphrase: fakeElement(""),
    usernameDrivePassphraseConfirm: fakeElement(""),
    usernameDrivePassphraseHelp: fakeElement(""),
    usernameDriveBackupButton: fakeElement(""),
    usernameDriveBackupError: fakeElement(""),
    usernameDriveBackupSkippedNote: fakeElement("", true),
    drivePassphraseReminderModal: fakeElement("", true),
    driveReminderPassphrase: fakeElement(""),
    driveReminderCheckButton: fakeElement(""),
    driveReminderForgotButton: fakeElement(""),
    driveReminderCloseButton: fakeElement(""),
    driveReminderError: fakeElement(""),
    driveReminderStatus: fakeElement(""),
    drivePasswordChangeNotice: fakeElement("", true),
    loginModal: fakeElement("", true),
    forgotPasswordModal: fakeElement("", true),
    forgotNewPassword: fakeElement("NewStrongPass!99"),
    forgotNewPasswordConfirm: fakeElement("NewStrongPass!99"),
    forgotStep3Error: fakeElement(""),
    usernameLoginError: fakeElement(""),
  };
  elements.usernameRegisterStep2Button.disabled = true;

  const storage = new Map();
  const winListeners = new Map();
  const fetchCalls = [];
  const openedPopups = [];
  let openedModal = null;
  let closedModal = null;

  const win = {
    location: { origin: "https://5day4cast.example", pathname: "/", hash: "", search: "" },
    localStorage: {
      getItem: (k) => (storage.has(k) ? storage.get(k) : null),
      setItem: (k, v) => storage.set(k, String(v)),
      removeItem: (k) => storage.delete(k),
    },
    addEventListener(type, fn) {
      winListeners.set(type, fn);
    },
    removeEventListener(type) {
      winListeners.delete(type);
    },
    open(url) {
      openedPopups.push(url);
      const parsed = new URL(url);
      const state = parsed.searchParams.get("state");
      const popup = { closed: false, close() { this.closed = true; } };
      queueMicrotask(() => {
        const handler = winListeners.get("message");
        if (handler) {
          handler({
            origin: "https://5day4cast.example",
            data: { type: "fdc-drive-oauth", state, access_token: driveToken, error: "" },
          });
        }
      });
      return popup;
    },
  };

  const wasmMock = {
    checkBackupPassphrase(passphrase, username) {
      if (passphrase.trim().length < 12) return "Backup passphrase must be at least 12 characters long.";
      if (/^password/i.test(passphrase.trim())) return "This backup passphrase is too common; choose a unique multi-word passphrase.";
      if (username && passphrase.toLowerCase().includes(username.toLowerCase())) {
        return "Backup passphrase should not contain your username or site name.";
      }
      return null;
    },
    sealDriveBackupWithKey(nsec, stretched, salt, nonce, logN, r, p) {
      const hash = crypto
        .createHash("sha256")
        .update(Buffer.from(stretched))
        .update(Buffer.from(nonce))
        .update(nsec)
        .digest("base64");
      return JSON.stringify({
        v: 1,
        kdf: "scrypt",
        log_n: logN,
        r,
        p,
        salt: Buffer.from(salt).toString("base64"),
        cipher: "xchacha20poly1305",
        nonce: Buffer.from(nonce).toString("base64"),
        ciphertext: hash,
        npub: "npub1alice000000000000000000000000000000000000000000000000000",
        note: "Encrypted 5day4cast recovery key (nsec). Open with your backup passphrase at https://5day4cast.com/recover or with 5day4cast-recovery.html.",
      });
    },
    makePassphraseVerifierWithKey(stretched, salt, logN, r, p) {
      return JSON.stringify({
        v: 1,
        log_n: logN,
        r,
        p,
        salt: Buffer.from(salt).toString("base64"),
        hash: crypto.createHash("sha256").update(Buffer.from(stretched)).digest("hex"),
      });
    },
    verifyPassphraseVerifierWithKey(stretched, verifierJson) {
      const v = JSON.parse(verifierJson);
      const actual = crypto.createHash("sha256").update(Buffer.from(stretched)).digest("hex");
      return actual === v.hash;
    },
    NostrClientWrapper: class {
      sealForLogin() { return "sealed-login"; }
    },
  };

  const bundle = loadBundle(
    ["shared/satchel.js", "shared/drive_backup.js", "components/modals/modals.js"],
    {
      document: {
        body: {
          dataset: configured
            ? {
                googleDriveClientId: "stub-client-id.apps.googleusercontent.com",
                googleDriveOauthUrl: "https://oauth.stub.example/auth",
                googleDriveApiUrl: "https://drive.stub.example",
              }
            : {},
          appendChild() {},
        },
        getElementById: (id) => elements[id] ?? null,
        querySelector: (sel) => elements[sel.slice(1)] ?? null,
        querySelectorAll: () => [],
      },
      window: win,
      crypto: {
        getRandomValues: (arr) => crypto.randomFillSync(arr),
      },
      navigator: { clipboard: { writeText: async () => {} } },
      openModal: (m) => { openedModal = m; },
      closeModal: (m) => { closedModal = m; },
      initWasm: async () => {},
      stretchDrivePassphrase: async (passphrase, salt) => {
        return new Uint8Array(
          crypto.createHash("sha256").update(passphrase).update(Buffer.from(salt)).digest(),
        );
      },
      deriveLoginCredentials: async () => ({ authKey: "auth", vaultKey: "vault", free() {} }),
      AuthorizedClient: class {
        async post(url, body) {
          fetchCalls.push({ url, method: "POST", body: JSON.stringify(body), headers: {} });
          return { ok: true, status: 200, json: async () => ({}) };
        }
      },
      fetch: async (url, options = {}) => {
        fetchCalls.push({
          url,
          method: options.method || "GET",
          headers: options.headers || {},
          body: options.body || "",
        });
        if (url.includes("/drive/v3/files?")) {
          return {
            ok: true,
            status: 200,
            json: async () => ({
              files: existingFileId ? [{ id: existingFileId, name: "5day4cast recovery key (encrypted).json" }] : [],
            }),
          };
        }
        if (url.includes("/upload/drive/v3/files")) {
          return { ok: true, status: 200, json: async () => ({ id: existingFileId || "drive-file-1" }) };
        }
        throw new Error(`Unexpected fetch: ${url}`);
      },
      session: {
        wasm: wasmMock,
        nostrClient: {
          isSignerReady: () => true,
          getPublicKey: async () => "npub1alice000000000000000000000000000000000000000000000000000",
          sealForLogin: () => "sealed-login",
        },
      },
      console: { error() {}, warn() {} },
      setTimeout,
      clearTimeout,
      setInterval,
      clearInterval,
      URL,
      URLSearchParams,
      atob: (s) => Buffer.from(s, "base64").toString("binary"),
    },
    [
      "AuthManager",
      "populateRecoveryKeyControls",
      "isDriveBackupReminderDue",
      "saveDriveBackupReminder",
      "getDriveBackupReminder",
      "DRIVE_REMINDER_INTERVAL_MS",
    ],
  );

  const manager = new bundle.AuthManager("https://coordinator.example", "signet");
  manager.pendingRegistration = { username: "alice" };
  manager.attachEventListeners();
  return {
    bundle,
    manager,
    elements,
    fetchCalls,
    openedPopups,
    storage,
    getOpenedModal: () => openedModal,
    getClosedModal: () => closedModal,
  };
}

test("weak backup passphrase is refused before OAuth or Drive API", async () => {
  const { bundle, elements, fetchCalls, openedPopups } = setupDriveBackup();
  bundle.populateRecoveryKeyControls("username", "usernameNsecDisplay", "alice", elements.usernameNsecDisplay.value);

  assert.ok(!elements.usernameDriveBackupOption.classList.contains("is-hidden"));
  assert.equal(elements.usernameDriveBackupToggle.checked, true);

  elements.usernameDrivePassphrase.value = "password12345!";
  elements.usernameDrivePassphraseConfirm.value = "password12345!";
  await elements.usernameDriveBackupButton.dispatch("click");

  assert.match(elements.usernameDriveBackupError.textContent, /too common/i);
  assert.equal(openedPopups.length, 0);
  assert.equal(fetchCalls.length, 0);
  assert.equal(elements.usernameRegisterStep2Button.disabled, true);
});

test("unticking Google Drive backup hides fields and never skips saving", async () => {
  const { bundle, manager, elements } = setupDriveBackup();
  bundle.populateRecoveryKeyControls("username", "usernameNsecDisplay", "alice", elements.usernameNsecDisplay.value);

  elements.usernameDriveBackupToggle.checked = false;
  await elements.usernameDriveBackupToggle.dispatch("change");

  assert.ok(elements.usernameDriveBackupFields.classList.contains("is-hidden"));
  assert.ok(!elements.usernameDriveBackupSkippedNote.classList.contains("is-hidden"));

  // Checking confirmation without saving via another option keeps Complete Registration disabled.
  elements.usernameNsecSavedCheckbox.checked = true;
  await elements.usernameNsecSavedCheckbox.dispatch("change");
  assert.equal(manager.recoveryKeySavedAction, false);
  assert.equal(elements.usernameRegisterStep2Button.disabled, true);
});

test("Google Drive backup seals with random salt, uploads visible file, never leaks to coordinator, and enables completion", async () => {
  const { bundle, manager, elements, fetchCalls, openedPopups } = setupDriveBackup();
  const nsec = elements.usernameNsecDisplay.value;
  bundle.populateRecoveryKeyControls("username", "usernameNsecDisplay", "alice", nsec);

  const pass = "amber-harbor-compass-842";
  elements.usernameDrivePassphrase.value = pass;
  elements.usernameDrivePassphraseConfirm.value = pass;
  await elements.usernameDriveBackupButton.dispatch("click");

  assert.equal(elements.usernameDriveBackupError.textContent, "");
  assert.equal(openedPopups.length, 1);
  const oauthUrl = new URL(openedPopups[0]);
  assert.equal(oauthUrl.searchParams.get("scope"), "https://www.googleapis.com/auth/drive.file");
  assert.equal(oauthUrl.searchParams.get("response_type"), "token");
  assert.equal(oauthUrl.searchParams.get("include_granted_scopes"), "false");

  // Two Drive API calls (list + multipart POST), zero coordinator calls.
  assert.equal(fetchCalls.length, 2);
  assert.ok(fetchCalls.every((c) => c.url.startsWith("https://drive.stub.example/")));
  const upload1 = fetchCalls[1];
  assert.equal(upload1.method, "POST");
  assert.ok(upload1.body.includes("5day4cast recovery key (encrypted).json"));
  assert.ok(!upload1.body.includes("appDataFolder"));
  assert.ok(!upload1.body.includes(nsec));
  assert.ok(!upload1.body.includes(pass));
  assert.ok(!upload1.body.includes('"username"'));

  // Inputs cleared and save action recorded.
  assert.equal(elements.usernameDrivePassphrase.value, "");
  assert.equal(elements.usernameDrivePassphraseConfirm.value, "");
  assert.equal(manager.recoveryKeySavedAction, true);

  elements.usernameNsecSavedCheckbox.checked = true;
  await elements.usernameNsecSavedCheckbox.dispatch("change");
  assert.equal(elements.usernameRegisterStep2Button.disabled, false);

  // Second backup of the same key under the same passphrase produces different salt, nonce, and ciphertext.
  elements.usernameDrivePassphrase.value = pass;
  elements.usernameDrivePassphraseConfirm.value = pass;
  await elements.usernameDriveBackupButton.dispatch("click");
  const upload2 = fetchCalls[3];
  assert.notEqual(upload1.body, upload2.body);
});

test("periodic reminder checks passphrase locally with zero network requests and password reset shows Drive notice", async () => {
  const { bundle, manager, elements, fetchCalls, getOpenedModal } = setupDriveBackup();
  const nsec = elements.usernameNsecDisplay.value;
  bundle.populateRecoveryKeyControls("username", "usernameNsecDisplay", "alice", nsec);

  const pass = "amber-harbor-compass-842";
  elements.usernameDrivePassphrase.value = pass;
  elements.usernameDrivePassphraseConfirm.value = pass;
  await elements.usernameDriveBackupButton.dispatch("click");
  const callsBeforeReminder = fetchCalls.length;

  const npub = "npub1alice000000000000000000000000000000000000000000000000000";
  const saved = bundle.getDriveBackupReminder(npub);
  assert.ok(saved && saved.verifier);
  assert.equal(bundle.isDriveBackupReminderDue(npub, Date.now()), false);

  // Backdate lastCheckedAt past 90 days.
  bundle.saveDriveBackupReminder(npub, saved.verifier, Date.now() - bundle.DRIVE_REMINDER_INTERVAL_MS - 1000);
  assert.equal(bundle.isDriveBackupReminderDue(npub, Date.now()), true);

  manager.maybeShowDriveBackupReminder(npub);
  assert.equal(getOpenedModal(), elements.drivePassphraseReminderModal);

  // Wrong passphrase rejected locally.
  elements.driveReminderPassphrase.value = "wrong-passphrase-1234";
  await elements.driveReminderCheckButton.dispatch("click");
  assert.match(elements.driveReminderError.textContent, /does not match/i);
  assert.equal(fetchCalls.length, callsBeforeReminder, "reminder check must make zero network requests");

  // Correct passphrase confirmed locally and resets reminder timer.
  elements.driveReminderPassphrase.value = pass;
  await elements.driveReminderCheckButton.dispatch("click");
  assert.match(elements.driveReminderStatus.textContent, /confirmed/i);
  assert.equal(fetchCalls.length, callsBeforeReminder, "reminder check must make zero network requests");
  assert.equal(bundle.isDriveBackupReminderDue(npub, Date.now()), false);

  // Password reset reveals Drive backup notice.
  manager.forgotChallenge = "chal";
  manager.forgotUsername = "alice";
  manager.forgotSignedChallenge = {};
  await manager.handleForgotStep3();
  assert.ok(!elements.drivePasswordChangeNotice.classList.contains("is-hidden"));
  // Verify coordinator reset-password request carries no Drive token, passphrase, or nsec.
  const coordCalls = fetchCalls.filter((c) => c.url.startsWith("https://coordinator.example"));
  assert.equal(coordCalls.length, 1);
  assert.ok(!coordCalls[0].body.includes("ya29.stub-google-drive-token-secret"));
  assert.ok(!coordCalls[0].body.includes(pass));
  assert.ok(!coordCalls[0].body.includes(nsec));
});
