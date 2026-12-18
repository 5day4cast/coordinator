function setButtonBusy(button, busy) {
  if (!button) return;
  button.disabled = Boolean(busy);
  button.classList?.toggle?.("is-loading", Boolean(busy));
}

function resetLoginModal() {
  const usernameError = document.querySelector("#usernameLoginError");
  if (usernameError) {
    usernameError.textContent = "";
    usernameError.classList?.remove?.("is-success");
    usernameError.classList?.add?.("is-danger");
  }

  const extensionError = document.querySelector("#extensionLoginError");
  if (extensionError) extensionError.textContent = "";

  document.getElementById("drivePasswordChangeNotice")?.classList.add("is-hidden");

  const usernameInput = document.getElementById("loginUsername");
  if (usernameInput) usernameInput.value = "";

  const passwordInput = document.getElementById("loginPassword");
  if (passwordInput) passwordInput.value = "";

  document
    .querySelector("#loginModal .tabs li[data-target='usernameLogin']")
    ?.click();
}

// The avatar checked in the picker whose radios are named `name`, or undefined for "None".
// Undefined drops the field from the JSON, which a rolled-back server that refuses unknown
// fields would otherwise reject.
function pickedAvatar(name) {
  return document.querySelector(`input[name="${name}"]:checked`)?.value || undefined;
}

// The header's name and avatar for the logged-in player, from the server's
// `account`. Null hides them: logged out, or the account could not be read.
function showAccount(account) {
  const badge = document.getElementById("accountBadge");
  badge?.classList.toggle("is-hidden", !account);
  if (badge?.dataset) {
    if (account?.username) {
      badge.dataset.username = account.username;
    } else {
      delete badge.dataset.username;
    }
  }
  const name = document.getElementById("accountName");
  if (name) name.textContent = account?.name ?? "";
  const picture = document.getElementById("accountAvatar");
  if (!picture) return;
  const avatar = account?.avatar;
  picture.classList.toggle("is-hidden", !avatar);
  // Set only when there is one: an empty src would request the page itself.
  const still = picture.querySelector("source");
  const image = picture.querySelector("img");
  if (avatar) {
    still.srcset = avatar.still;
    image.src = avatar.animated;
  } else {
    still.removeAttribute("srcset");
    image.removeAttribute("src");
  }
}

function recoveryKeyManagerLabel(username) {
  const clean = String(username || "").trim();
  return clean ? `${clean} recovery key` : "5day4cast recovery key";
}

function recoveryKeyFileName(username) {
  const clean = String(username || "")
    .trim()
    .replace(/[^a-zA-Z0-9_-]+/g, "-")
    .replace(/^-+|-+$/g, "");
  return `5day4cast-recovery-key-${clean || "account"}.txt`;
}

function buildRecoveryKeyFileContents(nsec) {
  return [
    nsec,
    "This is your 5day4cast recovery key. Anyone who has this file can take your funds.",
    "Recover your funds at https://5day4cast.com/recover or with 5day4cast-recovery.html.",
    "",
  ].join("\n");
}

function populateRecoveryKeyControls(prefix, displayId, username, nsec) {
  const display = document.getElementById(displayId);
  if (display) display.value = nsec || "";
  const mgrUser = document.getElementById(`${prefix}ManagerUsername`);
  if (mgrUser) mgrUser.value = nsec ? recoveryKeyManagerLabel(username) : "";
  const mgrPass = document.getElementById(`${prefix}ManagerPassword`);
  if (mgrPass) mgrPass.value = nsec || "";
  const status = document.getElementById(`${prefix}SaveStatus`);
  if (status) status.textContent = "";

  const driveOpt = document.getElementById(`${prefix}DriveBackupOption`);
  const driveToggle = document.getElementById(`${prefix}DriveBackupToggle`);
  const driveFields = document.getElementById(`${prefix}DriveBackupFields`);
  const driveSkip = document.getElementById(`${prefix}DriveBackupSkippedNote`);
  const drivePass = document.getElementById(`${prefix}DrivePassphrase`);
  const driveConfirm = document.getElementById(`${prefix}DrivePassphraseConfirm`);
  const driveHelp = document.getElementById(`${prefix}DrivePassphraseHelp`);
  const driveErr = document.getElementById(`${prefix}DriveBackupError`);
  if (drivePass) drivePass.value = "";
  if (driveConfirm) driveConfirm.value = "";
  if (driveHelp) driveHelp.textContent = "";
  if (driveErr) driveErr.textContent = "";
  const driveOn =
    Boolean(nsec) &&
    typeof isDriveBackupConfigured === "function" &&
    isDriveBackupConfigured();
  driveOpt?.classList.toggle("is-hidden", !driveOn);
  if (driveToggle) driveToggle.checked = true;
  driveFields?.classList.remove("is-hidden");
  driveSkip?.classList.add("is-hidden");
}

function clearRecoveryKeyControls(prefix, displayId) {
  populateRecoveryKeyControls(prefix, displayId, "", "");
}

async function saveRecoveryKeyToPasswordManager(usernameOrLabel, nsec, isLabel = false) {
  if (!nsec) return false;
  const label = isLabel ? usernameOrLabel : recoveryKeyManagerLabel(usernameOrLabel);
  if (
    typeof window !== "undefined" &&
    typeof window.PasswordCredential === "function" &&
    navigator.credentials &&
    typeof navigator.credentials.store === "function"
  ) {
    try {
      const cred = new window.PasswordCredential({
        id: label,
        password: nsec,
        name: label,
      });
      await navigator.credentials.store(cred);
      return true;
    } catch (_) {
      // Browser/extension may still capture the form submission.
    }
  }
  return false;
}

function downloadRecoveryKeyFile(username, nsec) {
  if (!nsec) return null;
  const filename = recoveryKeyFileName(username);
  const blob = new Blob([buildRecoveryKeyFileContents(nsec)], {
    type: "text/plain;charset=utf-8",
  });
  const url = URL.createObjectURL(blob);
  const link = document.createElement("a");
  link.href = url;
  link.download = filename;
  document.body.appendChild(link);
  link.click();
  link.remove();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
  return filename;
}

