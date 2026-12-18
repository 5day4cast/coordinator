const assert = require("node:assert/strict");
const test = require("node:test");
const { loadBundle } = require("./bundle.cjs");

for (const retried of [false, true]) {
  test(`username registration uses the stored wallet (${retried ? "retry" : "new account"})`, async () => {
    let createdWalletFreed = false;
    let loadedBackup;
    const candidateBackup = "new candidate wallet";
    const persistedBackup = retried ? "previously stored wallet" : candidateBackup;
    const restoredWallet = { persisted: true };
    const nostrClient = { getPublicKey: async () => "npub" };
    const register = (url, body) => {
      assert.ok(url.endsWith("/users/username/register"));
      assert.equal(body.encrypted_bitcoin_private_key, candidateBackup);
      // The sign-up carries its proof of work (signup_pow.js).
      assert.equal(body.pow_challenge, "challenge");
      assert.equal(body.pow_nonce, "7");
      return { ok: true };
    };
    const window = {
      AuthorizedClient: class {
        async post(url, body) {
          if (url.endsWith("/users/username/register")) return register(url, body);
          assert.ok(url.endsWith("/users/login"));
          return {
            ok: true,
            status: 201,
            json: async () => ({
              encrypted_bitcoin_private_key: persistedBackup,
              network: "signet",
            }),
          };
        }
      },
    };
    const session = {
      nostrClient,
      dlcWallet: null,
      wasm: { DlcWallet: {
        create: () => ({
          encryptedBackup: async () => ({ encrypted_bitcoin_private_key: candidateBackup }),
          free: () => { createdWalletFreed = true; },
        }),
        load: async (signer, network, backup) => {
          assert.equal(signer, nostrClient);
          assert.equal(network, "signet");
          loadedBackup = backup;
          return restoredWallet;
        },
      } },
    };
    const { AuthManager } = loadBundle(["components/modals/modals.js"], {
      ...window,
      window,
      session,
      console,
      document: { querySelector: () => null, getElementById: () => null },
      fetch: async (url, options) => register(url, JSON.parse(options.body)),
      setTimeout: () => {},
      sendWithSignupPow: async (button, send) => send({ pow_challenge: "challenge", pow_nonce: "7" }),
    }, ["AuthManager"]);
    const manager = new AuthManager("https://coordinator.example", "signet");
    manager.pendingRegistration = { username: "alice", authKey: "credential", sealedNsec: "sealed" };

    await manager.handleUsernameRegisterStep2();

    assert.equal(loadedBackup, persistedBackup);
    assert.equal(session.dlcWallet, restoredWallet);
    assert.equal(createdWalletFreed, true);
    assert.equal(manager.pendingRegistration, null);
  });
}

test("password reset signs the replacement credentials with the recovered key", async () => {
  const endpoint = "https://coordinator.example/api/v1/users/username/reset-password";
  const newPassword = "Valid-password1";
  let signedBody;
  let sentBody;
  let credentialsFreed = false;
  const credentials = { authKey: "derived auth key", free: () => { credentialsFreed = true; } };
  const session = { dlcWallet: null, wasm: {}, nostrClient: {
      sealForLogin: (login) => {
        assert.equal(login, credentials);
        return "sealed nsec";
      },
      getAuthHeader: async (url, method, body) => {
        assert.equal(url, endpoint);
        assert.equal(method, "POST");
        signedBody = body;
        return "Nostr signed-payload";
      },
  } };
  session.wasm = {
    LoginCredentials: {
      derive: (username, password) => {
        assert.equal(username, "alice");
        assert.equal(password, newPassword);
        return credentials;
      },
    },
    NostrClientWrapper: class {},
  };
  const window = {
    closeModal: () => {},
    openModal: () => {},
  };
  const { AuthManager } = loadBundle(["shared/authorized_client.js", "components/modals/modals.js"], {
    ...window,
    window,
    session,
    // shared/wasm.js stretches the password in a worker; here, directly.
    deriveLoginCredentials: async (username, password) =>
      session.wasm.LoginCredentials.derive(username, password),
    console,
    document: {
      querySelector: () => null,
      getElementById: (id) => ["forgotNewPassword", "forgotNewPasswordConfirm"].includes(id)
        ? { value: newPassword } : null,
    },
    fetch: async (url, options) => {
      assert.equal(url, endpoint);
      assert.equal(options.headers.Authorization, "Nostr signed-payload");
      sentBody = options.body;
      return { ok: true };
    },
  }, ["AuthManager"]);
  const manager = new AuthManager("https://coordinator.example", "signet");
  manager.forgotUsername = "alice";
  manager.forgotChallenge = "challenge";
  manager.forgotSignedChallenge = "signed challenge";

  await manager.handleForgotStep3();

  assert.equal(signedBody, sentBody);
  assert.deepEqual(JSON.parse(sentBody), {
    username: "alice",
    challenge: "challenge",
    signed_event: "signed challenge",
    new_auth_key: "derived auth key",
    new_encrypted_nsec: "sealed nsec",
  });
  assert.equal(credentialsFreed, true);
  assert.equal(manager.forgotChallenge, null);
});

