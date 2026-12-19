class Payouts {
  constructor(coordinator_url, oracle_url) {
    this.coordinator_url = coordinator_url;
    this.oracle_url = oracle_url;
  }

  // Signed by whoever is logged in now: the wallet loads after this object
  // exists, and logging out and in again replaces the signer.
  get client() {
    return new AuthorizedClient(session.nostrClient, this.coordinator_url);
  }

  // The player's entries in one competition that are owed a payout. The
  // competition's own record has the signed contract a payout signs over;
  // the competition list leaves it out.
  async getPayableEntries(competitionId) {
    const [entries, competition] = await Promise.all([
      this.getUserEntries(),
      this.getCompetition(competitionId),
    ]);

    const payableEntries = await Promise.all(
      entries
        // A failed attempt can retain its invoice. The signed authorization
        // endpoint decides whether a replacement is still permitted.
        .filter((entry) => !entry.paid_out_at && entry.event_id === competitionId)
        .map((entry) => this.checkEntryPayout(entry, [competition])),
    );

    return payableEntries.filter(Boolean);
  }

  // A contract whose expiry transaction settled it, with no attestation: every player
  // is owed their share of the expiry outcome, the refund.
  isExpiryRefund(competition) {
    return !competition?.attestation && !!competition?.expiry_broadcasted_at;
  }

  async checkEntryPayout(entry, competitions) {
    const competition = competitions.find((c) => c.id === entry.event_id);
    if (!competition) return null;
    if (!this.isExpiryRefund(competition)) {
      if (!competition.attestation) return null;
      const oracleEvent = await this.getOracleEvent(entry.event_id);
      if (
        !oracleEvent?.attestation ||
        oracleEvent.attestation !== competition.attestation
      )
        return null;
    }

    const playerIndex = competition.contract_parameters.players.findIndex(
      (player) => player.pubkey === entry.ephemeral_pubkey,
    );
    if (playerIndex === -1) return null;

    const outcomeKey = this.getCurrentOutcome(competition);
    if (!outcomeKey) return null;

    const outcomeWeights =
      competition.contract_parameters.outcome_payouts[outcomeKey];
    if (!outcomeWeights) return null;

    const weights = Object.entries(outcomeWeights);
    const funding = competition.contract_parameters.funding_value;
    if (!Number.isSafeInteger(funding) || funding <= 0 || !weights.length ||
        weights.some(([index, weight]) => !/^(0|[1-9]\d*)$/.test(index) ||
          Number(index) >= competition.contract_parameters.players.length ||
          !Number.isSafeInteger(weight) || weight <= 0)) return null;
    const totalWeight = weights.reduce((sum, [, weight]) => sum + BigInt(weight), 0n);
    const playerWeight = outcomeWeights[playerIndex] || 0;
    if (playerWeight <= 0) return null;

    // Match the server: integer sats from the signed contract's funding value.
    const payoutAmount = Number(BigInt(funding) * BigInt(playerWeight) / totalWeight);
    if (payoutAmount <= 0) return null;

    return {
      entry,
      competition,
      payout_amount: payoutAmount,
      weight: playerWeight,
      total_weight: Number(totalWeight),
    };
  }

  async getUserEntries() {
    const response = await this.client.get(
      `${this.coordinator_url}/api/v1/entries`,
    );
    if (!response.ok)
      throw new Error(`Failed to get entries: ${response.status}`);
    return response.json();
  }

  async getCompetition(competitionId) {
    const response = await this.client.get(
      `${this.coordinator_url}/api/v1/competitions/${competitionId}`,
    );
    if (!response.ok)
      throw new Error(`Failed to get competition: ${response.status}`);
    return response.json();
  }

  async getOracleEvent(event_id) {
    const response = await fetch(
      `${this.oracle_url}/oracle/events/${event_id}`,
    );
    if (!response.ok)
      throw new Error(`Failed to get oracle event: ${response.status}`);
    return response.json();
  }

  getCurrentOutcome(competition) {
    if (this.isExpiryRefund(competition)) return "exp";
    if (!competition.attestation || !competition.event_announcement)
      return null;

    try {
      return session.wasm.DlcWallet.currentOutcome(
        competition.attestation,
        competition.event_announcement,
      );
    } catch (error) {
      console.error("Failed to determine current outcome:", error);
      return null;
    }
  }

  async submitPayout(competitionId, entry, invoice, payoutAmount, competition, isActive = () => true) {
    if (!isActive()) throw new Error("Payout request cancelled");
    if (!invoice) throw new Error("Please enter a Lightning invoice");
    const endpoint = `${this.coordinator_url}/api/v1/competitions/${competitionId}/entries/${entry.id}/payout-authorization`;
    let response;
    try {
      response = await this.client.get(endpoint, { isActive });
    } catch (error) {
      if (error.response?.status === 404) {
        throw new Error("This entry has no verified payout authorization. Use the explicit Legacy recovery action only for old entries; this payout action will not release entry secrets.");
      }
      throw error;
    }
    const context = await response.json();
    if (!isActive()) throw new Error("Payout request cancelled");
    if (!context.allow_invoice_fallback) throw new Error("Invoice fallback was not authorized for this entry");
    if (context.entry_id !== entry.id || context.competition_id !== competitionId ||
        context.user_id !== entry.ticket_id) {
      throw new Error("Payout authorization belongs to another entry");
    }
    if (!Number.isSafeInteger(context.amount_msat) || context.amount_msat <= 0 || context.amount_msat % 1000 !== 0) {
      throw new Error("Invalid payout amount");
    }
    if (context.amount_msat / 1000 !== payoutAmount) throw new Error("The payout amount changed; refresh this page before authorizing it");
    this.validateInvoice(invoice, payoutAmount);
    if (!competition?.contract_parameters || !competition.funding_outpoint || !competition.signed_contract?.signatures || (!competition.attestation && !this.isExpiryRefund(competition))) {
      throw new Error("The completed payout contract is unavailable");
    }
    const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(invoice));
    if (!isActive()) throw new Error("Payout request cancelled");
    const invoiceDigest = [...new Uint8Array(digest)].map((byte) => byte.toString(16).padStart(2, "0")).join("");
    const authorization = session.dlcWallet.authorizePayoutInvoice(JSON.stringify({
      entry_id: entry.id,
      competition_id: competitionId,
      expected_pubkey: entry.ephemeral_pubkey,
      invoice,
      context: {
        keygen_session_id: context.keygen_session_id,
        user_id: context.user_id,
        competition_id: competitionId,
        entry_id: entry.id,
        contract_digest: context.contract_digest,
        amount_msat: context.amount_msat,
        claim_id: crypto.randomUUID(),
        invoice_digest: invoiceDigest,
        expires_at: Math.floor(Date.now() / 1000) + 300,
      },
      contract: {
        contract_parameters: competition.contract_parameters,
        funding_outpoint: competition.funding_outpoint,
      },
      signatures: competition.signed_contract.signatures,
      attestation: competition.attestation || null,
    }));
    // The exact invoice and entry-key signature are sufficient. The wallet
    // never exports its key or DLC preimage to this browser payout path.
    await this.client.post(endpoint, { invoice, authorization }, { isActive });
  }

  async submitLegacyPayout(competitionId, entry, invoice, payoutAmount, explicitConsent, isActive = () => true) {
    if (!isActive()) throw new Error("Payout request cancelled");
    if (explicitConsent !== true) throw new Error("Legacy recovery requires explicit consent to release entry secrets before payment");
    const endpoint = `${this.coordinator_url}/api/v1/competitions/${competitionId}/entries/${entry.id}`;
    try {
      await this.client.get(`${endpoint}/payout-authorization`, { isActive });
      throw new Error("This entry uses escrow payouts; use the signed invoice payout instead");
    } catch (error) {
      if (error.response?.status !== 404) throw error;
    }
    if (!isActive()) throw new Error("Payout request cancelled");
    this.validateInvoice(invoice, payoutAmount);
    const release = session.dlcWallet.payoutRelease(entry.id, entry.ephemeral_pubkey);
    await this.client.post(`${endpoint}/payout`, {
      ticket_id: entry.ticket_id,
      payout_preimage: release.payout_preimage,
      ephemeral_private_key: release.ephemeral_private_key,
      ln_invoice: invoice,
    }, { isActive });
  }

  async saveDisplayName(name) {
    const response = await this.client.post(
      `${this.coordinator_url}/api/v1/users/display-name`,
      { display_name: name },
    );
    return response.json();
  }

  async saveAvatar(avatar) {
    const response = await this.client.post(
      `${this.coordinator_url}/api/v1/users/avatar`,
      { avatar },
    );
    return response.json();
  }

  async saveLightningAddress(address) {
    const response = await this.client.post(
      `${this.coordinator_url}/api/v1/users/lightning-address`,
      { lightning_address: address },
    );
    return response.json();
  }

  // The wallet decodes the invoice: exact amount, this network, not expired.
  validateInvoice(invoice, expectedAmount) {
    try {
      session.dlcWallet.validateInvoice(invoice, expectedAmount);
    } catch (error) {
      // The wallet's message already starts "Invalid invoice: ". WASM throws
      // plain strings, which have no message property.
      throw new Error(error?.message ?? String(error));
    }
  }
}