function attachRecoveryKeySaveControls(prefix, displayId, copyId, getUsername, onSaved) {
  document
    .getElementById(`${prefix}ManagerPassword`)
    ?.addEventListener("input", (e) => {
      const nsec = document.getElementById(displayId)?.value || "";
      if (e.target.value !== nsec) {
        e.target.value = nsec;
      }
    });

  document
    .getElementById(`${prefix}PasswordManagerForm`)
    ?.addEventListener("submit", async (e) => {
      e.preventDefault();
      const nsec = document.getElementById(displayId)?.value;
      const username = getUsername() || "";
      if (!nsec) return;
      const mgrPass = document.getElementById(`${prefix}ManagerPassword`);
      if (mgrPass) mgrPass.value = nsec;
      const mgrUser = document.getElementById(`${prefix}ManagerUsername`);
      const label = mgrUser?.value?.trim() || recoveryKeyManagerLabel(username);
      if (mgrUser && !mgrUser.value.trim()) mgrUser.value = label;
      await saveRecoveryKeyToPasswordManager(label, nsec, true);
      const msg = `Prepared "${label}" for your password manager.`;
      const status = document.getElementById(`${prefix}SaveStatus`);
      if (status) status.textContent = msg;
      onSaved?.(msg);
    });

  document
    .getElementById(`${prefix}DownloadButton`)
    ?.addEventListener("click", () => {
      const nsec = document.getElementById(displayId)?.value;
      const username = getUsername() || "";
      if (!nsec) return;
      const filename = downloadRecoveryKeyFile(username, nsec);
      const msg = `Downloaded ${filename}.`;
      const status = document.getElementById(`${prefix}SaveStatus`);
      if (status) status.textContent = msg;
      onSaved?.(msg);
    });

  document.getElementById(copyId)?.addEventListener("click", () => {
    const nsec = document.getElementById(displayId)?.value;
    if (!nsec) return;
    navigator.clipboard?.writeText(nsec)?.catch?.(() => {});
    const msg = "Copied recovery key to clipboard.";
    const status = document.getElementById(`${prefix}SaveStatus`);
    if (status) status.textContent = msg;
    onSaved?.(msg);
  });

  const driveToggle = document.getElementById(`${prefix}DriveBackupToggle`);
  driveToggle?.addEventListener("change", () => {
    const ticked = Boolean(driveToggle.checked);
    document
      .getElementById(`${prefix}DriveBackupFields`)
      ?.classList.toggle("is-hidden", !ticked);
    document
      .getElementById(`${prefix}DriveBackupSkippedNote`)
      ?.classList.toggle("is-hidden", ticked);
    const err = document.getElementById(`${prefix}DriveBackupError`);
    if (err) err.textContent = "";
  });

  document
    .getElementById(`${prefix}DrivePassphrase`)
    ?.addEventListener("input", (e) => {
      const help = document.getElementById(`${prefix}DrivePassphraseHelp`);
      if (!help) return;
      const val = e.target.value || "";
      if (!val) {
        help.textContent = "";
        help.classList.remove("is-danger", "is-success");
        return;
      }
      const err =
        typeof checkDrivePassphrase === "function"
          ? checkDrivePassphrase(val, getUsername() || "")
          : null;
      if (err) {
        help.textContent = err;
        help.classList.remove("is-success");
        help.classList.add("is-danger");
      } else {
        help.textContent = "Passphrase strength looks good.";
        help.classList.remove("is-danger");
        help.classList.add("is-success");
      }
    });

  document
    .getElementById(`${prefix}DriveBackupButton`)
    ?.addEventListener("click", async () => {
      const errEl = document.getElementById(`${prefix}DriveBackupError`);
      const btn = document.getElementById(`${prefix}DriveBackupButton`);
      const passInput = document.getElementById(`${prefix}DrivePassphrase`);
      const confirmInput = document.getElementById(`${prefix}DrivePassphraseConfirm`);
      const nsec = document.getElementById(displayId)?.value;
      const username = getUsername() || "";
      if (errEl) errEl.textContent = "";
      if (!nsec) return;
      const passphrase = passInput?.value || "";
      const confirm = confirmInput?.value || "";
      if (!passphrase) {
        if (errEl) errEl.textContent = "Please choose a backup passphrase.";
        return;
      }
      if (passphrase !== confirm) {
        if (errEl) errEl.textContent = "Backup passphrases do not match.";
        return;
      }
      if (typeof checkDrivePassphrase === "function") {
        const weak = checkDrivePassphrase(passphrase, username);
        if (weak) {
          if (errEl) errEl.textContent = weak;
          return;
        }
      }
      if (btn) {
        btn.disabled = true;
        btn.classList.add("is-loading");
      }
      try {
        const token = await requestGoogleDriveToken();
        const { backupJson, npub } = await sealKeyForDrive(nsec, passphrase, username);
        await uploadDriveBackupFile(token, backupJson);
        const verifierJson = await createLocalPassphraseVerifier(passphrase);
        saveDriveBackupReminder(npub, verifierJson);
        if (passInput) passInput.value = "";
        if (confirmInput) confirmInput.value = "";
        const help = document.getElementById(`${prefix}DrivePassphraseHelp`);
        if (help) help.textContent = "";
        const msg = `Encrypted backup saved to your Google Drive as ${DRIVE_BACKUP_FILENAME}.`;
        const status = document.getElementById(`${prefix}SaveStatus`);
        if (status) status.textContent = msg;
        onSaved?.(msg);
      } catch (error) {
        if (errEl) {
          errEl.textContent =
            error?.message || "Could not save encrypted backup to Google Drive.";
        }
      } finally {
        if (btn) {
          btn.disabled = false;
          btn.classList.remove("is-loading");
        }
      }
    });
}

let activeAuthManager = null;

function resetShowRecoveryKeyModal() {
  const password = document.getElementById("showRecoveryKeyPassword");
  if (password) password.value = "";
  const error = document.getElementById("showRecoveryKeyError");
  if (error) error.textContent = "";
  clearRecoveryKeyControls("reveal", "revealNsecDisplay");
  document.getElementById("showRecoveryKeyStep1")?.classList.remove("is-hidden");
  document.getElementById("showRecoveryKeyStep2")?.classList.add("is-hidden");
  if (activeAuthManager) {
    activeAuthManager.revealRecoveryUsername = null;
  }
}

function resetRegisterModal() {
  const usernameError = document.querySelector("#usernameRegisterError");
  if (usernameError) usernameError.textContent = "";

  const extensionError = document.querySelector("#extensionRegisterError");
  if (extensionError) extensionError.textContent = "";

  const passkeyError = document.querySelector("#passkeyRegisterError");
  if (passkeyError) passkeyError.textContent = "";

  const usernameInput = document.getElementById("registerUsernameInput");
  if (usernameInput) usernameInput.value = "";

  const passwordInput = document.getElementById("registerPassword");
  if (passwordInput) passwordInput.value = "";

  const confirmInput = document.getElementById("registerPasswordConfirm");
  if (confirmInput) confirmInput.value = "";

  for (const id of [
    "registerLightningAddress",
    "passkeyLightningAddress",
    "extensionLightningAddress",
  ]) {
    const input = document.getElementById(id);
    if (input) input.value = "";
    const source = document.getElementById(`${id}Source`);
    if (source) {
      source.value = "satchel";
      updateSignupWalletChoice(source);
    }
  }
  for (const id of [
    "usernameSatchelSetup",
    "passkeySatchelSetup",
    "extensionSatchelSetup",
  ]) {
    document.getElementById(id)?.classList.add("is-hidden");
  }
  for (const field of document.querySelectorAll("#registerModal .avatar-field")) {
    field.open = false;
    field.querySelector('input[value=""]').checked = true;
  }

  clearRecoveryKeyControls("username", "usernameNsecDisplay");

  const checkbox = document.getElementById("usernameNsecSavedCheckbox");
  if (checkbox) checkbox.checked = false;

  const step2Button = document.getElementById("usernameRegisterStep2Button");
  if (step2Button) step2Button.disabled = true;

  if (activeAuthManager) {
    activeAuthManager.recoveryKeySavedAction = false;
  }

  document
    .getElementById("usernameRegisterStep1")
    ?.classList.remove("is-hidden");
  document.getElementById("usernameRegisterStep2")?.classList.add("is-hidden");
  document.getElementById("usernameRegisterStep3")?.classList.add("is-hidden");

  document
    .querySelector("#registerModal .tabs li[data-target='registerUsername']")
    ?.click();
}

function resetUnusedNostrClient() {
  if (!session.dlcWallet && session.wasm?.NostrClientWrapper) {
    try {
      session.nostrClient?.free?.();
    } catch (_) {}
    session.nostrClient = new session.wasm.NostrClientWrapper();
  }
  if (activeAuthManager) {
    if (!session.dlcWallet) {
      activeAuthManager.authorizedClient = null;
    }
    activeAuthManager.forgotChallenge = null;
    activeAuthManager.forgotUsername = null;
    activeAuthManager.forgotSignedChallenge = null;
  }
}

function resetForgotPasswordModal() {
  resetUnusedNostrClient();

  const error = document.querySelector("#forgotStep1Error");
  if (error) error.textContent = "";

  const step2Error = document.querySelector("#forgotStep2Error");
  if (step2Error) step2Error.textContent = "";

  const step3Error = document.querySelector("#forgotStep3Error");
  if (step3Error) step3Error.textContent = "";

  const usernameInput = document.getElementById("forgotUsername");
  if (usernameInput) usernameInput.value = "";

  const nsecInput = document.getElementById("forgotNsec");
  if (nsecInput) nsecInput.value = "";

  const newPasswordInput = document.getElementById("forgotNewPassword");
  if (newPasswordInput) newPasswordInput.value = "";

  const confirmInput = document.getElementById("forgotNewPasswordConfirm");
  if (confirmInput) confirmInput.value = "";

  document.getElementById("forgotStep1")?.classList.remove("is-hidden");
  document.getElementById("forgotStep2")?.classList.add("is-hidden");
  document.getElementById("forgotStep3")?.classList.add("is-hidden");
}

// Starts loading the wallet, which takes most of a second, so it is ready by
// the time the form is sent.
function loadWallet() {
  initWasm().catch(() => {});
}

// Log-in and sign-up buttons anywhere on the page, including ones htmx swaps
// in later, carry data-open-modal; clicking one loads the wallet. A dialog the
// page opens itself (an account page opened while signed out) loads it only
// once the visitor types in it, so a visitor who doesn't log in never
// downloads it; sending the form loads it in any case. The sign-up dialog
// starts its proof of work as it opens (signup_pow.js).
function openAuthModal(id, opener = document.activeElement) {
  if (id === "loginModal") resetLoginModal();
  if (id === "registerModal") {
    resetRegisterModal();
    startSignupPow();
  }
  const modal = document.getElementById(id);
  openModal(modal, opener);
  modal?.addEventListener("input", loadWallet, { once: true });
}

// The sign-up password's rules, as `validatePasswordStrength` checks them, each marked as met.
function showPasswordChecks(password) {
  const met = {
    length: password.length >= 10,
    upper: /[A-Z]/.test(password),
    lower: /[a-z]/.test(password),
    number: /[0-9]/.test(password),
    symbol: /[^a-zA-Z0-9]/.test(password),
  };
  for (const rule of document.querySelectorAll("#registerPasswordChecks [data-check]")) {
    rule.classList.toggle("is-met", met[rule.dataset.check]);
  }
}

