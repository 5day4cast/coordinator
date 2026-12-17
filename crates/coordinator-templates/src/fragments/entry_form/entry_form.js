// Paying for and submitting an entry. The form itself is server-rendered;
// this is the part that needs the WASM wallet: entry keys, the Keymeld
// registration, the ticket payment and the signed submission.

class Entry {
  constructor(coordinator_url, oracle_url, competition) {
    this.coordinator_url = coordinator_url;
    this.oracle_url = oracle_url;
    this.client = new AuthorizedClient(
      session.nostrClient,
      coordinator_url,
    );
    this.competition = competition;
    this.ticket = null;
    // Set while its invoice waits to be paid, and once it is.
    this.awaitingPayment = false;
    this.paid = false;
  }

  // `kept` is the entry an earlier ticket request carried (see keptEntry). It is used again
  // unless another account's wallet made it.
  async init(kept = null) {
    // The entry key is derived from the entry id, so every entry gets its own
    // key and no counter or entry ordering is involved.
    // An unpaid ticket the coordinator lists for this account (`kept` without a key) is the
    // account's own: its key is the one this wallet derives from its id.
    const reuse = kept && (kept.ephemeral_pubkey === undefined ||
      session.dlcWallet.entryRegistration(kept.id).ephemeral_pubkey === kept.ephemeral_pubkey);
    const id = reuse ? kept.id : session.wasm.DlcWallet.newEntryId();
    const { ephemeral_pubkey, payout_hash } =
      session.dlcWallet.entryRegistration(id);
    keepEntry(this.competition.id, { id, ephemeral_pubkey });

    this.entry = {
      id,
      competition_id: this.competition.id,
      submit: {},
      captain: null,
      payout_hash,
      ephemeral_pubkey,
    };
  }

  async handleTicketPayment(btc_pubkey) {
    if (
      session.requiresRecoveryKeySave &&
      typeof activeAuthManager?.ensureRecoveryKeySavedBeforeEntry === "function"
    ) {
      const saved = await activeAuthManager.ensureRecoveryKeySavedBeforeEntry();
      if (!saved) {
        throw new Error("Save your recovery key before paying for your first entry.");
      }
    }
    let response;
    try {
      response = await this.client.post(
        `${this.coordinator_url}/api/v1/competitions/${this.competition.id}/ticket`,
        { btc_pubkey, payout: this.payoutChoice },
      );
    } catch (error) {
      // If the server refuses because a passkey account hasn't saved its recovery key yet,
      // prompt the player to save it and retry once if they complete the backup.
      const body = await error.response?.clone?.().json().catch(() => null);
      if (
        body?.code === "recovery_key_not_saved" &&
        typeof activeAuthManager?.ensureRecoveryKeySavedBeforeEntry === "function"
      ) {
        session.requiresRecoveryKeySave = true;
        const saved = await activeAuthManager.ensureRecoveryKeySavedBeforeEntry();
        if (!saved) {
          throw new Error(
            body.error || "Save your recovery key before paying for your first entry.",
          );
        }
        try {
          response = await this.client.post(
            `${this.coordinator_url}/api/v1/competitions/${this.competition.id}/ticket`,
            { btc_pubkey, payout: this.payoutChoice },
          );
        } catch (retryError) {
          throw await requestFailure(retryError);
        }
      } else {
        // The coordinator says why it refused: already entered, entries closed, full.
        throw await requestFailure(error);
      }
    }

    const ticketData = await response.json();
    // Until the wallet accepts this ticket: one it refuses (other terms, a higher network fee)
    // would come back the same for this entry, so the next Pay starts a new entry.
    this.renew = true;
    this.ticket = {
      id: ticketData.ticket_id,
      payment_request: ticketData.payment_request,
      invoice_expires_at: ticketData.invoice_expires_at ?? null,
      keymeld_session_id: ticketData.keymeld_session_id,
      keymeld_enclave_public_key: ticketData.keymeld_enclave_public_key,
      keymeld_user_id: ticketData.keymeld_user_id,
      keymeld_registration: ticketData.keymeld_registration,
      // The invoice's QR code, drawn by the server as an SVG image.
      payment_request_qr: ticketData.payment_request_qr,
    };

    const assignment = this.ticket.keymeld_registration;
    if (this.payoutTerms?.quote.enabled && !assignment?.payout_policy) {
      throw new Error("The ticket omitted the approved payout escrow policy");
    }
    if (this.ticket.keymeld_session_id && !assignment) {
      throw new Error("The ticket is missing its authorized Keymeld registration context");
    }
    if (assignment && (assignment.user_id !== this.ticket.id ||
        assignment.session_id !== this.ticket.keymeld_session_id)) {
      throw new Error("The Keymeld registration belongs to another ticket or session");
    }
    // What the wallet checks the invoice and the escrow against: the price the form showed,
    // plus the network fee fixed on this ticket.
    this.ticketAmountSats = ticketTotalSats(ticketData, this.shownPrice);
    showNetworkFee(ticketData.network_fee_sats, this.ticketAmountSats);
    if (assignment?.payout_policy && this.payoutTerms.queued) {
      // A queued entry names no pool yet: the wallet checks its terms against the
      // oracle's reference event and key and what the form showed.
      this.preparedRegistration = await session.dlcWallet.keymeldQueuedRegistration(
        this.entry.id,
        JSON.stringify(assignment),
        JSON.stringify({
          competition_id: this.competition.id,
          lightning_address: this.payoutChoice.lightning_address,
          allow_invoice_fallback: this.payoutChoice.allow_invoice_fallback,
          release_entry_key_after_payment: this.payoutChoice.release_entry_key_after_payment,
          ticket_invoice: this.ticket.payment_request,
          ticket_amount_sats: this.ticketAmountSats,
          expected_relative_locktime_delta: this.payoutTerms.quote.relative_locktime_block_delta,
          max_fee_rate_sat_vb: this.payoutTerms.quote.max_fee_rate_sat_vb,
          ...this.payoutTerms.queued,
        }),
      );
    } else if (assignment?.payout_policy) {
      this.preparedRegistration = await session.dlcWallet.keymeldPayoutRegistration(
        this.entry.id,
        JSON.stringify(assignment),
        JSON.stringify({
          competition_id: this.competition.id,
          lightning_address: this.payoutChoice.lightning_address,
          allow_invoice_fallback: this.payoutChoice.allow_invoice_fallback,
          release_entry_key_after_payment: this.payoutChoice.release_entry_key_after_payment,
          ticket_invoice: this.ticket.payment_request,
          ticket_amount_sats: this.ticketAmountSats,
          expected_funding_sats: this.payoutTerms.competition.event_submission.total_competition_pool,
          expected_player_count: this.payoutTerms.competition.event_submission.total_allowed_entries,
          expected_winner_count: this.payoutTerms.competition.event_submission.number_of_places_win,
          expected_relative_locktime_delta: this.payoutTerms.quote.relative_locktime_block_delta,
          max_fee_rate_sat_vb: this.payoutTerms.quote.max_fee_rate_sat_vb,
          oracle_announcement: this.payoutTerms.oracle.event_announcement,
        }),
      );
    } else {
      if (this.payoutChoice.lightning_address) {
        throw new Error("Automatic payouts are unavailable for this competition. Choose invoice payout or another competition.");
      }
      this.preparedRegistration = assignment
        ? await session.dlcWallet.keymeldRegistration(this.entry.id, JSON.stringify(assignment))
        : null;
    }
    this.renew = false;
    // Ticket hash, wallet key and enclave trust are all checked before
    // exposing the invoice for payment. A failed check cannot leave a paid ticket.
    // The registration is sent before the invoice is shown, so a ticket paid
    // for but never entered can still be refunded.
    if (this.preparedRegistration) await this.sendRegistration();
    return this.showPaymentModal();
  }