// The wallet is most of a second to download: a Log in or Sign up click loads
// it, but a dialog the page opens by itself (an account page opened signed
// out) loads it only once the visitor types in it.
test("the wallet loads when someone asks to log in, not when the page opens the dialog", () => {
  let loads = 0;
  const listeners = {};
  const modal = { addEventListener: (type, listener, options) => { listeners[type] = { listener, options }; } };
  let onClick;
  const document = {
    activeElement: null,
    querySelector: () => null,
    getElementById: (id) => (id === "loginModal" ? modal : null),
    addEventListener: (type, listener) => { if (type === "click") onClick = listener; },
  };
  const { openAuthModal, setupAuthModals } = loadBundle(["components/modals/modals.js"], {
    window: {}, session: {}, console, document, setTimeout: () => {},
    openModal: () => {},
    initWasm: async () => { loads += 1; },
  }, ["openAuthModal", "setupAuthModals"]);

  openAuthModal("loginModal");
  assert.equal(loads, 0, "opening the dialog alone loads nothing");
  assert.equal(listeners.input.options.once, true);
  listeners.input.listener();
  assert.equal(loads, 1, "typing in it does");

  setupAuthModals({});
  const opener = { dataset: { openModal: "loginModal" } };
  onClick({ target: { closest: () => opener }, preventDefault() {} });
  assert.equal(loads, 2, "a Log in click does");
});

test("cancelling forgot password or failing login frees and replaces session.nostrClient", async () => {
  let freed = 0;
  let constructed = 0;
  class FakeNostrClient {
    constructor() {
      constructed += 1;
      this.signerLoaded = false;
    }
    unlockWithLogin() {
      this.signerLoaded = true;
    }
    initialize() {
      this.signerLoaded = true;
    }
    free() {
      freed += 1;
      this.signerLoaded = false;
    }
    isSignerReady() {
      return this.signerLoaded;
    }
  }
  const initialClient = new FakeNostrClient();
  initialClient.initialize();
  const session = {
    dlcWallet: null,
    nostrClient: initialClient,
    wasm: {
      NostrClientWrapper: FakeNostrClient,
      DlcWallet: {
        load: async () => {
          throw new Error("corrupt backup");
        },
      },
    },
  };
  const { AuthManager, resetForgotPasswordModal } = loadBundle(
    ["shared/authorized_client.js", "components/modals/modals.js"],
    {
      window: {},
      session,
      console,
      document: {
        querySelector: () => null,
        getElementById: (id) =>
          id === "loginUsername"
            ? { value: "alice" }
            : id === "loginPassword"
              ? { value: "secret" }
              : null,
      },
      deriveLoginCredentials: async () => ({
        authKey: "k",
        free: () => {},
      }),
      fetch: async () => ({
        ok: true,
        status: 200,
        json: async () => ({
          encrypted_nsec: "enc",
          encrypted_bitcoin_private_key: "btc",
          network: "signet",
        }),
      }),
    },
    ["AuthManager", "resetForgotPasswordModal"],
  );

  const manager = new AuthManager("https://coordinator.example", "signet");
  manager.walletReady = async () => true;
  manager.forgotChallenge = "c";
  manager.forgotUsername = "alice";
  manager.forgotSignedChallenge = "sig";

  resetForgotPasswordModal();
  assert.equal(freed, 1, "abandoning forgot password must free loaded signer");
  assert.equal(session.nostrClient.isSignerReady(), false);
  assert.equal(manager.forgotChallenge, null);
  assert.equal(manager.forgotUsername, null);
  assert.equal(manager.forgotSignedChallenge, null);

  await manager.handleUsernameLogin();
  assert.equal(freed, 2, "failed login after unlockWithLogin must free loaded signer");
  assert.equal(session.nostrClient.isSignerReady(), false);
  assert.equal(manager.authorizedClient, null);
  assert.equal(constructed, 3);
});

test("resetLoginModal and handleUsernameLogin restore is-danger after a password reset success notice", async () => {
  const classes = new Set(["help", "is-success"]);
  const usernameError = {
    textContent: "Password reset successful. Please log in.",
    classList: {
      add: (c) => classes.add(c),
      remove: (c) => classes.delete(c),
      contains: (c) => classes.has(c),
    },
  };
  const { AuthManager, resetLoginModal } = loadBundle(
    ["components/modals/modals.js"],
    {
      window: {},
      session: { dlcWallet: null, nostrClient: null, wasm: null },
      console,
      document: {
        querySelector: (sel) => (sel === "#usernameLoginError" ? usernameError : null),
        getElementById: () => null,
      },
    },
    ["AuthManager", "resetLoginModal"],
  );

  resetLoginModal();
  assert.equal(usernameError.textContent, "");
  assert.equal(classes.has("is-success"), false);
  assert.equal(classes.has("is-danger"), true);

  classes.delete("is-danger");
  classes.add("is-success");
  const manager = new AuthManager("https://coordinator.example", "signet");
  manager.walletReady = async () => true;
  await manager.handleUsernameLogin();
  assert.equal(usernameError.textContent, "Please enter username and password");
  assert.equal(classes.has("is-success"), false);
  assert.equal(classes.has("is-danger"), true);
});