function setupAuthModals(authManager) {
  document.addEventListener("input", (event) => {
    if (event.target?.id === "registerPassword") showPasswordChecks(event.target.value);
  });
  document.addEventListener("click", (event) => {
    const opener = event.target.closest?.("[data-open-modal]");
    if (!opener) return;
    event.preventDefault();
    openAuthModal(opener.dataset.openModal, opener);
    loadWallet();
  });

  document.getElementById("closeLoginModal")?.addEventListener("click", () => {
    closeModal(document.getElementById("loginModal"));
  });

  document
    .getElementById("closeResisterModal")
    ?.addEventListener("click", () => {
      resetRegisterModal();
      closeModal(document.getElementById("registerModal"));
    });

  document
    .getElementById("closeForgotPasswordModal")
    ?.addEventListener("click", () => {
      resetForgotPasswordModal();
      closeModal(document.getElementById("forgotPasswordModal"));
    });

  // Closing the forgot-password modal by any path (Escape, backdrop, X, Back to log in)
  // must wipe any recovery nsec loaded in step 2 and drop in-flight challenge state.
  document
    .getElementById("forgotPasswordModal")
    ?.addEventListener("fw:modal-closed", resetForgotPasswordModal);

  document
    .getElementById("showRegisterButton")
    ?.addEventListener("click", (event) => {
      event.preventDefault();
      closeModal(document.getElementById("loginModal"));
      resetRegisterModal();
      openModal(document.getElementById("registerModal"));
      startSignupPow();
    });

  document.getElementById("goToLoginButton")?.addEventListener("click", (event) => {
    event.preventDefault();
    closeModal(document.getElementById("registerModal"));
    openModal(document.getElementById("loginModal"));
  });

  document
    .getElementById("forgotPasswordLink")
    ?.addEventListener("click", (e) => {
      e.preventDefault();
      closeModal(document.getElementById("loginModal"));
      resetForgotPasswordModal();
      openModal(document.getElementById("forgotPasswordModal"));
    });

  document
    .getElementById("backToLoginFromForgot")
    ?.addEventListener("click", (e) => {
      e.preventDefault();
      closeModal(document.getElementById("forgotPasswordModal"));
      resetLoginModal();
      openModal(document.getElementById("loginModal"));
    });
}


class AuthManager {
  constructor(apiBase, network) {
    activeAuthManager = this;
    this.apiBase = apiBase;
    this.network = network;
    this.authorizedClient = null;
    this.pendingRegistration = null;
    this.recoveryKeySavedAction = false;
    this.passkeyGateSavedAction = false;
    this.passkeyGateResolver = null;
    this.revealRecoveryUsername = null;
    this.forgotChallenge = null;
    this.forgotNpub = null;
  }

  updatePasskeyGateButton() {
    const btn = document.getElementById("passkeyGateConfirmButton");
    const checkbox = document.getElementById("passkeyGateNsecSavedCheckbox");
    if (btn) {
      btn.disabled = !(this.passkeyGateSavedAction && Boolean(checkbox?.checked));
    }
  }

  markPasskeyGateSaved(methodText) {
    this.passkeyGateSavedAction = true;
    const status = document.getElementById("passkeyGateSaveStatus");
    if (status) status.textContent = methodText;
    this.updatePasskeyGateButton();
  }

  finishPasskeyGate(saved) {
    clearRecoveryKeyControls("passkeyGate", "passkeyGateNsecDisplay");
    const checkbox = document.getElementById("passkeyGateNsecSavedCheckbox");
    if (checkbox) checkbox.checked = false;
    const errEl = document.getElementById("passkeyGateError");
    if (errEl) errEl.textContent = "";
    this.passkeyGateSavedAction = false;
    this.updatePasskeyGateButton();
    const resolve = this.passkeyGateResolver;
    this.passkeyGateResolver = null;
    if (resolve) resolve(Boolean(saved));
  }

  async ensureRecoveryKeySavedBeforeEntry() {
    if (!session.requiresRecoveryKeySave) return true;
    if (!session.nostrClient?.isSignerReady?.()) return false;
    const nsec = session.nostrClient.recoveryKey();
    const npub = await session.nostrClient.getPublicKey();
    clearRecoveryKeyControls("passkeyGate", "passkeyGateNsecDisplay");
    this.passkeyGateSavedAction = false;
    const checkbox = document.getElementById("passkeyGateNsecSavedCheckbox");
    if (checkbox) checkbox.checked = false;
    const errEl = document.getElementById("passkeyGateError");
    if (errEl) errEl.textContent = "";
    populateRecoveryKeyControls("passkeyGate", "passkeyGateNsecDisplay", npub.slice(0, 14), nsec);
    this.updatePasskeyGateButton();

    const modal = document.getElementById("passkeySaveKeyModal");
    if (!modal) return false;
    return new Promise((resolve) => {
      this.passkeyGateResolver = resolve;
      openModal(modal);
    });
  }

  async handlePasskeyGateConfirm() {
    const errEl = document.getElementById("passkeyGateError");
    const btn = document.getElementById("passkeyGateConfirmButton");
    if (errEl) errEl.textContent = "";
    const checkbox = document.getElementById("passkeyGateNsecSavedCheckbox");
    if (!this.passkeyGateSavedAction || !checkbox?.checked) {
      if (errEl) errEl.textContent = "Please save your recovery key and tick the confirmation box.";
      return;
    }
    if (btn) {
      btn.disabled = true;
      btn.classList.add("is-loading");
    }
    try {
      const client =
        this.authorizedClient || new AuthorizedClient(session.nostrClient, this.apiBase);
      const savedResp = await client.post(`${this.apiBase}/api/v1/users/recovery-key-saved`);
      await savedResp.text().catch(() => null);
      session.requiresRecoveryKeySave = false;
      const resolve = this.passkeyGateResolver;
      this.passkeyGateResolver = null;
      closeModal(document.getElementById("passkeySaveKeyModal"));
      clearRecoveryKeyControls("passkeyGate", "passkeyGateNsecDisplay");
      if (resolve) resolve(true);
    } catch (error) {
      console.error("Failed to record recovery key save:", error);
      if (errEl) {
        errEl.textContent = "Could not confirm recovery key backup. Please try again.";
      }
    } finally {
      if (btn) {
        btn.classList.remove("is-loading");
        this.updatePasskeyGateButton();
      }
    }
  }

  updateStep2CompleteButton() {
    const btn = document.getElementById("usernameRegisterStep2Button");
    const checkbox = document.getElementById("usernameNsecSavedCheckbox");
    if (btn) {
      btn.disabled = !(this.recoveryKeySavedAction && Boolean(checkbox?.checked));
    }
  }

  markRecoveryKeySaved(methodText) {
    this.recoveryKeySavedAction = true;
    const status = document.getElementById("usernameSaveStatus");
    if (status) status.textContent = methodText;
    this.updateStep2CompleteButton();
  }