  async sendRegistration() {
    const registration = this.preparedRegistration;
    const response = await this.client.post(
      `${this.coordinator_url}/api/v1/competitions/${this.competition.id}/tickets/${this.ticket.id}/registration`,
      {
        ephemeral_pubkey: this.entry.ephemeral_pubkey,
        encrypted_keymeld_private_key: registration.encrypted_private_key,
        keymeld_auth_pubkey: registration.auth_pubkey,
        keymeld_registration_context: registration.context,
        keymeld_escrow_policy: registration.escrow_policy ?? null,
      },
    );
    if (!response.ok)
      throw new Error(`Failed to register the ticket: ${response.status}`);
  }

  // Shows the invoice and waits for it to be paid. The ticket's status is an
  // htmx fragment, signed like the account pages, that polls every 2 s until
  // it is paid or fails (see ticket_status in mod.rs) and then says so with an
  // fw:ticket-paid or fw:ticket-failed event. Closing the dialog keeps it
  // polling, hidden, since a payment from a wallet may still arrive; the
  // coordinator fails an unpaid ticket after 10 minutes. `onDialogClosed`
  // hears the dialog close while the ticket is unpaid; `reopenPayment` shows
  // the same invoice again.
  async showPaymentModal() {
    const $modal = document.getElementById("ticketPaymentModal");
    const ticketId = this.ticket.id;
    $modal.dataset.ticketId = ticketId;
    const ownsModal = () => $modal.dataset.ticketId === ticketId;
    const $copyFeedback = document.getElementById("copyFeedback");
    const $error = document.getElementById("ticketPaymentError");
    const $qrContainer = document.getElementById("qrContainer");
    const $copyButton = document.getElementById("copyInvoiceButton");

    // The wallet draws the QR code from the invoice after checking that it
    // charges the ticket price on this network; an <img> of it can run nothing.
    const invoice = this.ticket.payment_request.trim();
    const $qrCode = document.createElement("img");
    $qrCode.id = "paymentQR";
    $qrCode.className = "payment-qr";
    $qrCode.width = 300;
    $qrCode.height = 300;
    $qrCode.alt = "QR code of the Lightning invoice";
    $qrCode.src = session.dlcWallet.invoiceQr(invoice, this.ticketAmountSats);
    $qrCode.draggable = false;
    // Tapping the code copies the invoice itself, not the image (which on
    // iOS would hand over the SVG data URL).
    const $qrButton = document.createElement("button");
    $qrButton.type = "button";
    $qrButton.className = "payment-qr-button";
    $qrButton.setAttribute("aria-label", "Copy the Lightning invoice");
    const $qrBadge = document.createElement("span");
    $qrBadge.className = "payment-qr-badge";
    $qrBadge.textContent = "Copy invoice";
    $qrButton.append($qrCode, $qrBadge);
    $qrContainer.replaceChildren($qrButton);

    // Deep links into wallet apps, set only after the invoice was checked above.
    document.getElementById("walletLinkLightning").href = `lightning:${invoice}`;
    document.getElementById("walletLinkZeus").href = `zeusln:lightning:${invoice}`;
    const mobile = supportsWalletApps();
    for (const id of ["walletLinkLightning", "walletLinkZeus"]) {
      document.getElementById(id).classList.toggle("is-hidden", !mobile);
    }
    // Cash App pays only mainnet invoices (lnbc…, but lnbcrt… is regtest):
    // https://docs.voltageapi.com/wallet-deep-linking
    const $cashApp = document.getElementById("walletLinkCashApp");
    const mainnet = /^lnbc(?!rt)/i.test(invoice);
    $cashApp.classList.toggle("is-hidden", !mobile || !mainnet);
    $cashApp.removeAttribute("href");
    if (mainnet) $cashApp.href = `https://cash.app/launch/lightning/${invoice}`;
    // Satchel, a test-network wallet, when this site offers it; shared/satchel.js signs the
    // player in there before it opens the invoice.
    const $satchel = document.getElementById("walletLinkSatchel");
    if ($satchel) {
      $satchel.dataset.satchelNext = `/launch/lightning/${encodeURIComponent(invoice)}`;
      $satchel.href = `${document.body.dataset.satchelUrl}${$satchel.dataset.satchelNext}`;
    }

    const mobileQuery = typeof matchMedia === "function"
      ? matchMedia("(max-width: 768px)")
      : null;
    const hasWalletLinks = mobile || Boolean($satchel);
    const paymentHint = () => {
      if (mobileQuery?.matches) {
        return hasWalletLinks
          ? "Open a wallet below, or copy the invoice"
          : "Copy the invoice to pay from your wallet";
      }
      return mobile
        ? "Tap the QR code to copy the invoice, or open a wallet below"
        : "Scan with your phone wallet, or click the QR code to copy the invoice";
    };
    const copyErrorHint = () => {
      if (mobileQuery?.matches) {
        return hasWalletLinks
          ? "Could not copy. Open a wallet below instead."
          : "Could not copy the invoice.";
      }
      return "Could not copy. Scan the QR code with your wallet instead.";
    };
    let copiedTimer = null;
    const syncHint = () => {
      if (!copiedTimer) $copyFeedback.textContent = paymentHint();
    };
    syncHint();
    mobileQuery?.addEventListener?.("change", syncHint);
    const copyInvoice = async () => {
      try {
        await navigator.clipboard.writeText(invoice);
      } catch (err) {
        // Older iOS Safari: copy from a hidden textarea instead. It goes in
        // the modal so focus stays inside the dialog.
        const $text = document.createElement("textarea");
        $text.value = invoice;
        $text.readOnly = true;
        $text.className = "payment-copy-buffer";
        $modal.append($text);
        $text.select();
        const copied = document.execCommand("copy");
        $text.remove();
        if (!copied) {
          console.error("Failed to copy:", err);
          $copyFeedback.textContent = copyErrorHint();
          return;
        }
      }
      $copyFeedback.textContent = "✓ Invoice copied";
      window.fdcMark?.("pay_copy");
      clearTimeout(copiedTimer);
      copiedTimer = setTimeout(() => {
        copiedTimer = null;
        if (ownsModal()) $copyFeedback.textContent = paymentHint();
      }, 2000);
    };
    $qrButton.onclick = copyInvoice;
    if ($copyButton) $copyButton.onclick = copyInvoice;
    // One all-in number; what it is made of is on the form only.
    this.renderInvoiceAmount();
    const stopCountdown = countDownTo(this.ticket.invoice_expires_at, document.getElementById("ticketPaymentExpiry"));

    const status = document.createElement("div");
    status.id = "paymentStatus";
    status.className = "mt-4";
    status.setAttribute("hx-get", `/competitions/${this.competition.id}/tickets/${this.ticket.id}/status`);
    status.setAttribute("hx-trigger", "every 2s");
    status.setAttribute("hx-swap", "outerHTML");
    status.textContent = "Waiting for payment...";
    document.getElementById("paymentStatus").replaceWith(status);
    window.htmx.process(status);
    $error.classList.add("is-hidden");
    this.awaitingPayment = true;
    openModal($modal);
    window.fdcMark?.("pay_shown");

    return new Promise((resolve, reject) => {
      let finished = false;
      // Closing (the backdrop, Esc, the close button) only hides the invoice.
      const closed = () => {
        if (ownsModal()) {
          window.fdcMark?.("pay_closed_unpaid");
          this.onDialogClosed?.();
        }
      };
      const finish = (error, { silent = false } = {}) => {
        if (finished) return;
        finished = true;
        this.abortPayment = null;
        stopCountdown();
        document.removeEventListener("fw:ticket-paid", paid);
        document.removeEventListener("fw:ticket-failed", failed);
        $modal.removeEventListener("fw:modal-closed", closed);
        mobileQuery?.removeEventListener?.("change", syncHint);
        clearTimeout(copiedTimer);
        clearTimeout(giveUp);
        this.awaitingPayment = false;
        if (ownsModal()) {
          clearPaymentModal($modal, $qrContainer);
        }
        if (error) {
          // The ticket expired or failed: the next Pay starts a new entry.
          this.renew = true;
          if (!silent) {
            const msg = String(error.message || "").toLowerCase();
            window.fdcMark?.(msg.includes("expir") || msg.includes("wasn't confirmed") ? "pay_expired" : "pay_fail");
            $error.textContent = error.message;
            $error.classList.remove("is-hidden");
          }
          reject(error);
        } else {
          this.paid = true;
          window.fdcMark?.("pay_ok");
          this.onPaid?.();
          resolve(true);
        }
      };
      this.abortPayment = () => {
        const err = new Error("Signed out");
        err.abortedByLogout = true;
        finish(err, { silent: true });
      };
      const paid = (event) => { if (event.detail?.ticket_id === ticketId) finish(); };
      const failed = (event) => {
        if (event.detail?.ticket_id === ticketId) {
          finish(new Error(event.detail.message || "The ticket payment failed"));
        }
      };
      // Only if the coordinator never answers: it fails an unpaid ticket after 10 minutes.
      const giveUp = setTimeout(
        () => finish(new Error("The payment wasn't confirmed; check your wallet, then try again")),
        15 * 60 * 1000,
      );
      document.addEventListener("fw:ticket-paid", paid);
      document.addEventListener("fw:ticket-failed", failed);
      $modal.addEventListener("fw:modal-closed", closed);
    });
  }