// Payout state for the modal
let currentPayoutData = null;
let payoutsInstance = null;
let payoutSubmissionPending = false;

/**
 * Initialize payouts instance
 */
function initPayouts(coordinatorUrl, oracleUrl) {
  payoutsInstance = new Payouts(coordinatorUrl, oracleUrl);
}

/**
 * Open the payout modal when user clicks "Submit Invoice" button
 */
function openPayoutModal(button) {
  const entryId = button.dataset.entryId;
  const competitionId = button.dataset.competitionId;
  const payoutAmount = parseInt(button.dataset.payoutAmount, 10);

  currentPayoutData = {
    entryId,
    competitionId,
    payoutAmount,
    legacy: button.dataset.legacy === "true",
  };

  // Clear previous state
  const invoiceInput = document.getElementById("lightningInvoice");
  const errorDiv = document.getElementById("payoutModalError");
  if (invoiceInput) invoiceInput.value = "";
  const summary = document.getElementById("payoutAmountSummary");
  if (summary) summary.textContent = `Create an invoice for exactly ${payoutAmount.toLocaleString("en-US")} sats.`;
  if (errorDiv) {
    errorDiv.textContent = "";
    errorDiv.classList.add("is-hidden");
  }

  let warning = document.getElementById("legacyPayoutWarning");
  if (!warning) {
    warning = document.createElement("label");
    warning.id = "legacyPayoutWarning";
    warning.className = "checkbox notification is-warning";
    const approval = document.createElement("input");
    approval.type = "checkbox";
    approval.id = "legacyPayoutApproved";
    warning.appendChild(approval);
    warning.appendChild(document.createTextNode(" I confirm this is a legacy entry. Recovery sends its private key and payout preimage before payment; payment is not guaranteed."));
    errorDiv?.parentNode.insertBefore(warning, errorDiv);
  }
  warning.classList.toggle("is-hidden", !currentPayoutData.legacy);
  const legacyConsent = document.getElementById("legacyPayoutApproved");
  if (legacyConsent) legacyConsent.checked = false;

  // Open modal
  const modal = document.getElementById("payoutModal");
  openModal(modal, button);
  window.fdcMark?.("payout_modal_open");
}