  attachEventListeners() {
    document
      .getElementById("usernameLoginButton")
      ?.addEventListener("click", () => this.handleUsernameLogin());

    document
      .getElementById("extensionLoginButton")
      ?.addEventListener("click", () => this.handleExtensionLogin());

    document
      .getElementById("passkeyLoginButton")
      ?.addEventListener("click", () => this.handlePasskeyLogin());

    document
      .getElementById("usernameRegisterStep1Button")
      ?.addEventListener("click", () => this.handleUsernameRegisterStep1());
    document
      .getElementById("usernameRegisterStep2Button")
      ?.addEventListener("click", () => this.handleUsernameRegisterStep2());
    document
      .getElementById("usernameRegisterStep2BackButton")
      ?.addEventListener("click", () => {
        document.getElementById("usernameRegisterStep2")?.classList.add("is-hidden");
        document.getElementById("usernameRegisterStep1")?.classList.remove("is-hidden");
        const step2Error = document.querySelector("#usernameRegisterStep2Error");
        if (step2Error) step2Error.textContent = "";
        document.getElementById("registerUsernameInput")?.focus?.();
      });

    document
      .getElementById("passkeyRegisterButton")
      ?.addEventListener("click", () => this.handlePasskeyRegistration());

    document
      .getElementById("extensionRegisterButton")
      ?.addEventListener("click", () => this.handleExtensionRegistration());

    attachRecoveryKeySaveControls(
      "username",
      "usernameNsecDisplay",
      "copyUsernameNsec",
      () => this.pendingRegistration?.username || "",
      (msg) => this.markRecoveryKeySaved(msg),
    );

    attachRecoveryKeySaveControls(
      "passkeyGate",
      "passkeyGateNsecDisplay",
      "copyPasskeyGateNsec",
      () => "",
      (msg) => this.markPasskeyGateSaved(msg),
    );
    document
      .getElementById("passkeyGateNsecSavedCheckbox")
      ?.addEventListener("change", () => this.updatePasskeyGateButton());
    document
      .getElementById("passkeyGateConfirmButton")
      ?.addEventListener("click", () => this.handlePasskeyGateConfirm());
    document
      .getElementById("passkeyGateCancelButton")
      ?.addEventListener("click", () =>
        closeModal(document.getElementById("passkeySaveKeyModal")),
      );
    document
      .getElementById("passkeySaveKeyModal")
      ?.addEventListener("fw:modal-closed", () => this.finishPasskeyGate(false));

    attachRecoveryKeySaveControls(
      "reveal",
      "revealNsecDisplay",
      "copyRevealNsec",
      () => this.revealRecoveryUsername || "",
    );

    document
      .getElementById("showRecoveryKeySubmit")
      ?.addEventListener("click", () => this.handleShowRecoveryKey());
    document
      .getElementById("showRecoveryKeyPassword")
      ?.addEventListener("keydown", (e) => {
        if (e.key === "Enter") {
          e.preventDefault();
          this.handleShowRecoveryKey();
        }
      });
    document
      .getElementById("showRecoveryKeyModal")
      ?.addEventListener("fw:modal-closed", () => resetShowRecoveryKeyModal());
    document
      .getElementById("cancelShowRecoveryKey")
      ?.addEventListener("click", () =>
        closeModal(document.getElementById("showRecoveryKeyModal")),
      );
    document
      .getElementById("doneShowRecoveryKey")
      ?.addEventListener("click", () =>
        closeModal(document.getElementById("showRecoveryKeyModal")),
      );

    document
      .getElementById("driveReminderCheckButton")
      ?.addEventListener("click", () => this.handleDriveReminderCheck());
    document
      .getElementById("driveReminderForgotButton")
      ?.addEventListener("click", () => this.handleDriveReminderForgot());
    document
      .getElementById("driveReminderCloseButton")
      ?.addEventListener("click", () =>
        closeModal(document.getElementById("drivePassphraseReminderModal")),
      );
    document
      .getElementById("drivePassphraseReminderModal")
      ?.addEventListener("fw:modal-closed", () => {
        const input = document.getElementById("driveReminderPassphrase");
        if (input) input.value = "";
        const err = document.getElementById("driveReminderError");
        if (err) err.textContent = "";
        const st = document.getElementById("driveReminderStatus");
        if (st) st.textContent = "";
      });

    document
      .getElementById("logoutNavClick")
      ?.addEventListener("click", () => this.handleLogout());

    document
      .getElementById("usernameNsecSavedCheckbox")
      ?.addEventListener("change", () => {
        this.updateStep2CompleteButton();
      });

    document
      .getElementById("forgotStep1Button")
      ?.addEventListener("click", () => this.handleForgotStep1());
    document
      .getElementById("forgotStep2Button")
      ?.addEventListener("click", () => this.handleForgotStep2());
    document
      .getElementById("forgotStep3Button")
      ?.addEventListener("click", () => this.handleForgotStep3());

    document.querySelectorAll(".auth-tabs li").forEach((tab) => {
      tab.addEventListener("click", (event) => {
        event.preventDefault();
        const modal = tab.closest(".modal");
        if (modal?.id === "loginModal") {
          this.switchLoginTab(tab);
        } else if (modal?.id === "registerModal") {
          this.switchRegisterTab(tab);
        }
      });
    });
    document.querySelectorAll("[data-wallet-choice]").forEach((choice) => {
      choice.addEventListener("change", () => updateSignupWalletChoice(choice));
    });
    document.querySelectorAll('.auth-tabs [role="tab"]').forEach((tab) => {
      tab.addEventListener("keydown", (event) => {
        const tabs = Array.from(tab.closest('[role="tablist"]').querySelectorAll('[role="tab"]'));
        let next;
        if (event.key === "ArrowRight") next = tabs[(tabs.indexOf(tab) + 1) % tabs.length];
        if (event.key === "ArrowLeft") next = tabs[(tabs.indexOf(tab) + tabs.length - 1) % tabs.length];
        if (event.key === "Home") next = tabs[0];
        if (event.key === "End") next = tabs.at(-1);
        if (!next) return;
        event.preventDefault();
        next.click();
        next.focus();
      });
    });
  }

  // The wallet loads on first use; say so if it cannot.
  async walletReady(errorElement) {
    try {
      await initWasm();
      return true;
    } catch (error) {
      if (errorElement)
        errorElement.textContent =
          "The wallet failed to load. Check your connection and try again.";
      return false;
    }
  }