  // The invoice of the ticket already issued, shown again after its dialog was closed.
  renderInvoiceAmount() {
    const sats = document.createElement("strong");
    sats.textContent = formatSats(this.ticketAmountSats);
    const text = this.openingChoice
      ? " once for this season by Lightning. Round 1 · " + this.openingChoice.label + ". " + this.openingChoice.deadline
      : " by Lightning to enter this competition.";
    document.getElementById("ticketPaymentAmount").replaceChildren("Pay ", sats, text);
  }

  reopenPayment() {
    const modal = document.getElementById("ticketPaymentModal");
    if (modal?.dataset.ticketId === this.ticket.id) {
      this.renderInvoiceAmount();
      openModal(modal);
      window.fdcMark?.("pay_reopen");
    }
  }

  // Pays for the ticket, unless it is paid already, then enters the picks as they are now
  // (`this.entry.submit`, updated when Pay reopens the invoice).
  async submit() {
    try {
      if (!this.paid) await this.handleTicketPayment(this.entry.ephemeral_pubkey);
      const expectedObservations = this.buildExpectedObservations(this.entry.submit);

      const keymeldData = this.preparedRegistration;
      const encrypted_keymeld_private_key = keymeldData?.encrypted_private_key ?? null;
      const keymeld_auth_pubkey = keymeldData?.auth_pubkey ?? null;
      const keymeld_registration_context = keymeldData?.context ?? null;
      const keymeld_escrow_policy = keymeldData?.escrow_policy ?? null;

      const entry_body = {
        id: this.entry.id,
        ephemeral_pubkey: this.entry.ephemeral_pubkey,
        payout_hash: this.entry.payout_hash,
        event_id: this.competition.id,
        ticket_id: this.ticket.id,
        expected_observations: expectedObservations,
        ...(this.openingChoice ? { opening_pick: this.openingChoice.pick } : {}),
        ...(this.entry.captain ? { captain: this.entry.captain } : {}),
        encrypted_keymeld_private_key,
        keymeld_auth_pubkey,
        keymeld_registration_context,
        keymeld_escrow_policy,
      };

      let response;
      try {
        response = await this.client.post(`${this.coordinator_url}/api/v1/entries`, entry_body);
      } catch (error) {
        throw await requestFailure(error);
      }
      return await response.json();
    } catch (e) {
      console.error("Error submitting entry:", e);
      throw e;
    }
  }

  buildExpectedObservations(submit) {
    return Object.entries(submit).map(([station_id, choices]) => ({
      stations: station_id,
      ...Object.entries(choices).reduce((acc, [weather_type, selected_val]) => {
        acc[weather_type] = this.convertSelectVal(selected_val);
        return acc;
      }, {}),
    }));
  }

  convertSelectVal(raw_select) {
    const valueMap = {
      par: "Par",
      over: "Over",
      under: "Under",
      dry: "Dry",
      rain: "Rain",
      mix: "Mix",
      snow: "Snow",
    };
    if (!(raw_select in valueMap))
      throw new Error(`Invalid selection: ${raw_select}`);
    return valueMap[raw_select];
  }
}


// "Invoice expires in 12:34" in `element`, every second until `expiresAt` (RFC 3339) or until
// the returned function stops it. Nothing when the ticket carries no expiry.
function countDownTo(expiresAt, element) {
  const end = expiresAt ? Date.parse(expiresAt) : NaN;
  if (!element) return () => {};
  if (Number.isNaN(end)) {
    element.textContent = "";
    return () => {};
  }
  const tick = () => {
    const seconds = Math.max(0, Math.floor((end - Date.now()) / 1000));
    const hours = Math.floor(seconds / 3600);
    const minutes = Math.floor(seconds / 60) % 60;
    const clock = `${hours ? `${hours}:${String(minutes).padStart(2, "0")}` : minutes}:${String(seconds % 60).padStart(2, "0")}`;
    element.textContent = seconds > 0 ? `Invoice expires in ${clock}` : "Invoice expired";
  };
  tick();
  const timer = setInterval(tick, 1000);
  return () => clearInterval(timer);
}

// Picks by station from the form's checked radios, named `KPWM_temp_high`.
// A reading with no radio checked is skipped.
function collectPicks(form) {
  const picks = {};
  for (const input of form.querySelectorAll('input[type="radio"]:checked')) {
    const separator = input.name.indexOf("_");
    const stationId = input.name.slice(0, separator);
    const metric = input.name.slice(separator + 1);
    picks[stationId] ??= {};
    picks[stationId][metric] = input.value;
  }
  return picks;
}

// The starred 2× Captain pick (`{ target, metric }`), if set on a picked row.
function collectCaptain(form) {
  const active = form?.querySelector?.('.captain-toggle[aria-pressed="true"]');
  if (!active) return null;
  const target = active.dataset.captainTarget;
  const metric = active.dataset.captainMetric;
  if (!target || !metric) return null;
  const picks = collectPicks(form);
  if (!picks[target]?.[metric]) return null;
  return { target, metric };
}

function isShowdownForm(form) {
  return ["showdown", "showdown_adjusted"].includes(form?.dataset?.scoringRules);
}

function isStreakForm(form) {
  return form?.dataset?.scoringRules === "streak";
}

function toggleCaptain(button) {
  const form = button.closest("form");
  if (!form) return;
  const target = button.dataset.captainTarget;
  const metric = button.dataset.captainMetric;
  const wasActive = button.getAttribute("aria-pressed") === "true";
  for (const other of form.querySelectorAll(".captain-toggle")) {
    other.setAttribute("aria-pressed", "false");
    other.classList.remove("is-captain");
  }
  if (!wasActive) {
    // Only allow starring a row that already has a pick; otherwise send the user to pick it first.
    const picks = collectPicks(form);
    if (!picks[target]?.[metric]) {
      const row = button.closest(".pick-row");
      const firstRadio = row?.querySelector?.(`${PICK}:not(:disabled)`);
      firstRadio?.focus();
      return;
    }
    button.setAttribute("aria-pressed", "true");
    button.classList.add("is-captain");
  }
  showPicksLeft(form);
}

// Clear a Captain star if its row was unpicked.
function syncCaptainToPicks(form) {
  const active = form?.querySelector?.('.captain-toggle[aria-pressed="true"]');
  if (!active) return;
  const picks = collectPicks(form);
  if (!picks[active.dataset.captainTarget]?.[active.dataset.captainMetric]) {
    active.setAttribute("aria-pressed", "false");
    active.classList.remove("is-captain");
  }
}

// Pay while signed out: log in first. The wallet starts loading now, not
// when the form is shown.
function showLogin() {
  openModal(document.getElementById("loginModal"));
  loadWallet();
}

const TERMS_CHANGED = "This competition's terms changed since the form opened; go back to the competitions list and open it again";