/**
 * Handle payout invoice submission
 */
async function submitPayoutInvoice() {
  if (payoutSubmissionPending) return;
  const errorDiv = document.getElementById("payoutModalError");
  const submitBtn = document.getElementById("submitPayoutInvoice");
  const invoice = document.getElementById("lightningInvoice")?.value?.trim();

  if (!invoice) {
    errorDiv.textContent = "Please enter a Lightning invoice";
    errorDiv.classList.remove("is-hidden");
    return;
  }

  if (!currentPayoutData || !payoutsInstance) {
    errorDiv.textContent = "Payout data not available. Please try again.";
    errorDiv.classList.remove("is-hidden");
    return;
  }

  const payout = currentPayoutData;
  const isActive = () => currentPayoutData === payout &&
    document.getElementById("payoutModal")?.classList.contains("is-active");
  const legacyConsent = document.getElementById("legacyPayoutApproved")?.checked === true;
  if (payout.legacy && !legacyConsent) {
    errorDiv.textContent = "Confirm the legacy recovery warning before continuing.";
    errorDiv.classList.remove("is-hidden");
    return;
  }

  payoutSubmissionPending = true;
  window.fdcMark?.("payout_submit");
  submitBtn.disabled = true;
  submitBtn.classList.add("is-loading");
  errorDiv.classList.add("is-hidden");

  try {
    // Get payable entries to find the entry details
    const payableEntries = await payoutsInstance.getPayableEntries(payout.competitionId);
    // Closing or reopening while the lookup runs cancels this submission.
    if (!isActive()) return;
    const payableEntry = payableEntries.find(
      (p) => p.entry.id === payout.entryId && p.competition.id === payout.competitionId,
    );

    if (!payableEntry) {
      throw new Error("Entry not found or no longer eligible for payout");
    }

    if (payout.legacy) {
      await payoutsInstance.submitLegacyPayout(
        payout.competitionId, payableEntry.entry, invoice,
        payout.payoutAmount, legacyConsent, isActive,
      );
    } else {
      await payoutsInstance.submitPayout(
        payout.competitionId, payableEntry.entry, invoice,
        payout.payoutAmount, payableEntry.competition, isActive,
      );
    }

    window.fdcMark?.("payout_ok");
    // Success - close modal and refresh the page
    if (currentPayoutData === payout) closeModal(document.getElementById("payoutModal"));
    reloadPayouts();
  } catch (error) {
    window.fdcMark?.("payout_fail");
    if (isActive()) {
      errorDiv.textContent = error.message || "Failed to submit payout";
      errorDiv.classList.remove("is-hidden");
    }
  } finally {
    payoutSubmissionPending = false;
    submitBtn.disabled = false;
    submitBtn.classList.remove("is-loading");
  }
}