  async handleUsernameLogin() {
    const errorElement = document.querySelector("#usernameLoginError");
    const button = document.getElementById("usernameLoginButton");
    if (errorElement) {
      errorElement.textContent = "";
      errorElement.classList?.remove?.("is-success");
      errorElement.classList?.add?.("is-danger");
    }
    if (!(await this.walletReady(errorElement))) return;

    const username = document.getElementById("loginUsername")?.value?.trim();
    const password = document.getElementById("loginPassword")?.value;

    if (!username || !password) {
      if (errorElement)
        errorElement.textContent = "Please enter username and password";
      return;
    }

    window.fdcMark?.("login_start");
    setButtonBusy(button, true);
    // The password stays in the browser: the server only sees the derived
    // auth key, and the nsec is unsealed inside WASM.
    let credentials = null;
    try {
      credentials = await deriveLoginCredentials(username, password);
      const response = await fetch(
        `${this.apiBase}/api/v1/users/username/login`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ username, auth_key: credentials.authKey }),
        },
      );

      if (response.status === 401) {
        window.fdcMark?.("login_fail");
        if (errorElement)
          errorElement.textContent = "Invalid username or password";
        return;
      }

      if (!response.ok) {
        throw new Error("Log-in failed");
      }

      const { encrypted_nsec, encrypted_bitcoin_private_key, network } =
        await response.json();

      if (this.network !== network) {
        throw new Error(
          `Network mismatch: coordinator ${this.network}, wallet ${network}`,
        );
      }

      session.nostrClient.unlockWithLogin(credentials, encrypted_nsec);
      this.authorizedClient = new AuthorizedClient(
        session.nostrClient,
        this.apiBase,
      );
      session.dlcWallet = await session.wasm.DlcWallet.load(
        session.nostrClient,
        network,
        encrypted_bitcoin_private_key,
      );

      this.onLoginSuccess();
    } catch (error) {
      resetUnusedNostrClient();
      window.fdcMark?.("login_fail");
      console.error("Username login failed:", error);
      if (errorElement) {
        errorElement.textContent = String(error.message ?? error).includes(
          "password",
        )
          ? "Invalid username or password"
          : "Log-in failed. Please try again.";
      }
    } finally {
      credentials?.free();
      setButtonBusy(button, false);
    }
  }

  async handleExtensionLogin() {
    const errorElement = document.querySelector("#extensionLoginError");
    const button = document.getElementById("extensionLoginButton");
    if (errorElement) errorElement.textContent = "";
    if (!(await this.walletReady(errorElement))) return;

    window.fdcMark?.("login_start");
    setButtonBusy(button, true);
    try {
      await session.nostrClient.initialize(session.wasm.SignerType.NIP07, null);
      this.authorizedClient = new AuthorizedClient(
        session.nostrClient,
        this.apiBase,
      );
      await this.performLogin();
    } catch (error) {
      resetUnusedNostrClient();
      window.fdcMark?.("login_fail");
      console.error("Extension login failed:", error);
      if (errorElement) {
        if (error.message === "UNAUTHORIZED") {
          errorElement.textContent =
            "No account found. Please click Sign Up to register with your extension.";
        } else if (error.message.includes("No NIP-07")) {
          errorElement.textContent =
            "No Nostr extension found. Please install nos2x, Alby, or another NIP-07 compatible extension.";
        } else {
          errorElement.textContent = "Log-in failed. Please try again.";
        }
      }
    } finally {
      setButtonBusy(button, false);
    }
  }

  async handleUsernameRegisterStep1() {
    window.fdcMark?.("signup_start");
    const errorElement = document.querySelector("#usernameRegisterError");
    const button = document.getElementById("usernameRegisterStep1Button");
    if (errorElement) errorElement.textContent = "";

    const username = document
      .getElementById("registerUsernameInput")
      ?.value?.trim();
    const password = document.getElementById("registerPassword")?.value;
    const confirmPassword = document.getElementById(
      "registerPasswordConfirm",
    )?.value;

    if (!username || !password || !confirmPassword) {
      window.fdcMark?.("signup_validation_fail");
      if (errorElement) errorElement.textContent = "Please fill in all fields";
      return;
    }

    const usernameError = this.validateUsername(username);
    if (usernameError) {
      window.fdcMark?.("signup_validation_fail");
      if (errorElement) errorElement.textContent = usernameError;
      return;
    }

    if (password !== confirmPassword) {
      window.fdcMark?.("signup_validation_fail");
      if (errorElement) errorElement.textContent = "Passwords do not match";
      return;
    }

    // The server never sees the password, so strength is only enforced here.
    const passwordError = this.validatePasswordStrength(password);
    if (passwordError) {
      window.fdcMark?.("signup_validation_fail");
      if (errorElement) errorElement.textContent = passwordError;
      return;
    }

    const lightningAddress = normalizeLightningAddress(
      document.getElementById("registerLightningAddress")?.value,
    );
    const useSatchel = signupUsesSatchel("registerLightningAddress");
    const addressError = useSatchel ? null : validateLightningAddress(lightningAddress);
    if (addressError) {
      window.fdcMark?.("signup_validation_fail");
      if (errorElement) errorElement.textContent = addressError;
      return;
    }

    setButtonBusy(button, true);
    let credentials = null;
    try {
      if (!(await this.walletReady(errorElement))) return;
      session.nostrClient.initialize(session.wasm.SignerType.PrivateKey, null);
      credentials = await deriveLoginCredentials(username, password);

      this.pendingRegistration = {
        username,
        lightningAddress: useSatchel ? null : lightningAddress,
        useSatchel,
        avatar: pickedAvatar("registerUsernameAvatar"),
        pubkey: await session.nostrClient.getPublicKey(),
        authKey: credentials.authKey,
        sealedNsec: session.nostrClient.sealForLogin(credentials),
      };

      this.recoveryKeySavedAction = false;
      populateRecoveryKeyControls(
        "username",
        "usernameNsecDisplay",
        username,
        session.nostrClient.recoveryKey(),
      );
      const savedCheckbox = document.getElementById("usernameNsecSavedCheckbox");
      if (savedCheckbox) savedCheckbox.checked = false;
      this.updateStep2CompleteButton();
      const setup = document.getElementById("usernameSatchelSetup");
      setup?.classList.toggle("is-hidden", !useSatchel);
      const link = setup?.querySelector("[data-signup-satchel]");
      if (link) link.dataset.satchelName = username;

      document
        .getElementById("usernameRegisterStep1")
        ?.classList.add("is-hidden");
      document
        .getElementById("usernameRegisterStep2")
        ?.classList.remove("is-hidden");
      window.fdcMark?.("signup_step1_ok");
    } catch (error) {
      window.fdcMark?.("signup_fail");
      console.error("Registration step 1 failed:", error);
      if (errorElement)
        errorElement.textContent = "Failed to generate keys. Please try again.";
    } finally {
      credentials?.free();
      setButtonBusy(button, false);
    }
  }

  async handleUsernameRegisterStep2() {
    const errorElement = document.querySelector("#usernameRegisterStep2Error");
    if (errorElement) errorElement.textContent = "";

    const pending = this.pendingRegistration;
    if (!pending) {
      if (errorElement)
        errorElement.textContent = "Registration state lost. Please try again.";
      resetRegisterModal();
      return;
    }

    try {
      if (pending.pubkey && pending.pubkey !== await session.nostrClient.getPublicKey()) {
        throw new Error("The signup key changed. Start signup again.");
      }
      if (pending.useSatchel) {
        pending.lightningAddress = await signupSatchelAddress();
      }
      this.authorizedClient = new AuthorizedClient(
        session.nostrClient,
        this.apiBase,
      );

      const wallet = session.wasm.DlcWallet.create(session.nostrClient, this.network);
      const { encrypted_bitcoin_private_key } = await wallet.encryptedBackup();

      // Signed with the new Nostr key: the server takes the account pubkey
      // from the NIP-98 header, never from the body.
      try {
        await sendWithSignupPow(
          document.getElementById("usernameRegisterStep2Button"),
          (proof) =>
            this.authorizedClient.post(
              `${this.apiBase}/api/v1/users/username/register`,
              {
                username: pending.username,
                auth_key: pending.authKey,
                encrypted_nsec: pending.sealedNsec,
                encrypted_bitcoin_private_key,
                network: this.network,
                lightning_address: pending.lightningAddress,
                avatar: pending.avatar,
                ...proof,
              },
            ),
        );
      } catch (error) {
        window.fdcMark?.("signup_fail");
        wallet.free();
        const data = await error.response?.json().catch(() => ({}));
        if (errorElement)
          errorElement.textContent =
            data?.error || "Registration failed. Please try again.";
        return;
      }

      window.fdcMark?.("signup_ok");
      // Registration is idempotent: a retry may have kept an earlier seed.
      // Always use the persisted backup before deriving any entry keys.
      wallet.free();
      await this.loadWallet();
      this.pendingRegistration = null;
      this.recoveryKeySavedAction = false;
      clearRecoveryKeyControls("username", "usernameNsecDisplay");

      document
        .getElementById("usernameRegisterStep2")
        ?.classList.add("is-hidden");
      document
        .getElementById("usernameRegisterStep3")
        ?.classList.remove("is-hidden");

      setTimeout(() => {
        this.onLoginSuccess();
      }, 2000);
    } catch (error) {
      window.fdcMark?.("signup_fail");
      console.error("Registration step 2 failed:", error);
      if (errorElement)
        errorElement.textContent = pending.useSatchel
          ? error.message || "Could not connect to Satchel. Please try again."
          : "Registration failed. Please try again.";
    }
  }

  async handleExtensionRegistration() {
    window.fdcMark?.("signup_start");
    const errorElement = document.querySelector("#extensionRegisterError");
    const button = document.getElementById("extensionRegisterButton");
    if (errorElement) errorElement.textContent = "";

    let lightningAddress = normalizeLightningAddress(
      document.getElementById("extensionLightningAddress")?.value,
    );
    const useSatchel = signupUsesSatchel("extensionLightningAddress");
    const addressError = useSatchel ? null : validateLightningAddress(lightningAddress);
    if (addressError) {
      window.fdcMark?.("signup_validation_fail");
      if (errorElement) errorElement.textContent = addressError;
      return;
    }

    setButtonBusy(button, true);
    try {
      if (!(await this.walletReady(errorElement))) return;
      await session.nostrClient.initialize(session.wasm.SignerType.NIP07, null);
      if (useSatchel) {
        const setup = document.getElementById("extensionSatchelSetup");
        // The first click connects the extension, then offers a separate,
        // synchronous click to open Satchel without a popup blocker.
        if (setup?.classList.contains("is-hidden")) {
          setup.classList.remove("is-hidden");
          if (button) button.textContent = "Finish signup";
          return;
        }
        lightningAddress = await signupSatchelAddress();
      }
      this.authorizedClient = new AuthorizedClient(
        session.nostrClient,
        this.apiBase,
      );
      await this.performRegistration(lightningAddress);
      window.fdcMark?.("signup_ok");
      await this.performLogin();
    } catch (error) {
      window.fdcMark?.("signup_fail");
      console.error("Extension registration failed:", error);
      const data = await error.response?.json().catch(() => null);
      if (errorElement) {
        errorElement.textContent = error.message.includes("No NIP-07")
          ? "No Nostr extension found. Please install nos2x, Alby, or another NIP-07 compatible extension."
          : useSatchel || data?.code === "pow_rejected"
            ? data?.error || error.message
            : "Registration failed. If you have already registered, please log in.";
      }
    } finally {
      setButtonBusy(button, false);
    }
  }

  async handlePasskeyRegistration() {
    window.fdcMark?.("signup_start");
    const errorElement = document.querySelector("#passkeyRegisterError");
    const button = document.getElementById("passkeyRegisterButton");
    if (errorElement) errorElement.textContent = "";

    let lightningAddress = normalizeLightningAddress(
      document.getElementById("passkeyLightningAddress")?.value,
    );
    const useSatchel = signupUsesSatchel("passkeyLightningAddress");
    const addressError = useSatchel ? null : validateLightningAddress(lightningAddress);
    if (addressError) {
      window.fdcMark?.("signup_validation_fail");
      if (errorElement) errorElement.textContent = addressError;
      return;
    }
    if (!(await this.walletReady(errorElement))) return;

    if (button) {
      button.disabled = true;
      button.classList.add("is-loading");
    }
    try {
      let prepared = this.pendingPasskeyRegistration;
      if (!prepared) {
        session.nostrClient.initialize(session.wasm.SignerType.PrivateKey, null);
        const pubkeyHex = await session.nostrClient.getPublicKeyHex();
        const npub = await session.nostrClient.getPublicKey();
        const nsec = session.nostrClient.recoveryKey();
        const { credentialId, prfOutput } = await createPasskeyWithPrf({
          pubkeyHex,
          displayName: npub.slice(0, 14),
        });
        const copyJson = session.wasm.sealPasskeyNsec(nsec, prfOutput, credentialId, null);
        prepared = { copy: JSON.parse(copyJson) };
        this.pendingPasskeyRegistration = prepared;
      }

      if (useSatchel) {
        const setup = document.getElementById("passkeySatchelSetup");
        if (setup?.classList.contains("is-hidden")) {
          setup.classList.remove("is-hidden");
          if (button) button.textContent = "Finish signup";
          return;
        }
        lightningAddress = await signupSatchelAddress();
      }

      this.authorizedClient = new AuthorizedClient(
        session.nostrClient,
        this.apiBase,
      );
      await this.performRegistration(lightningAddress, {
        buttonId: "passkeyRegisterButton",
        avatarName: "registerPasskeyAvatar",
        readProfile: false,
      });
      const passkeyResp = await this.authorizedClient.post(
        `${this.apiBase}/api/v1/users/passkey`,
        {
          copy: prepared.copy,
        },
      );
      await passkeyResp.json().catch(() => null);
      this.pendingPasskeyRegistration = null;
      window.fdcMark?.("signup_ok");
      await this.performLogin();
    } catch (error) {
      window.fdcMark?.("signup_fail");
      console.error("Passkey registration failed:", error);
      const data = await error.response?.json().catch(() => null);
      if (errorElement) {
        errorElement.textContent =
          data?.error || error?.message || "Passkey sign-up failed. Please try again.";
      }
    } finally {
      if (button) {
        button.disabled = false;
        button.classList.remove("is-loading");
      }
    }
  }

  async handlePasskeyLogin() {
    window.fdcMark?.("login_start");
    const errorElement = document.querySelector("#passkeyLoginError");
    const button = document.getElementById("passkeyLoginButton");
    if (errorElement) errorElement.textContent = "";
    if (!(await this.walletReady(errorElement))) return;

    if (button) {
      button.disabled = true;
      button.classList.add("is-loading");
    }
    try {
      const { pubkeyHex, credentialId, prfOutput } = await getPasskeyWithPrf();
      const resp = await fetch(
        `${this.apiBase}/api/v1/users/passkey/${encodeURIComponent(pubkeyHex)}`,
      );
      if (resp.status === 404) {
        throw new Error("No passkey account found for this passkey. Please sign up first.");
      }
      if (!resp.ok) {
        throw new Error(`Could not load passkey backup (HTTP ${resp.status}).`);
      }
      const data = await resp.json();
      const copies = Array.isArray(data.copies) ? data.copies : [];
      const match = copies.find((c) => c.credential_id === credentialId) || copies[0];
      if (!match) {
        throw new Error("No sealed key backup matches this passkey.");
      }
      const nsec = session.wasm.unsealPasskeyNsec(JSON.stringify(match), prfOutput);
      session.nostrClient.initialize(session.wasm.SignerType.PrivateKey, nsec);
      this.authorizedClient = new AuthorizedClient(
        session.nostrClient,
        this.apiBase,
      );
      await this.performLogin();
    } catch (error) {
      resetUnusedNostrClient();
      window.fdcMark?.("login_fail");
      console.error("Passkey login failed:", error);
      if (errorElement) {
        errorElement.textContent =
          error?.message || "Passkey log-in failed. Please try again.";
      }
    } finally {
      if (button) {
        button.disabled = false;
        button.classList.remove("is-loading");
      }
    }
  }

  openShowRecoveryKeyModal(username, opener) {
    resetShowRecoveryKeyModal();
    const clean = String(username || "").trim();
    if (!clean) return;
    this.revealRecoveryUsername = clean;
    const note = document.getElementById("showRecoveryKeyUsernameNote");
    if (note) {
      note.textContent = `Re-enter the password for ${clean} to show your recovery key. Your password and recovery key never leave this browser.`;
    }
    const modal = document.getElementById("showRecoveryKeyModal");
    if (modal) openModal(modal, opener);
  }

  async handleShowRecoveryKey() {
    const errorElement = document.getElementById("showRecoveryKeyError");
    const passwordInput = document.getElementById("showRecoveryKeyPassword");
    const submitButton = document.getElementById("showRecoveryKeySubmit");
    const username = this.revealRecoveryUsername;
    const password = passwordInput?.value || "";

    if (errorElement) errorElement.textContent = "";
    if (!username) {
      if (errorElement) errorElement.textContent = "Please reopen this dialog from your Wallet page.";
      return;
    }
    if (!password) {
      if (errorElement) errorElement.textContent = "Please enter your password.";
      return;
    }
    if (!(await this.walletReady(errorElement))) return;

    if (submitButton) {
      submitButton.disabled = true;
      submitButton.classList.add("is-loading");
    }

    const credentials = await deriveLoginCredentials(username, password);
    try {
      const response = await fetch(`${this.apiBase}/api/v1/users/username/login`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ username, auth_key: credentials.authKey }),
      });

      if (response.status === 429) {
        if (errorElement) {
          errorElement.textContent = "Too many attempts. Please wait a moment and try again.";
        }
        return;
      }

      if (response.status === 401) {
        if (errorElement) errorElement.textContent = "Invalid password";
        return;
      }

      if (!response.ok) {
        throw new Error("Could not verify your password");
      }

      const { encrypted_nsec, nostr_pubkey } = await response.json();
      if (!encrypted_nsec) {
        throw new Error("This account does not have a password-sealed recovery key");
      }

      const currentNpub = session.nostrClient?.isSignerReady?.()
        ? await session.nostrClient.getPublicKey?.()
        : null;
      if (currentNpub && nostr_pubkey && currentNpub !== nostr_pubkey) {
        throw new Error("Signed-in account changed. Please close this dialog and try again.");
      }

      const tempClient = new session.wasm.NostrClientWrapper();
      let nsec = "";
      try {
        tempClient.unlockWithLogin(credentials, encrypted_nsec);
        if (currentNpub && typeof tempClient.getPublicKey === "function") {
          const unsealedNpub = await tempClient.getPublicKey();
          if (unsealedNpub && unsealedNpub !== currentNpub) {
            throw new Error("Signed-in account changed. Please close this dialog and try again.");
          }
        }
        nsec = tempClient.recoveryKey();
      } finally {
        tempClient.free();
      }

      if (!nsec) {
        throw new Error("Could not unseal your recovery key");
      }

      if (passwordInput) passwordInput.value = "";
      populateRecoveryKeyControls("reveal", "revealNsecDisplay", username, nsec);
      document.getElementById("showRecoveryKeyStep1")?.classList.add("is-hidden");
      document.getElementById("showRecoveryKeyStep2")?.classList.remove("is-hidden");
    } catch (error) {
      console.error("Show recovery key failed:", error);
      if (errorElement) {
        errorElement.textContent = String(error?.message ?? error).includes("password")
          ? "Invalid password"
          : String(error?.message ?? "Could not show your recovery key. Please try again.");
      }
    } finally {
      credentials.free();
      if (submitButton) {
        submitButton.disabled = false;
        submitButton.classList.remove("is-loading");
      }
    }
  }

  handleCopyNsec() {
    const nsec = document.getElementById("usernameNsecDisplay")?.value;
    if (nsec) {
      navigator.clipboard?.writeText(nsec)?.catch?.(() => {});
      this.markRecoveryKeySaved("Copied recovery key to clipboard.");
    }
  }

  validateUsername(username) {
    if (username.length < 3) {
      return "Username must be at least 3 characters";
    }
    if (username.length > 32) {
      return "Username must be at most 32 characters";
    }
    if (!/^[a-zA-Z][a-zA-Z0-9_-]*$/.test(username)) {
      return "Username must start with a letter and contain only letters, numbers, underscores, and hyphens";
    }
    return null;
  }

  validatePasswordStrength(password) {
    if (password.length < 10) {
      return "Password must be at least 10 characters";
    }
    if (!/[a-z]/.test(password)) {
      return "Password must contain a lowercase letter";
    }
    if (!/[A-Z]/.test(password)) {
      return "Password must contain an uppercase letter";
    }
    if (!/[0-9]/.test(password)) {
      return "Password must contain a number";
    }
    if (!/[^a-zA-Z0-9]/.test(password)) {
      return "Password must contain a special character";
    }
    return null;
  }

  async handleForgotStep1() {
    const errorElement = document.querySelector("#forgotStep1Error");
    const button = document.getElementById("forgotStep1Button");
    if (errorElement) errorElement.textContent = "";

    const username = document.getElementById("forgotUsername")?.value?.trim();
    if (!username) {
      if (errorElement) errorElement.textContent = "Please enter your username";
      return;
    }

    setButtonBusy(button, true);
    try {
      const response = await fetch(
        `${this.apiBase}/api/v1/users/username/forgot-password`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ username }),
        },
      );

      if (!response.ok) {
        throw new Error("Failed to initiate password reset");
      }

      const { challenge } = await response.json();
      this.forgotChallenge = challenge;
      this.forgotUsername = username;

      document.getElementById("forgotStep1")?.classList.add("is-hidden");
      document.getElementById("forgotStep2")?.classList.remove("is-hidden");
    } catch (error) {
      console.error("Forgot password step 1 failed:", error);
      if (errorElement)
        errorElement.textContent = "Request failed. Please try again.";
    } finally {
      setButtonBusy(button, false);
    }
  }

  async handleForgotStep2() {
    const errorElement = document.querySelector("#forgotStep2Error");
    const button = document.getElementById("forgotStep2Button");
    if (errorElement) errorElement.textContent = "";

    const nsecInput = document.getElementById("forgotNsec");
    const nsec = nsecInput?.value?.trim();
    if (!nsec) {
      if (errorElement)
        errorElement.textContent = "Please enter your recovery key (nsec)";
      return;
    }

    if (!this.forgotChallenge) {
      if (errorElement)
        errorElement.textContent = "Challenge expired. Please start over.";
      resetForgotPasswordModal();
      return;
    }

    setButtonBusy(button, true);
    try {
      if (!(await this.walletReady(errorElement))) return;
      session.nostrClient.initialize(session.wasm.SignerType.PrivateKey, nsec);
      if (nsecInput) nsecInput.value = "";
      // The anonymous challenge response reveals no account identity. The
      // authenticated reset checks that this recovery key owns the username.
      this.forgotSignedChallenge = await session.nostrClient.signChallenge(
        this.forgotChallenge,
      );

      document.getElementById("forgotStep2")?.classList.add("is-hidden");
      document.getElementById("forgotStep3")?.classList.remove("is-hidden");
    } catch (error) {
      resetUnusedNostrClient();
      console.error("Forgot password step 2 failed:", error);
      if (errorElement)
        errorElement.textContent = "Invalid recovery key. Please try again.";
    } finally {
      setButtonBusy(button, false);
    }
  }

  async handleForgotStep3() {
    const errorElement = document.querySelector("#forgotStep3Error");
    const button = document.getElementById("forgotStep3Button");
    if (errorElement) errorElement.textContent = "";

    const newPassword = document.getElementById("forgotNewPassword")?.value;
    const confirmPassword = document.getElementById(
      "forgotNewPasswordConfirm",
    )?.value;

    if (!newPassword || !confirmPassword) {
      if (errorElement) errorElement.textContent = "Please fill in all fields";
      return;
    }

    if (newPassword !== confirmPassword) {
      if (errorElement) errorElement.textContent = "Passwords do not match";
      return;
    }

    const passwordError = this.validatePasswordStrength(newPassword);
    if (passwordError) {
      if (errorElement) errorElement.textContent = passwordError;
      return;
    }

    if (!this.forgotSignedChallenge || !this.forgotUsername) {
      if (errorElement)
        errorElement.textContent = "Session expired. Please start over.";
      resetForgotPasswordModal();
      return;
    }

    setButtonBusy(button, true);
    let credentials = null;
    try {
      credentials = await deriveLoginCredentials(
        this.forgotUsername,
        newPassword,
      );
      // Bind the replacement credentials to the recovered account key. The
      // challenge signature alone does not authenticate the replacement body.
      const resetClient = new AuthorizedClient(session.nostrClient, this.apiBase);
      await resetClient.post(
        `${this.apiBase}/api/v1/users/username/reset-password`,
        {
          username: this.forgotUsername,
          challenge: this.forgotChallenge,
          signed_event: this.forgotSignedChallenge,
          new_auth_key: credentials.authKey,
          new_encrypted_nsec: session.nostrClient.sealForLogin(credentials),
        },
      );

      const resetNpub = await session.nostrClient.getPublicKey?.().catch(() => null);
      // The recovery key only proved ownership; free it and log in again with the new password.
      resetUnusedNostrClient();

      closeModal(document.getElementById("forgotPasswordModal"));
      resetLoginModal();
      openModal(document.getElementById("loginModal"));

      const hasDriveBackup =
        (typeof getDriveBackupReminder === "function" &&
          Boolean(resetNpub && getDriveBackupReminder(resetNpub))) ||
        (typeof hasAnyDriveBackupReminder === "function" && hasAnyDriveBackupReminder());
      if (hasDriveBackup) {
        document.getElementById("drivePasswordChangeNotice")?.classList.remove("is-hidden");
      }

      const loginError = document.querySelector("#usernameLoginError");
      if (loginError) {
        loginError.textContent = "Password reset successful. Please log in.";
        loginError.classList?.remove?.("is-danger");
        loginError.classList?.add?.("is-success");
      }
    } catch (error) {
      console.error("Forgot password step 3 failed:", error);
      if (errorElement)
        errorElement.textContent =
          error.message || "Password reset failed. Please try again.";
    } finally {
      credentials?.free();
      setButtonBusy(button, false);
    }
  }

  async performRegistration(
    lightningAddress,
    {
      buttonId = "extensionRegisterButton",
      avatarName = "registerExtensionAvatar",
      readProfile = true,
    } = {},
  ) {
    const wallet = session.wasm.DlcWallet.create(session.nostrClient, this.network);
    try {
      const payload = await wallet.encryptedBackup();
      // This account has no username to be known by, so it arrives with the name
      // its own Nostr profile carries, when the profile relays hold one. A null
      // leaves it showing as its npub until it picks a leaderboard name.
      const displayName = readProfile
        ? await readSignupProfileName(await session.nostrClient.getPublicKeyHex())
        : null;
      const response = await sendWithSignupPow(
        document.getElementById(buttonId),
        (proof) =>
          this.authorizedClient.post(`${this.apiBase}/api/v1/users/register`, {
            ...payload,
            lightning_address: lightningAddress,
            ...(displayName ? { display_name: displayName } : {}),
            avatar: pickedAvatar(avatarName),
            ...proof,
          }),
      );
      if (!response.ok) throw new Error("Registration failed");
    } finally {
      // performLogin loads the wallet back from the stored backup.
      wallet.free();
    }
  }

  async performLogin() {
    await this.loadWallet();
    this.onLoginSuccess();
  }

  async loadWallet() {
    const response = await this.authorizedClient.post(
      `${this.apiBase}/api/v1/users/login`,
    );

    if (response.status === 401 || response.status === 403)
      throw new Error("UNAUTHORIZED");
    if (!response.ok) throw new Error("Log-in failed");

    const { encrypted_bitcoin_private_key, network, account } = await response.json();
    if (this.network !== network) {
      throw new Error(
        `Invalid network, coordinator ${this.network} doesn't match wallet ${network}`,
      );
    }

    session.dlcWallet = await session.wasm.DlcWallet.load(
      session.nostrClient,
      network,
      encrypted_bitcoin_private_key,
    );
    session.requiresRecoveryKeySave = Boolean(account?.requires_recovery_key_save);
    showAccount(account);
  }

  // Logs out here and in this site's other tabs. A logout another tab sent
  // has already forgotten the remembered login.
  // The record is gone before the page shows the logout, so a reload right
  // after cannot log back in.
  async handleLogout({ fromOtherTab = false } = {}) {
    if (!fromOtherTab) {
      await forgetLogin().catch((error) => console.warn("Could not forget the login:", error));
      sessionChannel?.postMessage("logout");
    }
    // free() drops the WASM objects, which erases the keys they hold.
    session.dlcWallet?.free();
    session.dlcWallet = null;
    session.nostrClient?.free();
    session.nostrClient = new session.wasm.NostrClientWrapper();
    session.requiresRecoveryKeySave = false;
    this.pendingPasskeyRegistration = null;
    resetShowRecoveryKeyModal();

    document.getElementById("authButtons")?.classList.remove("is-hidden");
    document.getElementById("logoutContainer")?.classList.add("is-hidden");
    showAccount(null);

    const usernameInput = document.getElementById("loginUsername");
    if (usernameInput) usernameInput.value = "";
    const passwordInput = document.getElementById("loginPassword");
    if (passwordInput) passwordInput.value = "";

    setOwnerTag(null);
    document.body.dispatchEvent(new CustomEvent("fw:logout"));
    // Leave any account page: its content belongs to the old session.
    document.querySelector('[hx-get="/competitions"]')?.click();
  }

  // `remember` is false for a login restored from the remembered one.
  onLoginSuccess({ remember = true } = {}) {
    window.fdcMark?.(remember ? "login_ok" : "session_restored");
    if (remember) this.rememberSigner();
    document.getElementById("authButtons")?.classList.add("is-hidden");
    document.getElementById("logoutContainer")?.classList.remove("is-hidden");
    closeAllModals();
    showKeymeldTrust();
    // Pages waiting on a login (account pages, the entry form's payout
    // line) reload themselves on this event, now signed.
    document.body.dispatchEvent(new CustomEvent("fw:login"));
    session.nostrClient
      ?.getPublicKey?.()
      .then((npub) => {
        setOwnerTag(npub);
        this.maybeShowDriveBackupReminder(npub);
      })
      .catch(() => {});
  }

  maybeShowDriveBackupReminder(npub) {
    if (
      typeof isDriveBackupReminderDue !== "function" ||
      !isDriveBackupReminderDue(npub)
    ) {
      return;
    }
    this.driveReminderNpub = npub;
    const modal = document.getElementById("drivePassphraseReminderModal");
    if (modal) openModal(modal);
  }

  async handleDriveReminderCheck() {
    const input = document.getElementById("driveReminderPassphrase");
    const errEl = document.getElementById("driveReminderError");
    const statusEl = document.getElementById("driveReminderStatus");
    const btn = document.getElementById("driveReminderCheckButton");
    if (errEl) errEl.textContent = "";
    if (statusEl) statusEl.textContent = "";
    const passphrase = input?.value || "";
    if (!passphrase) {
      if (errEl) errEl.textContent = "Please enter your backup passphrase.";
      return;
    }
    const npub =
      this.driveReminderNpub ||
      (await session.nostrClient?.getPublicKey?.().catch(() => null));
    const entry =
      typeof getDriveBackupReminder === "function" ? getDriveBackupReminder(npub) : null;
    if (!entry?.verifier) {
      closeModal(document.getElementById("drivePassphraseReminderModal"));
      return;
    }
    if (btn) {
      btn.disabled = true;
      btn.classList.add("is-loading");
    }
    try {
      const ok = await verifyLocalPassphrase(passphrase, entry.verifier);
      if (input) input.value = "";
      if (ok) {
        markDriveBackupReminderChecked(npub);
        if (statusEl) {
          statusEl.textContent =
            "Passphrase confirmed! Checked locally with no server request.";
        }
      } else if (errEl) {
        errEl.textContent =
          "That passphrase does not match your backup. Try again or make a new backup below.";
      }
    } catch (error) {
      if (errEl) {
        errEl.textContent = error?.message || "Could not verify backup passphrase.";
      }
    } finally {
      if (btn) {
        btn.disabled = false;
        btn.classList.remove("is-loading");
      }
    }
  }

  handleDriveReminderForgot() {
    closeModal(document.getElementById("drivePassphraseReminderModal"));
    const showKeyBtn = document.getElementById("showRecoveryKeyButton");
    if (showKeyBtn?.dataset?.username) {
      this.openShowRecoveryKeyModal(showKeyBtn.dataset.username);
      return;
    }
    // Navigate to the Wallet page where "Show my recovery key" lives.
    document.querySelector('[hx-get="/payouts"]')?.click();
  }

  // Keeps this login for reloads and other tabs, then tells those tabs.
  async rememberSigner() {
    let nsec = null;
    try {
      nsec = session.nostrClient.recoveryKey();
    } catch (_) {
      // An extension signs; it keeps the key.
    }
    try {
      await rememberLogin(nsec);
      sessionChannel?.postMessage("login");
    } catch (error) {
      // Private windows may refuse storage; the login still works in this tab.
      console.warn("Could not remember the login:", error);
    }
  }

  // Logs back in with the remembered login, if there is one. Resolves to
  // whether someone is logged in. Concurrent calls share one attempt.
  restoreLogin() {
    loginRestoring ??= this.loginFromRemembered().finally(() => {
      loginRestoring = null;
    });
    return loginRestoring;
  }

  async loginFromRemembered() {
    if (isLoggedIn()) return true;
    let remembered;
    try {
      remembered = await recallLogin();
    } catch (error) {
      console.warn("Could not read the remembered login:", error);
      return false;
    }
    if (!remembered) return false;
    try {
      await initWasm();
      if (remembered.kind === "key") {
        session.nostrClient.initialize(session.wasm.SignerType.PrivateKey, remembered.nsec);
      } else {
        if (!(await nostrExtensionReady())) throw new Error("No NIP-07 extension");
        await session.nostrClient.initialize(session.wasm.SignerType.NIP07, null);
      }
      this.authorizedClient = new AuthorizedClient(session.nostrClient, this.apiBase);
      await this.loadWallet();
      this.onLoginSuccess({ remember: false });
      return true;
    } catch (error) {
      console.warn("Could not restore the remembered login:", error);
      // The server no longer knows this key: forget it rather than retry.
      if (error.message === "UNAUTHORIZED") forgetLogin().catch(() => {});
      if (session.wasm) {
        session.nostrClient?.free();
        session.nostrClient = new session.wasm.NostrClientWrapper();
      }
      return false;
    }
  }

  // Logins and logouts in this site's other tabs apply here too.
  followOtherTabs() {
    sessionChannel?.addEventListener("message", (event) => {
      if (event.data === "logout" && isLoggedIn()) this.handleLogout({ fromOtherTab: true });
      if (event.data === "login" && !isLoggedIn()) this.restoreLogin();
    });
  }

  switchLoginTab(tab) {
    document
      .querySelectorAll("#loginModal .tabs li")
      .forEach((t) => this.updateAuthTab(t, t === tab));

    const target = tab.dataset.target;
    document
      .getElementById("usernameLogin")
      ?.classList.toggle("is-hidden", target !== "usernameLogin");
    document
      .getElementById("passkeyLogin")
      ?.classList.toggle("is-hidden", target !== "passkeyLogin");
    document
      .getElementById("extensionLogin")
      ?.classList.toggle("is-hidden", target !== "extensionLogin");
  }

  switchRegisterTab(tab) {
    // Changing signers invalidates a prepared signup. Keep the typed fields,
    // but require a fresh key/recovery step before submitting with a password.
    if (!tab.classList.contains("is-active")) {
      this.pendingRegistration = null;
      this.recoveryKeySavedAction = false;
      clearRecoveryKeyControls("username", "usernameNsecDisplay");
      const saved = document.getElementById("usernameNsecSavedCheckbox");
      if (saved) saved.checked = false;
      this.updateStep2CompleteButton();
      document.getElementById("usernameRegisterStep1")?.classList.remove("is-hidden");
      document.getElementById("usernameRegisterStep2")?.classList.add("is-hidden");
      document.getElementById("extensionSatchelSetup")?.classList.add("is-hidden");
      const choice = document.getElementById("extensionLightningAddressSource");
      if (choice) updateSignupWalletChoice(choice);
    }
    document
      .querySelectorAll("#registerModal .tabs li")
      .forEach((t) => this.updateAuthTab(t, t === tab));

    const target = tab.dataset.target;
    document
      .getElementById("registerUsername")
      ?.classList.toggle("is-hidden", target !== "registerUsername");
    document
      .getElementById("registerPasskey")
      ?.classList.toggle("is-hidden", target !== "registerPasskey");
    document
      .getElementById("registerExtension")
      ?.classList.toggle("is-hidden", target !== "registerExtension");
  }

  updateAuthTab(tab, selected) {
    tab.classList.toggle("is-active", selected);
    const button = tab.querySelector('[role="tab"]');
    if (!button) return;
    button.setAttribute("aria-selected", String(selected));
    button.tabIndex = selected ? 0 : -1;
  }
}