// The competition, its payout terms and the oracle's announcement, fetched
// fresh for the wallet to check against what the form showed.
async function loadEntryTerms(form) {
  const base = document.body.dataset.apiBase || "";
  const oracleBase = document.body.dataset.oracleBase || "";
  const competitionId = form.dataset.competitionId;
  const [competitionResponse, quoteResponse] = await Promise.all([
    fetch(`${base}/api/v1/competitions/${competitionId}`),
    fetch(`${base}/api/v1/competitions/${competitionId}/payout-terms`),
  ]);
  if (!competitionResponse.ok || !quoteResponse.ok) {
    throw new Error("Payout terms are unavailable right now; try again in a moment");
  }
  const competition = await competitionResponse.json();
  const quote = await quoteResponse.json();
  const event = competition.event_submission;
  // A competition that doesn't say is a single one, and so is its form.
  const kind = competition.kind ?? "single";
  if (competition.id !== competitionId || !event ||
      kind !== (form.dataset.kind ?? "single") ||
      event.entry_fee !== Number(form.dataset.entryFee) ||
      ticketPriceSats(event) !== Number(form.dataset.ticketPrice) ||
      event.total_competition_pool !== Number(form.dataset.totalPool) ||
      event.number_of_places_win !== Number(form.dataset.winnerCount)) {
    throw new Error(TERMS_CHANGED);
  }
  if (kind === "queued") {
    return { competition, quote, oracle: null, queued: await loadQueueTerms(form, competition, quote) };
  }
  let oracle = null;
  if (quote.enabled) {
    const oracleResponse = await fetch(`${oracleBase}/oracle/events/${competitionId}`);
    if (!oracleResponse.ok) throw new Error("The oracle announcement is unavailable; no ticket payment has been requested");
    oracle = await oracleResponse.json();
    if (oracle.id !== competitionId || !oracle.event_announcement) throw new Error("The oracle returned a different event");
  }
  return { competition, quote, oracle };
}

// What a queued entry's terms are checked against: the entry fee and pool
// sizes the form shows, and the competition's reference event and the
// oracle's key, both straight from the oracle.
async function loadQueueTerms(form, competition, quote) {
  const oracleBase = document.body.dataset.oracleBase || "";
  const shown = {
    min_players: Number(form.dataset.poolMinPlayers),
    max_players: Number(form.dataset.poolMaxPlayers),
  };
  if (!Number.isSafeInteger(shown.min_players) || !Number.isSafeInteger(shown.max_players) ||
      competition.pool_rules?.min_players !== shown.min_players ||
      competition.pool_rules?.max_players !== shown.max_players) {
    throw new Error(TERMS_CHANGED);
  }
  // A queued entry is held in an escrow and paid out automatically.
  if (!quote.enabled) throw new Error("Entries to this competition are unavailable right now; no ticket payment has been requested");
  const [eventResponse, keyResponse] = await Promise.all([
    fetch(`${oracleBase}/oracle/events/${competition.id}`),
    fetch(`${oracleBase}/oracle/pubkey`),
  ]);
  if (!eventResponse.ok || !keyResponse.ok) {
    throw new Error("The oracle's terms are unavailable; no ticket payment has been requested");
  }
  // Kept as text, so the wallet reads each line exactly as the oracle wrote it.
  const referenceEvent = await eventResponse.text();
  const { key } = await keyResponse.json();
  if (typeof key !== "string") throw new Error("The oracle returned no public key");
  return {
    entry_fee_sats: Number(form.dataset.entryFee),
    pool_rules: shown,
    oracle_pubkey: key,
    reference_event: referenceEvent,
  };
}

// The Lightning Address on the player's account: where automatic payouts,
// and Arkade refunds, are sent. Throws rather than dropping automatic payouts.
async function loadPayoutAddress() {
  const base = document.body.dataset.apiBase || "";
  const client = new AuthorizedClient(session.nostrClient, base);
  let response;
  try {
    response = await client.post(`${base}/api/v1/users/login`);
  } catch (error) {
    response = error.response;
  }
  if (!response?.ok) {
    throw new Error("Your account's Lightning Address could not be loaded; try again in a moment");
  }
  const user = await response.json();
  return user.lightning_address || null;
}

// Messages for requests that never got an answer, or got a server error: things the
// player can act on, never a bare status.
const UNREACHABLE = "Couldn't reach the server, try again";
const SERVER_ERROR = "Something went wrong on the server; try again in a moment";

// A fetch that never reached the server: offline, or the server restarting. Browsers word
// it differently (Chrome and Brave, Firefox, Safari, Node).
function unreachable(detail) {
  return /Failed to fetch|NetworkError|Load failed|fetch failed/i.test(detail);
}

// What a failed coordinator request (AuthorizedClient's error, with its response) tells the
// player: the coordinator's own reason for a refusal; for a 503 (the oracle, the network fee
// estimate or a busy database), to try again in a moment.
async function requestFailure(error) {
  const response = error?.response;
  if (!response) return error;
  let data = null;
  try {
    data = await response.json();
  } catch {
    // No JSON body: a proxy's page, say.
  }
  const reason = typeof data?.error === "string" ? data.error : "";
  const sentence = reason && reason[0].toUpperCase() + reason.slice(1);
  if (response.status === 503) {
    if (!sentence) return new Error("The server is busy; try again in a moment");
    return new Error(/try again/i.test(sentence) ? sentence : `${sentence}; try again in a moment`);
  }
  // A proxy with nothing behind it, during a restart.
  if (response.status === 502 || response.status === 504) return new Error(UNREACHABLE);
  if (response.status >= 500) return new Error(SERVER_ERROR);
  return sentence ? new Error(sentence) : error;
}

// The Pay button while a request or the invoice is out. The form may have been loaded again
// since, so callers that run later look the button up then.
function setBusy(button, busy) {
  if (!button) return;
  button.disabled = busy;
  if (busy) button.classList.add("is-loading");
  else button.classList.remove("is-loading");
}

// Pay with nothing picked: say so above the picks, and take the player to the first one.
// Without the picks on the page (forecasts still loading), the message goes under Pay.
function askForPicks(form, errorMsg) {
  const message = document.getElementById("picksMessage") ?? errorMsg;
  const count = Number(form.dataset.maxValues);
  const rows = Number(form.dataset.pickRows) || count;
  const any = count < rows ? `, any ${count} of the ${rows} rows,` : "";
  message.textContent = `Make exactly ${count} ${count === 1 ? "pick" : "picks"}${any} before paying.`;
  message.classList.remove("hidden");
  const first = form.querySelector?.(`${PICK}:not(:disabled)`);
  first?.focus();
}

function hidePicksMessage() {
  document.getElementById("picksMessage")?.classList.add("hidden");
}

function showPicksLeft(form) {
  if (!document.getElementById("pickCount") || !form) return;
  syncCaptainToPicks(form);
  const need = parseInt(form.dataset.maxValues, 10) || 1;
  const made = Object.values(collectPicks(form)).reduce((n, station) => n + Object.keys(station).length, 0);
  const showdown = isShowdownForm(form);
  const captain = showdown ? collectCaptain(form) : null;
  const ready = made === need && (!showdown || Boolean(captain));
  // Pay looks unavailable until the picks (and Captain for Showdown) are set; a click still says what's missing.
  document.getElementById("submitEntry")?.setAttribute("aria-disabled", String(!ready));
  showEntryPanel(form, made, need, captain);
}

// The entry panel beside the picks: how many are made, a bar segment for each, and a line for
// each pick, "Afton, WY High · In range 34.1–37.1°F". A button's label reads its target, which
// for the middle pick needs its word.
function showEntryPanel(form, made, need, captain = null) {
  const count = document.getElementById("pickCount");
  if (count) count.textContent = `${made} of ${need}`;
  document.querySelectorAll("#pickMeter i").forEach((segment, index) => {
    segment.classList.toggle("is-made", index < made);
  });
  const summary = document.getElementById("pickSummary");
  if (!summary) return;
  const text = (root, selector) => root?.querySelector(selector)?.textContent.trim() ?? "";
  summary.replaceChildren(...[...form.querySelectorAll(`${PICK}:checked`)].map((input) => {
    const separator = input.name.indexOf("_");
    const stationId = input.name.slice(0, separator);
    const metric = input.name.slice(separator + 1);
    const isCaptain = Boolean(captain && captain.target === stationId && captain.metric === metric);
    const target = input.getAttribute("aria-label");
    const what = document.createElement("span");
    what.textContent = `${isCaptain ? "★ 2× " : ""}${text(input.closest(".station-picks"), ".station-city")} ${text(input.closest(".pick-row"), ".pick-label")}`;
    const pick = document.createElement("b");
    pick.className = `is-${input.value}`;
    pick.textContent = input.value === "par" ? `${text(input.closest(".pick-option"), ".pick-choice")} ${target}` : target;
    const line = document.createElement("li");
    if (isCaptain) line.className = "is-captain";
    line.append(what, pick);
    return line;
  }));
}