/**
 * The server's error message for a failed AuthorizedClient request.
 */
async function requestErrorMessage(error, fallback) {
  const data = await error.response?.json().catch(() => null);
  return data?.error || error.message || fallback;
}

// Loads the account page at `path` again: the Wallet, or the Profile after a name or avatar save.
function reloadPayouts(path = "/wallet") {
  const payoutsLink = document.querySelector(`[hx-get="${path}"]`);
  if (payoutsLink) {
    payoutsLink.click();
  } else {
    window.location.reload();
  }
}

function showPayoutsError(message) {
  const errorDiv = document.getElementById("payoutsError");
  if (!errorDiv) return;
  errorDiv.textContent = message;
  errorDiv.classList.toggle("is-hidden", !message);
}

function toggleLightningAddressForm() {
  const form = document.getElementById("lightningAddressForm");
  if (!form) return;
  const hidden = form.classList.toggle("is-hidden");
  const toggle = document.querySelector('[data-payout-action="edit-address"]');
  toggle?.setAttribute("aria-expanded", String(!hidden));
  if (hidden) toggle?.focus();
  else if (!touchScreen()) document.getElementById("payoutLightningAddress")?.focus();
}

// The leaderboard name: blank clears it, so the player is known by their username
// again, or by their short npub when the account has none. The server re-renders
// the panel, so the line above the field never goes stale.
async function saveDisplayName() {
  const errorElement = document.getElementById("displayNameError");
  const button = document.getElementById("saveDisplayName");
  const name = document.getElementById("displayNameInput")?.value.trim() ?? "";
  if (!payoutsInstance) {
    if (errorElement) errorElement.textContent = "Please log in again.";
    return;
  }
  if (errorElement) errorElement.textContent = "";
  button.disabled = true;
  button.classList.add("is-loading");
  try {
    showAccount((await payoutsInstance.saveDisplayName(name || null)).account);
    reloadPayouts("/profile");
  } catch (error) {
    console.error("Saving the leaderboard name failed:", error);
    if (errorElement)
      errorElement.textContent = await requestErrorMessage(error, "Failed to save your leaderboard name");
  } finally {
    button.disabled = false;
    button.classList.remove("is-loading");
  }
}

// "None" clears the avatar. The server re-renders the panel with the saved one checked.
async function saveAvatar() {
  const errorElement = document.getElementById("avatarError");
  const button = document.getElementById("saveAvatar");
  if (!payoutsInstance) {
    if (errorElement) errorElement.textContent = "Please log in again.";
    return;
  }
  if (errorElement) errorElement.textContent = "";
  button.disabled = true;
  button.classList.add("is-loading");
  try {
    showAccount((await payoutsInstance.saveAvatar(pickedAvatar("walletAvatar"))).account);
    reloadPayouts("/profile");
  } catch (error) {
    console.error("Saving the avatar failed:", error);
    if (errorElement)
      errorElement.textContent = await requestErrorMessage(error, "Failed to save your avatar");
  } finally {
    button.disabled = false;
    button.classList.remove("is-loading");
  }
}