function signupUsesSatchel(id) {
  return document.getElementById(`${id}Source`)?.value === "satchel";
}

function updateSignupWalletChoice(choice) {
  const id = choice.dataset.walletChoice;
  const satchel = choice.value === "satchel";
  document.getElementById(`${id}Fields`)?.classList.toggle("is-hidden", satchel);
  document.getElementById(`${id}Help`)?.classList.toggle("is-hidden", !satchel);
  if (id === "extensionLightningAddress") {
    document.getElementById("extensionSatchelSetup")?.classList.add("is-hidden");
    const button = document.getElementById("extensionRegisterButton");
    if (button) button.textContent = satchel ? "Connect extension to continue" : "Register with Extension";
  }
}

async function signupSatchelAddress() {
  let address;
  try {
    address = await satchelAddress(satchelOrigin(), session.nostrClient);
  } catch {
    throw new Error("Could not check your Satchel wallet. Keep this tab open and try again.");
  }
  if (!address) {
    throw new Error("Open Satchel and finish creating your wallet, then return here and finish signup.");
  }
  address = normalizeLightningAddress(address);
  if (validateLightningAddress(address)) {
    throw new Error("Satchel did not return a valid Lightning Address. Try again.");
  }
  return address;
}


/**
 * Lightning Addresses are case-insensitive; the server stores them lowercase.
 */
function normalizeLightningAddress(value) {
  return (value ?? "").trim().toLowerCase();
}

/**
 * Client-side shape check for a LUD-16 address (user@domain). The server
 * also resolves the address, so this only catches obvious typos early.
 */
function validateLightningAddress(address) {
  if (!address) {
    return "Please enter the Lightning Address your winnings should be paid to";
  }
  if (!/^[a-z0-9.+_-]{1,64}@([a-z0-9-]{1,63}\.)+[a-z]{2,63}$/.test(address)) {
    return "Lightning Address must look like you@wallet.com";
  }
  return null;
}