// The entry every ticket request for a competition carries, by competition id, until it is
// entered or its ticket expires, fails or is refused. The coordinator takes the entry id as the
// request's idempotency key: a request for the same entry gets the same ticket and invoice, so
// a retry after an answer that never came goes through. The tab keeps it as well, so a reload
// within the ticket's reservation asks for the same ticket.
const keptEntries = new Map();
const keptEntryKey = (competitionId) => `fw:entry:${competitionId}`;

function keptEntry(competitionId) {
  if (!keptEntries.has(competitionId)) {
    try {
      const kept = JSON.parse(sessionStorage.getItem(keptEntryKey(competitionId)));
      if (kept) keptEntries.set(competitionId, kept);
    } catch {
      // No session storage (a private window, say): kept for this page only.
    }
  }
  return keptEntries.get(competitionId) ?? null;
}

function keepEntry(competitionId, entry) {
  keptEntries.set(competitionId, entry);
  try {
    sessionStorage.setItem(keptEntryKey(competitionId), JSON.stringify(entry));
  } catch {}
}

function forgetEntry(competitionId) {
  keptEntries.delete(competitionId);
  try {
    sessionStorage.removeItem(keptEntryKey(competitionId));
  } catch {}
}

// The entry whose ticket was issued and which isn't entered yet. Pay picks it up again rather
// than asking for another ticket: its invoice while that is unpaid, the entry itself once paid.
let pendingEntry = null;
// Admission is synchronous: navigating while terms load must not start another ticket.
let submissionBusy = false;

// A narrow desktop window still cannot launch a phone's wallet app. iPadOS
// identifies as a Mac, but unlike a Mac it has a touchscreen.
function supportsWalletApps() {
  if (typeof navigator === "undefined") return false;
  return navigator.userAgentData?.mobile === true
    || /Android|iPhone|iPad|iPod/i.test(navigator.userAgent || "")
    || (/Macintosh/i.test(navigator.userAgent || "") && navigator.maxTouchPoints > 1);
}

function clearPaymentModal(modal, qrContainer) {
  const idle = document.createElement("div");
  idle.id = "paymentStatus";
  document.getElementById("paymentStatus")?.replaceWith(idle);
  qrContainer.replaceChildren();
  const copyButton = document.getElementById("copyInvoiceButton");
  if (copyButton) copyButton.onclick = null;
  document.querySelectorAll("#walletLinks a").forEach((a) => {
    a.removeAttribute("href");
    delete a.dataset.satchelNext;
  });
  closeModal(modal);
  delete modal.dataset.ticketId;
}

function currentPayButton(competitionId) {
  const form = document.getElementById("entryForm");
  return form?.dataset.competitionId === competitionId ? document.getElementById("submitEntry") : null;
}

// The paid ticket the form showed is done with: entered, or past the hour to finish it.
function clearPaidNotice() {
  const paidNotice = document.getElementById("entryPaid");
  if (paidNotice?.dataset.ticketId) {
    delete paidNotice.dataset.ticketId;
    paidNotice.replaceChildren?.();
  }
}

function showEntrySuccess(competitionId) {
  const button = currentPayButton(competitionId);
  if (!button) return;
  clearPaidNotice();
  document.getElementById("errorMessage")?.classList.add("hidden");
  document.getElementById("successMessage")?.classList.remove("hidden");
  const recoveryPrompt = document.getElementById("entryRecoveryPrompt");
  if (recoveryPrompt) {
    const recoveryOn = document.body?.dataset?.recoveryEnabled === "true";
    recoveryPrompt.classList.toggle("is-hidden", !recoveryOn);
    const showKeyBtn = document.getElementById("entryShowRecoveryKey");
    const username = document.getElementById("accountBadge")?.dataset?.username || "";
    if (showKeyBtn) {
      if (username) {
        showKeyBtn.dataset.username = username;
        showKeyBtn.classList.remove("is-hidden");
      } else {
        delete showKeyBtn.dataset.username;
        showKeyBtn.classList.add("is-hidden");
      }
    }
  }
  window.fdcMark?.("entry_done");
  button.textContent = "Entered";
  button.disabled = true;
  button.classList.remove("is-loading");
  button.classList.add("is-success");
}

function showEntryFailure(competitionId, message) {
  window.fdcMark?.("entry_fail");
  const button = currentPayButton(competitionId);
  if (!button) return;
  const error = document.getElementById("errorMessage");
  if (error) {
    error.textContent = message;
    error.classList.remove("hidden");
  }
  setBusy(button, false);
}

/**
 * Submit entry - handles the full flow:
 * 1. Collect picks from form
 * 2. Check the terms and payout address
 * 3. Request ticket (triggers payment)
 * 4. Submit entry after payment
 */