async function saveLightningAddress() {
  const errorElement = document.getElementById("lightningAddressError");
  const button = document.getElementById("saveLightningAddress");
  const address = normalizeLightningAddress(
    document.getElementById("payoutLightningAddress")?.value,
  );
  const validationError = validateLightningAddress(address);
  if (validationError) {
    if (errorElement) errorElement.textContent = validationError;
    return;
  }
  if (!payoutsInstance) {
    if (errorElement) errorElement.textContent = "Please log in again.";
    return;
  }

  if (errorElement) errorElement.textContent = "";
  button.disabled = true;
  button.classList.add("is-loading");
  try {
    await payoutsInstance.saveLightningAddress(address);
    window.fdcMark?.("ln_address_ok");
    reloadPayouts();
  } catch (error) {
    window.fdcMark?.("ln_address_fail");
    console.error("Saving Lightning Address failed:", error);
    if (errorElement)
      errorElement.textContent = await requestErrorMessage(
        error,
        "Failed to save Lightning Address",
      );
  } finally {
    button.disabled = false;
    button.classList.remove("is-loading");
  }
}

// The recovery file needs the player's signature, so it is fetched here and
// handed to the browser as a download. Works from both the Wallet page and the
// post-ticket-payment prompt on an entry page.
async function downloadRecoveryFile() {
  const apiBase =
    payoutsInstance?.coordinator_url || document.body?.dataset?.apiBase || "";
  const client =
    payoutsInstance?.client ||
    (session?.nostrClient?.isSignerReady?.()
      ? new AuthorizedClient(session.nostrClient, apiBase)
      : null);
  if (!client) {
    showPayoutsError("Please log in again.");
    return;
  }
  try {
    const response = await client.get(`${apiBase}/api/v1/recovery/kit`);
    const disposition = response.headers.get("Content-Disposition") || "";
    const name = /filename="([^"]+)"/.exec(disposition)?.[1] || "coordinator-recovery.json";
    const url = URL.createObjectURL(await response.blob());
    const link = document.createElement("a");
    link.href = url;
    link.download = name;
    document.body.appendChild(link);
    link.click();
    link.remove();
    window.fdcMark?.("recovery_kit_ok");
    document.getElementById("recoveryBackupNotice")?.classList.add("is-hidden");
    const status = document.getElementById("recoveryFileStatus");
    if (status) {
      status.textContent = `Downloaded ${name}. Your recovery backup is up to date.`;
      status.classList.remove("is-hidden");
    }
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  } catch (error) {
    window.fdcMark?.("recovery_kit_fail");
    console.error("Recovery file download failed:", error);
    showPayoutsError(await requestErrorMessage(error, "Could not download the recovery file"));
  }
}

function recoveryClientAndBase() {
  const apiBase =
    payoutsInstance?.coordinator_url || document.body?.dataset?.apiBase || "";
  const client =
    payoutsInstance?.client ||
    (session?.nostrClient?.isSignerReady?.()
      ? new AuthorizedClient(session.nostrClient, apiBase)
      : null);
  return { apiBase, client };
}

function currentPlayerRecoveryRelayUrls() {
  const list = document.getElementById("playerRecoveryRelaysList");
  if (!list) return [];
  return Array.from(list.querySelectorAll("li[data-relay-url]"))
    .map((li) => li.dataset.relayUrl || "")
    .filter(Boolean);
}

function setPlayerRelaysFeedback({ status = "", error = "" }) {
  const statusEl = document.getElementById("playerRecoveryRelaysStatus");
  const errorEl = document.getElementById("playerRecoveryRelaysError");
  if (statusEl) {
    statusEl.textContent = status;
    statusEl.classList.toggle("is-hidden", !status);
  }
  if (errorEl) {
    errorEl.textContent = error;
  }
}

function formatRelayUnixTime(unixSecs) {
  if (!Number.isFinite(unixSecs)) return "";
  try {
    return new Date(unixSecs * 1000).toISOString();
  } catch (_) {
    return String(unixSecs);
  }
}