async function submitEntry() {
  const form = document.getElementById("entryForm");
  const competitionId = form.dataset.competitionId;
  const submitBtn = document.getElementById("submitEntry");
  const errorMsg = document.getElementById("errorMessage");
  const successMsg = document.getElementById("successMessage");

  errorMsg.classList.add("hidden");
  errorMsg.textContent = "";
  successMsg.classList.add("hidden");
  hidePicksMessage();

  // Streak is one real Round 1 choice, separate from single-game observations.
  const streak = isStreakForm(form);
  const opening = streak ? form.streakChoice : null;
  if (streak && !opening) {
    errorMsg.textContent = "Pick a forecast and a side for Round 1 before paying.";
    errorMsg.classList.remove("hidden");
    form.querySelector?.('input[name="streak-pick"]:not(:disabled)')?.focus();
    return;
  }
  const picks = streak ? {} : collectPicks(form);
  let choiceCount = 0;
  for (const stationPicks of Object.values(picks)) {
    choiceCount += Object.keys(stationPicks).length;
  }
  if (!streak && choiceCount === 0) {
    window.fdcMark?.("picks_incomplete");
    askForPicks(form, errorMsg);
    return;
  }
  const maxValues = parseInt(form.dataset.maxValues, 10) || 1;
  if (!streak && choiceCount !== maxValues) {
    window.fdcMark?.("picks_incomplete");
    errorMsg.textContent = `Make exactly ${maxValues} ${maxValues === 1 ? "pick" : "picks"}; you made ${choiceCount}.`;
    errorMsg.classList.remove("hidden");
    return;
  }
  const captain = isShowdownForm(form) ? collectCaptain(form) : null;
  if (isShowdownForm(form) && !captain) {
    window.fdcMark?.("picks_incomplete");
    errorMsg.textContent = "Star one of your picks as your 2× Captain before paying.";
    errorMsg.classList.remove("hidden");
    const firstPickedRow = form.querySelector?.(`${PICK}:checked`)?.closest?.(".pick-row");
    firstPickedRow?.querySelector?.(".captain-toggle")?.focus();
    return;
  }

  if (!isLoggedIn() || !session.nostrClient || !session.dlcWallet) {
    window.fdcMark?.("entry_auth_gate");
    showLogin();
    return;
  }
  if (typeof session.nostrClient.isSignerReady === "function" && !session.nostrClient.isSignerReady()) {
    window.fdcMark?.("entry_auth_gate");
    errorMsg.textContent = "Session expired. Please log in again.";
    errorMsg.classList.remove("hidden");
    showLogin();
    return;
  }

  if (opening && opening.signer !== session.nostrClient) {
    errorMsg.textContent = "Checking this account. Review your Round 1 pick and try again.";
    errorMsg.classList.remove("hidden");
    return;
  }

  // Never carry a pending entry or invoice across account switches.
  if (pendingEntry && pendingEntry.ownerWallet && pendingEntry.ownerWallet !== session.dlcWallet) {
    pendingEntry.abortPayment?.();
    pendingEntry = null;
  }
  // A ticket already issued for this competition: show its invoice again, with the picks as
  // they are now. The call that issued it still waits for the payment and enters the picks
  // once it arrives.
  if (pendingEntry && pendingEntry.competition.id !== competitionId) {
    errorMsg.textContent = "Finish your pending entry in the other competition before starting another payment.";
    errorMsg.classList.remove("hidden");
    if (pendingEntry.awaitingPayment) pendingEntry.reopenPayment();
    return;
  }
  const pending = pendingEntry;
  if (pending?.awaitingPayment) {
    pending.openingChoice = opening;
    pending.entry.submit = picks;
    pending.entry.captain = captain;
    setBusy(submitBtn, true);
    pending.reopenPayment();
    return;
  }

  if (submissionBusy) {
    errorMsg.textContent = "Your entry is still being prepared or submitted. Please wait for it to finish.";
    errorMsg.classList.remove("hidden");
    return;
  }

  submissionBusy = true;
  window.fdcMark?.("entry_start");
  setBusy(submitBtn, true);
  const payButton = () => currentPayButton(competitionId);

  try {
    let currentEntry = pending;
    let receipt;
    const paid = currentEntry ? null : paidTicket(competitionId);
    if (currentEntry) {
      // Paid, but the entry didn't go through: enter it again, never pay again.
      currentEntry.entry.submit = picks;
      currentEntry.entry.captain = captain;
    } else if (paid) {
      // Paid before the page reloaded, never entered: enter it, never pay again.
      currentEntry = paidEntry(form, picks, paid, captain);
      currentEntry.ownerWallet = session.dlcWallet;
      pendingEntry = currentEntry;
    } else {
      currentEntry = await newEntry(form, picks, takeUnpaidTicket(competitionId), captain, opening);
      currentEntry.ownerWallet = session.dlcWallet;
      pendingEntry = currentEntry;
    }
    try {
      currentEntry.openingChoice = opening;
      receipt = await enter(currentEntry, payButton);
    } catch (refused) {
      if (refused?.abortedByLogout) throw refused;
      const retry = await retryAfter(refused, currentEntry);
      if (!retry) throw refused;
      currentEntry = await newEntry(form, picks, retry.unpaid, captain, opening);
      currentEntry.ownerWallet = session.dlcWallet;
      pendingEntry = currentEntry;
      currentEntry.openingChoice = opening;
      receipt = await enter(currentEntry, payButton);
    }
    pendingEntry = null;
    forgetEntry(currentEntry.competition.id);

    showEntrySuccess(competitionId);
    const choice = currentEntry.openingChoice;
    if (choice && currentPayButton(competitionId) && choice.signer === session.nostrClient) {
      const saved = receipt?.entry_submission?.opening_pick;
      const confirmed = saved?.target === choice.pick.target && saved.metric === choice.pick.metric &&
        saved.prediction === choice.pick.prediction;
      document.getElementById("entryForm")?.showStreakReceipt?.(choice, confirmed);
    }
  } catch (caught) {
    if (caught?.abortedByLogout) return;
    console.error("Entry submission failed:", caught);
    const error = caught?.response ? await requestFailure(caught) : caught;
    // WASM rejects with plain strings, which have no message property.
    const detail = typeof error === "string" ? error : typeof error?.message === "string" ? error.message : "";
    // A paid entry not finished within the hour its entry id allows is refunded: the next Pay
    // starts a new entry.
    const expired = Boolean(pendingEntry?.paid) && detail === ENTRY_WINDOW_PASSED;
    if (expired) {
      forgetEntry(pendingEntry.competition.id);
      pendingEntry = null;
      clearPaidNotice();
    }
    // A ticket that failed or was never paid is done with; a paid one is entered on the next Pay.
    // The entry itself is kept for the next request unless its ticket expired, failed or was
    // refused: a request whose answer never came gets the same ticket back.
    if (pendingEntry && !pendingEntry.paid && !pendingEntry.awaitingPayment) {
      if (pendingEntry.renew) forgetEntry(pendingEntry.competition.id);
      pendingEntry = null;
    }

    let userMessage = detail || "Failed to submit entry";
    if (detail.includes("No signer initialized")) {
      userMessage = "Session expired. Please log in again.";
      showLogin();
    } else if (streak && detail.includes("terms differ")) {
      userMessage = "The wallet couldn’t verify this season. Reload the page to refresh the wallet and review the terms before trying again.";
    } else if (unreachable(detail)) {
      userMessage = UNREACHABLE;
    }

    showEntryFailure(competitionId, userMessage);
    if (expired) labelPay();
  } finally {
    submissionBusy = false;
  }
}

// Pays for `entry`'s ticket and enters it, keeping Pay in step with the payment dialog.
async function enter(entry, payButton) {
  // The dialog closed with the ticket unpaid: Pay works again, and reopens it.
  entry.onDialogClosed = () => setBusy(payButton(), false);
  entry.onPaid = () => setBusy(payButton(), true);
  return entry.submit();
}

// The coordinator's refusal when the player already holds as many unpaid tickets in a queued
// competition as one may (`queued::TOO_MANY_UNPAID`).
const TOO_MANY_UNPAID = "You have unpaid entries waiting in this competition; open its entry form and press Pay to pay one, or wait for its invoice to expire";
// Its refusal of a ticket for an entry started too long ago to pay for and finish within the
// hour its entry id allows (`queued::STALE_ENTRY_ID`), as `requestFailure` words it.
const STALE_ENTRY_ID = "The entry id is too old or from the future; start the entry again for a new one";
// Its refusal of a paid entry whose entry id is over an hour old (`queued::ENTRY_WINDOW_PASSED`).
const ENTRY_WINDOW_PASSED = "This entry was started over an hour ago, so it can no longer be finished; its entry fee will be refunded";

// How Pay goes on after the coordinator refused the ticket for `entry`: with a new entry that
// resumes `unpaid` (or starts afresh when it is null), or not at all (null). A page that didn't
// know of the player's unpaid entries (opened before they were made, or in another tab) pays the
// oldest of them instead of starting another; an entry started too long ago starts again under a
// new entry id.
async function retryAfter(refused, entry) {
  if (entry.paid || entry.awaitingPayment) return null;
  if (refused?.message === TOO_MANY_UNPAID) {
    const unpaid = await oldestUnpaidTicket(entry);
    return unpaid ? { unpaid } : null;
  }
  if (refused?.message === STALE_ENTRY_ID) {
    forgetEntry(entry.competition.id);
    return { unpaid: null };
  }
  return null;
}

// The unpaid ticket the form says the player holds (the `entryUnpaid` notice, rendered for the
// signed-in player), as the entry to resume: a queued ticket's id is its entry's, and the entry
// key is derived from the id. Taken once: if it expires or fails, the next Pay starts afresh.
function takeUnpaidTicket(competitionId) {
  const notice = document.getElementById("entryUnpaid");
  const id = notice?.dataset.ticketId;
  if (!id || document.getElementById("entryForm")?.dataset.competitionId !== competitionId) return null;
  delete notice.dataset.ticketId;
  notice.replaceChildren?.();
  return { id };
}

// The oldest unpaid ticket the player holds in `entry`'s competition, asked of the coordinator.
async function oldestUnpaidTicket(entry) {
  try {
    const response = await entry.client.get(
      `${entry.coordinator_url}/api/v1/competitions/${entry.competition.id}/tickets/unpaid`,
    );
    const [oldest] = await response.json();
    return oldest?.ticket_id ? { id: oldest.ticket_id } : null;
  } catch (error) {
    console.error("Unpaid tickets could not be listed:", error);
    return null;
  }
}

// The paid ticket the form says the player holds (the `entryPaid` notice, rendered for the
// signed-in player): paid for, but its entry never went in, as when the page reloaded first.
// Entering it pays nothing: the entry goes in under the ticket's entry id with the key it was
// paid with, and the coordinator uses the Keymeld registration sent before paying. Once taken,
// a failed entry is retried as the pending one.
function paidTicket(competitionId) {
  const notice = document.getElementById("entryPaid");
  const { ticketId, entryId, entryKey } = notice?.dataset ?? {};
  if (!ticketId || !entryId || document.getElementById("entryForm")?.dataset.competitionId !== competitionId) return null;
  return { ticket_id: ticketId, entry_id: entryId, ephemeral_pubkey: entryKey };
}

// The entry for `paid`, the player's paid ticket, with `picks`. The wallet derives the entry key
// from the entry id; a key other than the one the ticket was paid with is another wallet's.
function paidEntry(form, picks, paid, captain = null) {
  const { ephemeral_pubkey, payout_hash } = session.dlcWallet.entryRegistration(paid.entry_id);
  if (paid.ephemeral_pubkey && ephemeral_pubkey !== paid.ephemeral_pubkey) {
    throw new Error("This entry was paid for from another account; log in with that account to finish it");
  }
  const body = document.body;
  const entry = new Entry(body.dataset.apiBase || "", body.dataset.oracleBase || "", {
    id: form.dataset.competitionId,
  });
  entry.entry = { id: paid.entry_id, competition_id: entry.competition.id, submit: picks, captain, payout_hash, ephemeral_pubkey };
  entry.ticket = { id: paid.ticket_id };
  entry.paid = true;
  entry.preparedRegistration = null;
  return entry;
}

// Pay's label: "Enter" while the form shows a paid ticket to enter, the price otherwise. A busy
// or finished button keeps its own. Pay is hidden while the notice says no ticket would be issued
// (a single competition's player whose paid entry lapsed), and shown again once it doesn't.
function labelPay() {
  const button = document.getElementById("submitEntry");
  const notice = document.getElementById("entryPaid");
  button?.classList.toggle("is-hidden", Boolean(notice?.dataset.payRefused));
  const label = button?.dataset.payLabel;
  if (!label || button.disabled || ![label, "Enter"].includes(button.textContent.trim())) return;
  button.textContent = notice?.dataset.ticketId ? "Enter" : label;
}

// A new entry for `picks`, checked against the terms the form showed, with its payout address.
// `unpaid` is an unpaid ticket of the player's to pay instead of starting a new entry.
async function newEntry(form, picks, unpaid = null, captain = null, opening = null) {
  const payoutTerms = await loadEntryTerms(form);
  if (opening && payoutTerms.queued) {
    const event = JSON.parse(payoutTerms.queued.reference_event);
    const line = event.lines?.find(l => l.target === opening.pick.target && l.metric === opening.pick.metric);
    if (event.id !== form.dataset.competitionId || event.scoring_rules !== "streak" ||
        !line || line.lower !== opening.line.lower || line.upper !== opening.line.upper) {
      throw new Error(TERMS_CHANGED);
    }
  }
  // Automatic payouts go to the account's address; without one, or for a
  // legacy competition, the winner submits an invoice instead.
  const address = payoutTerms.quote.enabled ? await loadPayoutAddress() : null;
  if (address && (address.length > 320 || !/^[a-z0-9_+.-]+@[a-z0-9.-]+$/.test(address))) {
    throw new Error("The Lightning Address on your account is not valid; update it on the Payouts page");
  }
  // The price shown on the form; the wallet refuses an invoice for anything but it and the
  // ticket's network fee.
  const shownPrice = {
    entryFee: Number(form.dataset.entryFee),
    ticketPrice: Number(form.dataset.ticketPrice),
    networkFee: Number(form.dataset.networkFee),
  };
  if (!Number.isSafeInteger(shownPrice.ticketPrice) || shownPrice.ticketPrice <= 0) {
    throw new Error("The competition is missing its ticket price");
  }
  if (!("networkFee" in form.dataset) || !Number.isSafeInteger(shownPrice.networkFee)) {
    throw new Error("The entry fee is unavailable right now; go back to the competitions list and open this competition again in a moment");
  }

  const body = document.body;
  const currentEntry = new Entry(body.dataset.apiBase || "", body.dataset.oracleBase || "", {
    id: form.dataset.competitionId,
  });
  await currentEntry.init(unpaid ?? keptEntry(form.dataset.competitionId));
  if (opening && (opening.signer !== session.nostrClient || form.streakChoice !== opening)) {
    throw new Error("Review your Round 1 selection and try again.");
  }
  currentEntry.payoutTerms = payoutTerms;
  currentEntry.shownPrice = shownPrice;
  currentEntry.payoutChoice = {
    entry_id: currentEntry.entry.id,
    payout_hash: currentEntry.entry.payout_hash,
    lightning_address: address,
    allow_invoice_fallback: true,
    release_entry_key_after_payment: true,
  };
  currentEntry.entry.submit = picks;
  currentEntry.entry.captain = captain;
  return currentEntry;
}

/**
 * Show where this build's keymeld enclave trust comes from. The measurements
 * are compiled into the WASM, so they can be checked against Keymeld's
 * published release measurements.
 */
function showKeymeldTrust() {
  const element = document.getElementById("keymeldTrust");
  if (!element || !session.wasm?.DlcWallet) return;
  try {
    const trust = session.wasm.DlcWallet.keymeldTrust();
    if (trust.source === "pinned") {
      const pins = Object.entries(trust.pcrs)
        .map(([index, value]) => `PCR${index} ${value}`)
        .join(", ");
      element.textContent = `Your entry key is sent only to a Keymeld enclave attested against ${pins}.`;
    } else {
      element.textContent =
        "Test network: this build pins no Keymeld enclave measurements, so enclave trust comes from the coordinator.";
    }
  } catch (error) {
    element.textContent = `Keymeld enclave trust unavailable: ${error}`;
  }
  element.classList.remove("is-hidden");
}

// What the server charges for a ticket: the entry fee plus the coordinator fee,
// in basis points (250 = 2.5%), with exact halves rounded up like
// CoordinatorFee::fee_for. Older responses only carry a whole percent.
function ticketPriceSats(event) {
  const basisPoints =
    event.coordinator_fee_basis_points ?? Math.round(event.coordinator_fee_percentage * 100);
  return event.entry_fee + Math.floor((event.entry_fee * basisPoints + 5000) / 10000);
}

function formatSats(value) {
  return `${value.toLocaleString("en-US")} sats`;
}

// The ticket's total. Its entry and service fees must be the ones the form showed, and its
// network fee, fixed when the ticket was issued, at most twice the estimate the form showed:
// fee rates move, but the coordinator does not get to name any fee.
function ticketTotalSats(ticket, shown) {
  const fee = ticket.network_fee_sats;
  const total = shown.ticketPrice + fee;
  if (!Number.isSafeInteger(fee) || fee < 0 ||
      ticket.entry_fee_sats !== shown.entryFee ||
      ticket.entry_fee_sats + ticket.coordinator_fee_sats !== shown.ticketPrice ||
      ticket.ticket_price_sats !== total ||
      ticket.amount_sats !== total) {
    throw new Error(TERMS_CHANGED);
  }
  if (fee > 2 * shown.networkFee) {
    throw new Error(`The entry fee rose to ${formatSats(total)} since the form opened; go back to the competitions list and open this competition again to see the new price`);
  }
  return total;
}

// Replace the form's estimate with the ticket's own network fee, in the total and on Pay.
function showNetworkFee(fee, total) {
  const $fee = document.getElementById("networkFee");
  if ($fee) $fee.textContent = formatSats(fee);
  const $total = document.getElementById("ticketTotal");
  if ($total) $total.textContent = formatSats(total);
  const $pay = document.getElementById("submitEntry");
  if ($pay) $pay.textContent = lockInLabel(total);
}