function renderPlayerRecoveryRelays(relays) {
  const list = document.getElementById("playerRecoveryRelaysList");
  if (!list) return;
  list.textContent = "";
  for (const relay of relays || []) {
    const li = document.createElement("li");
    li.className = "mb-2";
    li.dataset.relayUrl = relay.url;

    const row = document.createElement("div");
    row.className = "buttons are-small is-align-items-center mb-1";

    const code = document.createElement("code");
    code.className = "mr-2";
    code.textContent = relay.url;
    row.appendChild(code);

    const testBtn = document.createElement("button");
    testBtn.type = "button";
    testBtn.className = "button is-light is-small";
    testBtn.dataset.payoutAction = "test-recovery-relay";
    testBtn.dataset.relayUrl = relay.url;
    testBtn.textContent = "Test";
    row.appendChild(testBtn);

    const removeBtn = document.createElement("button");
    removeBtn.type = "button";
    removeBtn.className = "button is-light is-small";
    removeBtn.dataset.payoutAction = "remove-recovery-relay";
    removeBtn.dataset.relayUrl = relay.url;
    removeBtn.textContent = "Remove";
    row.appendChild(removeBtn);

    const statusP = document.createElement("p");
    statusP.className = "help recovery-relay-status";
    if (relay.last_error) {
      const span = document.createElement("span");
      span.className = "has-text-danger";
      span.textContent = `Refused: ${relay.last_error}`;
      statusP.appendChild(span);
      if (relay.last_accepted_at) {
        statusP.appendChild(
          document.createTextNode(
            ` (last accepted ${formatRelayUnixTime(relay.last_accepted_at)})`,
          ),
        );
      }
    } else if (relay.last_accepted_at) {
      const span = document.createElement("span");
      span.className = "has-text-success";
      span.textContent = `Last accepted ${formatRelayUnixTime(relay.last_accepted_at)}`;
      statusP.appendChild(span);
    } else {
      statusP.textContent = "Not tested yet";
    }

    li.appendChild(row);
    li.appendChild(statusP);
    list.appendChild(li);
  }
}

async function savePlayerRecoveryRelays(relays, successMessage) {
  const { apiBase, client } = recoveryClientAndBase();
  if (!client) {
    setPlayerRelaysFeedback({ error: "Please log in again." });
    return null;
  }
  const response = await client.put(`${apiBase}/api/v1/recovery/destinations`, {
    relays,
  });
  const data = await response.json();
  renderPlayerRecoveryRelays(data.relays || []);
  setPlayerRelaysFeedback({ status: successMessage || "Recovery relays saved." });
  return data;
}

async function addPlayerRecoveryRelay(button) {
  const input = document.getElementById("playerRecoveryRelayInput");
  const raw = (input?.value || "").trim();
  setPlayerRelaysFeedback({});
  if (!raw) {
    setPlayerRelaysFeedback({ error: "Enter a wss:// relay URL." });
    return;
  }
  if (!raw.toLowerCase().startsWith("wss://")) {
    setPlayerRelaysFeedback({ error: "Only wss:// relay URLs are allowed." });
    return;
  }
  const existing = currentPlayerRecoveryRelayUrls();
  const maxRelays = Number(
    document.getElementById("playerRecoveryRelays")?.dataset?.maxRelays || 3,
  );
  if (existing.length >= maxRelays && !existing.includes(raw)) {
    setPlayerRelaysFeedback({
      error: `You can add at most ${maxRelays} recovery relays.`,
    });
    return;
  }
  if (button) {
    button.disabled = true;
    button.classList.add("is-loading");
  }
  try {
    const next = existing.includes(raw) ? existing : [...existing, raw];
    await savePlayerRecoveryRelays(next, `Added ${raw}. Click Test to verify it.`);
    if (input) input.value = "";
  } catch (error) {
    setPlayerRelaysFeedback({
      error: await requestErrorMessage(error, "Could not add recovery relay"),
    });
  } finally {
    if (button) {
      button.disabled = false;
      button.classList.remove("is-loading");
    }
  }
}

async function removePlayerRecoveryRelay(url, button) {
  setPlayerRelaysFeedback({});
  const next = currentPlayerRecoveryRelayUrls().filter((item) => item !== url);
  if (button) {
    button.disabled = true;
    button.classList.add("is-loading");
  }
  try {
    await savePlayerRecoveryRelays(next, `Removed ${url}.`);
  } catch (error) {
    setPlayerRelaysFeedback({
      error: await requestErrorMessage(error, "Could not remove recovery relay"),
    });
  } finally {
    if (button) {
      button.disabled = false;
      button.classList.remove("is-loading");
    }
  }
}

async function testPlayerRecoveryRelay(url, button) {
  setPlayerRelaysFeedback({});
  const { apiBase, client } = recoveryClientAndBase();
  if (!client) {
    setPlayerRelaysFeedback({ error: "Please log in again." });
    return;
  }
  if (button) {
    button.disabled = true;
    button.classList.add("is-loading");
  }
  try {
    const testResp = await client.post(`${apiBase}/api/v1/recovery/destinations/test`, {
      url,
    });
    const result = await testResp.json();
    const listResp = await client.get(`${apiBase}/api/v1/recovery/destinations`);
    const listData = await listResp.json();
    renderPlayerRecoveryRelays(listData.relays || []);
    if (result.ok) {
      setPlayerRelaysFeedback({
        status: `${result.url} accepted and returned your encrypted wallet record.`,
      });
    } else {
      setPlayerRelaysFeedback({
        error: `${result.url} refused: ${result.last_error || "test failed"}`,
      });
    }
  } catch (error) {
    setPlayerRelaysFeedback({
      error: await requestErrorMessage(error, "Could not test recovery relay"),
    });
  } finally {
    if (button) {
      button.disabled = false;
      button.classList.remove("is-loading");
    }
  }
}

async function importNip65RecoveryRelays(button) {
  setPlayerRelaysFeedback({});
  if (typeof readPlayerNip65Relays !== "function") {
    setPlayerRelaysFeedback({ error: "Nostr relay lookup is unavailable." });
    return;
  }
  const pubkeyHex = session?.nostrClient?.getPublicKeyHex?.();
  if (!pubkeyHex) {
    setPlayerRelaysFeedback({ error: "Please log in again." });
    return;
  }
  const maxRelays = Number(
    document.getElementById("playerRecoveryRelays")?.dataset?.maxRelays || 3,
  );
  if (button) {
    button.disabled = true;
    button.classList.add("is-loading");
  }
  try {
    const found = await readPlayerNip65Relays(pubkeyHex);
    if (!found || found.length === 0) {
      setPlayerRelaysFeedback({
        error: "No wss:// relays were found in your NIP-65 (kind 10002) relay list.",
      });
      return;
    }
    const merged = [...currentPlayerRecoveryRelayUrls()];
    for (const url of found) {
      if (merged.length >= maxRelays) break;
      if (!merged.includes(url)) merged.push(url);
    }
    await savePlayerRecoveryRelays(
      merged,
      `Imported ${merged.length} relay(s) from your Nostr relay list.`,
    );
  } catch (error) {
    setPlayerRelaysFeedback({
      error: await requestErrorMessage(error, "Could not import your Nostr relays"),
    });
  } finally {
    if (button) {
      button.disabled = false;
      button.classList.remove("is-loading");
    }
  }
}

/**
 * Set up the payout dialog, and the payouts page's buttons. The page is
 * swapped in by htmx, so its buttons are handled by one listener here.
 */
function setupPayoutModal() {
  document
    .getElementById("submitPayoutInvoice")
    ?.addEventListener("click", submitPayoutInvoice);

  document
    .getElementById("cancelPayoutModal")
    ?.addEventListener("click", () => {
      closeModal(document.getElementById("payoutModal"));
    });

  document.addEventListener("click", (event) => {
    const button = event.target.closest?.("[data-payout-action]");
    if (!button) return;
    event.preventDefault();
    switch (button.dataset.payoutAction) {
      case "invoice":
        openPayoutModal(button);
        break;
      case "edit-address":
        toggleLightningAddressForm();
        break;
      case "save-address":
        saveLightningAddress();
        break;
      case "save-display-name":
        saveDisplayName();
        break;
      case "save-avatar":
        saveAvatar();
        break;
      case "recovery-file":
        downloadRecoveryFile();
        break;
      case "show-recovery-key": {
        const username =
          button.dataset.username ||
          document.getElementById("accountBadge")?.dataset?.username ||
          "";
        activeAuthManager?.openShowRecoveryKeyModal(username, button);
        break;
      }
      case "add-recovery-relay":
        addPlayerRecoveryRelay(button);
        break;
      case "remove-recovery-relay":
        removePlayerRecoveryRelay(button.dataset.relayUrl || "", button);
        break;
      case "test-recovery-relay":
        testPlayerRecoveryRelay(button.dataset.relayUrl || "", button);
        break;
      case "import-nip65-relays":
        importNip65RecoveryRelays(button);
        break;
    }
  });
}