// Pay's label, as the form renders it (`pay_label` in mod.rs): "Lock in 9 picks · 5,383 sats".
function lockInLabel(total) {
  const form = document.getElementById("entryForm");
  if (isStreakForm(form)) return `Join ${form.dataset.weekly} · ${formatSats(total)}`;
  const picks = parseInt(form?.dataset.maxValues, 10) || 1;
  return `Lock in ${picks} ${picks === 1 ? "pick" : "picks"} · ${formatSats(total)}`;
}

const PICK = ".pick-option input[type=radio]";

// A pick's radio button takes the pick back when chosen again, by tap or click: the input
// chosen last in its row carries `data-picked`, which the browser's own checking doesn't
// touch. Arrow keys move the pick within the row as usual.
function togglePick(input) {
  // A Streak round's sides are one radio group for the page, which streak.js keeps.
  if (input.name === "streak-pick") return;
  if (input.dataset.picked) {
    input.checked = false;
    delete input.dataset.picked;
    return;
  }
  for (const other of input.form?.querySelectorAll(`input[name="${CSS.escape(input.name)}"]`) ?? []) {
    delete other.dataset.picked;
  }
  input.dataset.picked = "1";
}

// Space on a chosen pick takes it back too. Browsers send no click for Space on a radio that
// is already checked, so the key does it here; its default is stopped, or the key's release
// would check the radio again.
function unpickWithSpace(event) {
  const input = event.target;
  if (event.key !== " " || !input?.matches?.(PICK) || !input.dataset.picked) return;
  event.preventDefault();
  togglePick(input);
  showPicksLeft(input.form);
}

// Picks lock when the window starts: once the form's own countdown runs out, Pay stops and says
// why, rather than starting a payment for a competition that no longer takes entries. A payment
// already under way, or a paid ticket still to enter, is left for the server to settle.
function closeEntries(event) {
  if (!event.detail?.element?.classList.contains("lock-clock")) return;
  const pay = document.getElementById("submitEntry");
  if (pay?.classList.contains("is-loading") || document.getElementById("entryPaid")?.dataset.ticketId) return;
  if (pay) {
    pay.disabled = true;
    pay.textContent = "Entries closed";
  }
  const error = document.getElementById("errorMessage");
  if (error) {
    error.textContent = "This contest has started, so it takes no more entries. Pick another in the Lobby.";
    error.classList.remove("hidden");
  }
}

// A city's satellite loop, hourly forecast and past results show and hide under its name, one at a
// time on the page, since beside the entry panel each pops out into the same column. Each loads on
// its first open, not with the form, and the video pauses while hidden.
function toggleStationLoop(button) {
  const figure = document.getElementById(button.getAttribute("aria-controls"));
  if (!figure) return;
  const opening = figure.hidden;
  if (opening) {
    document.querySelectorAll('.station-loop-toggle[aria-expanded="true"]').forEach(toggleStationLoop);
  }
  figure.hidden = !opening;
  button.setAttribute("aria-expanded", String(opening));
  if (opening) widenSatellite(figure);
  const video = figure.querySelector("video");
  if (!video) {
    if (opening) figure.querySelector("[hx-get]")?.dispatchEvent(new CustomEvent("fw:open"));
    return;
  }
  if (!opening) {
    video.pause();
    return;
  }
  if (!video.getAttribute("src")) video.src = video.dataset.src;
  video.play().catch(() => {});
}

// A tab of a city's Satellite panel plays its view, and the caption and About follow it. A view
// downloads only once its tab is picked.
function showSatelliteView(tab) {
  const figure = tab.closest(".station-loop");
  figure.querySelectorAll(".satellite-views button").forEach((other) => {
    other.setAttribute("aria-pressed", String(other === tab));
  });
  figure.querySelectorAll("figcaption [data-view]").forEach((part) => {
    part.hidden = part.dataset.view !== tab.dataset.view;
  });
  const video = figure.querySelector("video");
  video.dataset.src = tab.dataset.src;
  if (video.getAttribute("src") === tab.dataset.src) return;
  video.src = tab.dataset.src;
  video.play().catch(() => {});
}

// Popped out beside the entry panel, a Satellite panel also takes the room right of the panel,
// up to its loops' own 600 px plus its padding, so a wide screen shows them sharper. Where it
// sits on the screen decides that room, which only a measure can tell.
const SATELLITE_WIDEST = 626;

function widenSatellite(figure) {
  figure.style.width = "";
  const popsOut = getComputedStyle(figure).position === "absolute";
  if (figure.hidden || !popsOut || !figure.querySelector(".satellite-views")) return;
  const { left, width } = figure.getBoundingClientRect();
  const room = document.documentElement.clientWidth - left - 16;
  figure.style.width = `${Math.min(SATELLITE_WIDEST, Math.max(width, room))}px`;
}

function toggleSatelliteAbout(button) {
  const about = document.getElementById(button.getAttribute("aria-controls"));
  if (!about) return;
  about.hidden = !about.hidden;
  button.setAttribute("aria-expanded", String(!about.hidden));
}

// The numbers of a city's past day, beside its pick's name: the day under the pointer, or the next
// one the arrow keys reach.
function showPastDay(day) {
  if (!day) return;
  const days = day.parentElement;
  days.querySelector(".is-shown")?.classList.remove("is-shown");
  day.classList.add("is-shown");
  days.setAttribute("aria-valuenow", [...days.children].indexOf(day) + 1);
  days.setAttribute("aria-valuetext", day.dataset.day);
  days.closest(".history-pick").querySelector(".history-day").textContent = day.dataset.day;
}

function stepPastDay(event) {
  const step = { ArrowLeft: -1, ArrowRight: 1 }[event.key];
  if (!step || !event.target.matches?.(".history-days")) return;
  event.preventDefault();
  const days = [...event.target.querySelectorAll("[data-day]")];
  showPastDay(days[days.findIndex((day) => day.matches(".is-shown")) + step]);
}

function clearPendingEntryOnLogout() {
  pendingEntry?.abortPayment?.();
  pendingEntry = null;
  submissionBusy = false;
  keptEntries.clear();
  try {
    for (let i = sessionStorage.length - 1; i >= 0; i -= 1) {
      const key = sessionStorage.key(i);
      if (key?.startsWith("fw:entry:")) sessionStorage.removeItem(key);
    }
  } catch {}
  const $modal = document.getElementById("ticketPaymentModal");
  const $qrContainer = document.getElementById("qrContainer");
  if ($modal && $qrContainer) {
    clearPaymentModal($modal, $qrContainer);
  }
  clearPaidNotice();
}

function setupEntryForm() {
  document.body.addEventListener("fw:countdown-ended", closeEntries);
  document.body.addEventListener("fw:logout", clearPendingEntryOnLogout);
  window.addEventListener("resize", () => {
    document.querySelectorAll(".station-loop:not([hidden])").forEach(widenSatellite);
  });
  document.addEventListener("click", (event) => {
    if (event.target.closest?.("#submitEntry")) submitEntry();
    const toggle = event.target.closest?.(".station-loop-toggle");
    if (toggle) toggleStationLoop(toggle);
    const view = event.target.closest?.(".satellite-views button");
    if (view) showSatelliteView(view);
    const about = event.target.closest?.(".satellite-about-toggle");
    if (about) toggleSatelliteAbout(about);
    const captainBtn = event.target.closest?.(".captain-toggle");
    if (captainBtn) toggleCaptain(captainBtn);
    if (event.target instanceof HTMLInputElement && event.target.matches(PICK)) {
      togglePick(event.target);
      hidePicksMessage();
      showPicksLeft(event.target.form);
    }
  });
  document.addEventListener("pointerover", (event) => {
    showPastDay(event.target.closest?.(".history-days [data-day]"));
  });
  document.addEventListener("keydown", stepPastDay);
  document.addEventListener("keydown", unpickWithSpace);
  // The paid notice comes and goes with a log-in or log-out.
  document.addEventListener("htmx:after:swap", labelPay);
  document.addEventListener("htmx:after:swap", setupHourlyForecasts);
  // Arrow keys move a pick within its row without a click.
  document.addEventListener("change", (event) => {
    if (event.target?.matches?.(PICK)) showPicksLeft(event.target.form);
  });
}
