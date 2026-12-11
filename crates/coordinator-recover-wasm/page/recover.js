// 5day4cast single-file guided recovery page.
// Zero frameworks, zero bundlers, zero minifiers.
// All cryptographic operations and transaction construction stay inside the embedded
// recovery-only WASM module (`coordinator_recover_wasm.wasm`, one import: env.random_bytes).

const WASM_BASE64 = "__WASM_BASE64__";

const ESPLORA_DEFAULTS = {
  bitcoin: "https://mempool.space/api",
  signet: "https://mutinynet.com/api",
  testnet: "https://mempool.space/testnet/api",
  testnet4: "https://mempool.space/testnet4/api",
};

const CLAIM_ACTIONS = new Set([
  "broadcast_outcome",
  "broadcast_expiry",
  "broadcast_split",
  "claim_win",
]);

const textEncoder = new TextEncoder();
const textDecoder = new TextDecoder();

function byId(id) {
  return document.getElementById(id);
}

function setStatus(msg) {
  byId("recover-status").textContent = msg;
}

function formatSats(sats) {
  return `${Number(sats).toLocaleString("en-US")} sats`;
}

function formatTime(unixSecs) {
  try {
    return new Date(Number(unixSecs) * 1000).toISOString().replace("T", " ").slice(0, 16) + " UTC";
  } catch (_) {
    return String(unixSecs);
  }
}

function hostOf(url) {
  try {
    return new URL(url).host;
  } catch (_) {
    return url;
  }
}

// Single network module: all outbound HTTP and relay connections pass through here and are
// recorded in the visible Request Log with host and purpose.
const network = (() => {
  let count = 0;

  function logEntry(kind, url, purpose) {
    count += 1;
    const countEl = byId("recover-log-count");
    if (countEl) countEl.textContent = String(count);
    const tbody = byId("recover-request-log");
    if (!tbody) return () => {};
    const row = document.createElement("tr");
    const now = new Date().toISOString().slice(11, 19);
    const cells = [now, kind, hostOf(url), purpose, "pending"];
    const tds = cells.map((text) => {
      const td = document.createElement("td");
      td.textContent = text;
      row.append(td);
      return td;
    });
    tbody.append(row);
    return (result) => {
      tds[4].textContent = result;
    };
  }

  async function http(url, options, purpose) {
    const method = (options && options.method) || "GET";
    const done = logEntry(`HTTP ${method}`, url, purpose);
    try {
      const response = await fetch(url, options);
      done(`${response.status}`);
      return response;
    } catch (err) {
      done(`error: ${err && err.message ? err.message : String(err)}`);
      throw err;
    }
  }

  function relayQuery(url, filters, purpose) {
    const done = logEntry("WSS", url, purpose);
    return new Promise((resolve) => {
      const events = [];
      const subId = `recover-${Math.random().toString(36).slice(2, 10)}`;
      let socket = null;
      let settled = false;
      const finish = (note) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        done(note);
        try {
          if (socket) socket.close();
        } catch (_) {
          // Ignore close errors.
        }
        resolve(events);
      };
      const timer = setTimeout(() => finish(`${events.length} events (timeout)`), 15000);
      try {
        socket = new WebSocket(url);
      } catch (err) {
        finish(`error: ${err && err.message ? err.message : String(err)}`);
        return;
      }
      socket.onopen = () => {
        socket.send(JSON.stringify(["REQ", subId, ...filters]));
      };
      socket.onmessage = (msg) => {
        let parsed;
        try {
          parsed = JSON.parse(msg.data);
        } catch (_) {
          return;
        }
        if (!Array.isArray(parsed) || parsed[1] !== subId) return;
        if (parsed[0] === "EVENT" && parsed[2]) events.push(parsed[2]);
        if (parsed[0] === "EOSE" || parsed[0] === "CLOSED") {
          finish(`${events.length} events`);
        }
      };
      socket.onerror = () => finish("connection error");
      socket.onclose = () => finish(`${events.length} events`);
    });
  }

  return { http, relayQuery };
})();

function decodeBase64(b64) {
  const binary = atob(b64);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) {
    bytes[i] = binary.charCodeAt(i);
  }
  return bytes;
}

let wasmClientPromise = null;

function loadWasmClient() {
  if (!wasmClientPromise) {
    wasmClientPromise = (async () => {
      let bytes;
      if (WASM_BASE64 && !WASM_BASE64.startsWith("__WASM_")) {
        bytes = decodeBase64(WASM_BASE64);
      } else {
        const modUrl = document.body.dataset.wasmModule;
        if (!modUrl) throw new Error("Recovery WASM module is not configured");
        const resp = await network.http(modUrl, {}, "Load recovery WASM module");
        if (!resp.ok) throw new Error(`Cannot load recovery WASM (${resp.status})`);
        bytes = new Uint8Array(await resp.arrayBuffer());
      }
      let memory = null;
      const imports = {
        env: {
          random_bytes(ptr, len) {
            if (len === 0) return 0;
            const view = new Uint8Array(memory.buffer, ptr, len);
            for (let offset = 0; offset < len; offset += 65536) {
              crypto.getRandomValues(view.subarray(offset, Math.min(offset + 65536, len)));
            }
            return 0;
          },
        },
      };
      const { instance } = await WebAssembly.instantiate(bytes, imports);
      const { alloc, free, call: rawCall } = instance.exports;
      memory = instance.exports.memory;

      return {
        call(request) {
          const reqBytes = textEncoder.encode(JSON.stringify(request));
          const reqPtr = alloc(reqBytes.length);
          if (reqBytes.length > 0 && reqPtr === 0) {
            throw new Error("WASM memory allocation failed");
          }
          let packed;
          try {
            new Uint8Array(memory.buffer, reqPtr, reqBytes.length).set(reqBytes);
            packed = rawCall(reqPtr, reqBytes.length);
          } finally {
            new Uint8Array(memory.buffer, reqPtr, reqBytes.length).fill(0);
            reqBytes.fill(0);
            free(reqPtr, reqBytes.length);
          }
          const outPtr = Number(packed >> 32n);
          const outLen = Number(packed & 0xffffffffn);
          let text;
          try {
            text = textDecoder.decode(new Uint8Array(memory.buffer, outPtr, outLen));
          } finally {
            free(outPtr, outLen);
          }
          const response = JSON.parse(text);
          if ("err" in response) throw new Error(response.err);
          return response.ok;
        },
      };
    })();
    wasmClientPromise.catch(() => {
      wasmClientPromise = null;
    });
  }
  return wasmClientPromise;
}

function parseLines(text) {
  return text
    .split(/[\s,]+/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
}

// Extract the nsec (or 64-char hex key) from a downloaded `5day4cast-recovery-key-*.txt` file.
function parseRecoveryKeyText(text) {
  for (const rawLine of text.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line) continue;
    if (line.startsWith("nsec1") || /^[0-9a-fA-F]{64}$/.test(line)) {
      return line;
    }
  }
  return text.trim();
}

async function esploraGet(base, path, purpose) {
  const response = await network.http(base + path, {}, purpose);
  if (response.status === 404) return null;
  if (!response.ok) throw new Error(`${base}${path}: HTTP ${response.status}`);
  return response;
}

async function answerChainQuery(esplora, query) {
  if (query.tx) {
    const resp = await esploraGet(
      esplora,
      `/tx/${query.tx}/status`,
      `Check transaction ${query.tx.slice(0, 12)}… status`,
    );
    const status = resp ? await resp.json() : null;
    return {
      tx: {
        txid: query.tx,
        status: status
          ? { confirmed_height: status.confirmed ? status.block_height : null }
          : null,
      },
    };
  }
  const [txid, vout] = query.outspend.split(":");
  const resp = await esploraGet(
    esplora,
    `/tx/${txid}/outspend/${vout}`,
    `Check output ${txid.slice(0, 12)}…:${vout} spend state`,
  );
  const spend = resp ? await resp.json() : { spent: false };
  const confirmed = spend.spent && spend.status && spend.status.confirmed;
  return {
    outspend: {
      outpoint: query.outspend,
      outspend: {
        spent_by: spend.spent ? spend.txid : null,
        confirmed_height: confirmed ? spend.status.block_height : null,
      },
    },
  };
}

async function settleChainQueries(wasm, esplora, runStep) {
  for (let round = 0; round < 8; round += 1) {
    const result = runStep();
    if (!result.missing || result.missing.length === 0) return result;
    const answers = await Promise.all(
      result.missing.map((q) => answerChainQuery(esplora, q)),
    );
    wasm.call({ op: "add_chain", answers });
  }
  throw new Error("Chain lookups did not settle after 8 rounds");
}

async function queryRelays(relays, filters, purpose) {
  const lists = await Promise.all(
    relays.map((url) => network.relayQuery(url, filters, purpose)),
  );
  return lists.flat();
}

function describeActionNow(action) {
  switch (action) {
    case "refund_escrow":
      return "You can take your escrow back now.";
    case "recover_expired_escrow":
      return "Your escrow expired and can be recovered in an Arkade batch.";
    case "unroll":
      return "You can unroll the escrow on chain.";
    case "broadcast_outcome":
      return "You won — you can broadcast the outcome transaction now (step 1 of 3).";
    case "broadcast_expiry":
      return "The event expired — you can broadcast the expiry refund transaction now.";
    case "broadcast_split":
      return "You can broadcast the split transaction now (step 2 of 3).";
    case "claim_win":
      return "You can claim your payout to your Bitcoin address now (final step).";
    default:
      return String(action);
  }
}

function describeLocationAndAction(report) {
  const loc = report.location || { kind: "unknown" };
  let where = "Status unknown.";
  switch (loc.kind) {
    case "no_funds":
      where = "No funds are locked on chain or in escrow for this entry.";
      break;
    case "escrow":
      where = `${formatSats(loc.amount_sat)} are in escrow.`;
      break;
    case "escrow_spent":
      where = "The escrow was already spent (moved into a contract or refunded).";
      break;
    case "funding":
      where = `${formatSats(loc.amount_sat)} are in the competition contract${loc.confirmed ? "" : " (unconfirmed)"}.`;
      break;
    case "outcome":
      where = `The ${loc.outcome} transaction is on chain${loc.confirmed_height ? ` (confirmed at block ${loc.confirmed_height})` : " (in mempool)"}.`;
      break;
    case "split":
      where = `${formatSats(loc.amount_sat)} are in your split output${loc.confirmed_height ? ` (confirmed at block ${loc.confirmed_height})` : " (in mempool)"}.`;
      break;
    case "spent":
      where = `Your split output was already claimed (tx ${String(loc.by).slice(0, 12)}…).`;
      break;
    case "lost":
      where = `This entry did not win (${loc.outcome}).`;
      break;
    case "spent_elsewhere":
      where = `Funds were spent by another transaction (${String(loc.by).slice(0, 12)}…).`;
      break;
    case "unknown":
      where = loc.reason || "Could not determine where this entry's funds are.";
      break;
    default:
      break;
  }

  if (Array.isArray(report.now) && report.now.length > 0) {
    return `${where} ${describeActionNow(report.now[0])}`;
  }
  return where;
}

function describeNextStep(next) {
  if (!next) return "";
  const parts = [];
  if (next.at_height != null) {
    parts.push(`at block ${next.at_height}`);
    if (next.blocks_left != null && next.blocks_left > 0) {
      parts.push(`(${next.blocks_left} blocks left`);
      if (next.eta != null) {
        parts[parts.length - 1] += `, around ${formatTime(next.eta)})`;
      } else {
        parts[parts.length - 1] += ")";
      }
    }
  } else if (next.at_time != null) {
    parts.push(`after ${formatTime(next.at_time)}`);
  } else {
    parts.push("after the current transaction confirms");
  }
  return `Next step (${next.action.replace(/_/g, " ")}) opens ${parts.join(" ")}.`;
}

function renderPreview(container, esplora, plan) {
  container.replaceChildren();
  const box = document.createElement("div");
  box.className = "preview-box";

  const title = document.createElement("h3");
  title.textContent = "Transaction preview — nothing is broadcast until you click Broadcast";
  box.append(title);

  for (const doneLine of plan.done || []) {
    const p = document.createElement("p");
    p.className = "hint";
    p.textContent = `Already on chain: ${doneLine}`;
    box.append(p);
  }
  if (plan.deadline) {
    const p = document.createElement("p");
    p.className = "warning-banner";
    p.textContent = `Deadline: ${plan.deadline.reason}`;
    box.append(p);
  }

  const steps = plan.steps || [];
  for (const step of steps) {
    const dl = document.createElement("dl");
    dl.className = "preview-dl";

    const addRow = (k, v) => {
      const dt = document.createElement("dt");
      dt.textContent = k;
      const dd = document.createElement("dd");
      dd.textContent = v;
      dl.append(dt, dd);
    };

    addRow("Step", `${step.label} (${step.txid})`);
    const inputSummary = (step.inputs || [])
      .map((inp) => `${inp.txid}:${inp.vout}`)
      .join(", ");
    addRow("Inputs", inputSummary || "(none)");

    const outputSummary = (step.outputs || [])
      .map((out) => `${formatSats(out.value_sat)} → ${out.address || out.script_pubkey}`)
      .join("\n");
    addRow("Outputs", outputSummary || "(none)");

    const feeText =
      step.fee_sat != null && step.vsize
        ? `${formatSats(step.fee_sat)} (~${(step.fee_sat / step.vsize).toFixed(1)} sat/vB, ${step.vsize} vB) — ${step.bump}`
        : step.bump || "Fixed by contract";
    addRow("Fee", feeText);

    box.append(dl);

    const hexLabel = document.createElement("label");
    hexLabel.textContent = `Raw transaction hex (${step.label})`;
    const hexArea = document.createElement("textarea");
    hexArea.className = "tx-hex";
    hexArea.readOnly = true;
    hexArea.value = step.hex;
    box.append(hexLabel, hexArea);
  }

  if (plan.waiting) {
    const waitNote = document.createElement("p");
    waitNote.className = "hint";
    waitNote.textContent = `After this step: ${plan.waiting}`;
    box.append(waitNote);
  }

  if (steps.length > 0) {
    const actions = document.createElement("div");
    actions.className = "actions";

    const broadcastBtn = document.createElement("button");
    broadcastBtn.type = "button";
    broadcastBtn.className = "btn btn-primary";
    broadcastBtn.dataset.action = "broadcast";
    broadcastBtn.textContent = "Broadcast";

    const copyBtn = document.createElement("button");
    copyBtn.type = "button";
    copyBtn.className = "btn btn-secondary";
    copyBtn.dataset.action = "copy-tx";
    copyBtn.textContent = "Copy the transaction and send it yourself";

    const resultLog = document.createElement("pre");
    resultLog.className = "broadcast-log";

    copyBtn.addEventListener("click", async () => {
      const hexes = steps.map((s) => s.hex).join("\n");
      try {
        await navigator.clipboard.writeText(hexes);
        copyBtn.textContent = "Copied raw transaction hex";
      } catch (_) {
        resultLog.textContent = "Clipboard unavailable — select and copy the raw hex box above.";
      }
    });

    broadcastBtn.addEventListener("click", async () => {
      broadcastBtn.disabled = true;
      const lines = [];
      try {
        for (const step of steps) {
          const existing = await esploraGet(
            esplora,
            `/tx/${step.txid}/status`,
            `Check if ${step.label} transaction is already on chain`,
          );
          if (existing) {
            lines.push(`${step.label} ${step.txid}: already on chain`);
            continue;
          }
          // text/plain is a CORS-safelisted simple request (avoids OPTIONS preflight on mempool.space).
          const resp = await network.http(
            `${esplora}/tx`,
            {
              method: "POST",
              headers: { "Content-Type": "text/plain" },
              body: step.hex,
            },
            `Broadcast ${step.label} transaction`,
          );
          const body = await resp.text();
          lines.push(`${step.label} ${step.txid}: ${resp.ok ? "broadcast" : `error: ${body}`}`);
          if (!resp.ok) break;
        }
      } catch (err) {
        lines.push(`Broadcast error: ${err && err.message ? err.message : String(err)}`);
      } finally {
        broadcastBtn.disabled = false;
      }
      resultLog.textContent = lines.join("\n");
    });

    actions.append(broadcastBtn, copyBtn);
    box.append(actions, resultLog);
  }

  container.append(box);
}

function renderEntryCard(wasm, esplora, text, report) {
  const card = document.createElement("article");
  card.className = "entry-card";
  card.dataset.entryId = report.entry_id;

  const headline = document.createElement("p");
  headline.className = "entry-headline";
  headline.textContent = describeLocationAndAction(report);

  const meta = document.createElement("p");
  meta.className = "entry-meta";
  meta.textContent = `Entry ${report.entry_id} · Competition ${report.competition_id}`;
  card.append(headline, meta);

  const nextMsg = describeNextStep(report.next);
  if (nextMsg) {
    const nextEl = document.createElement("p");
    nextEl.className = "entry-next";
    nextEl.textContent = nextMsg;
    card.append(nextEl);
  }

  for (const note of report.notes || []) {
    const noteEl = document.createElement("p");
    noteEl.className = "hint";
    noteEl.textContent = note;
    card.append(noteEl);
  }

  const details = document.createElement("details");
  details.className = "entry-details";
  const summary = document.createElement("summary");
  summary.textContent = "Technical details";
  const pre = document.createElement("pre");
  pre.textContent = text;
  details.append(summary, pre);
  card.append(details);

  const canClaim = Array.isArray(report.now) && report.now.some((a) => CLAIM_ACTIONS.has(a));
  if (!canClaim) return card;

  const form = document.createElement("form");
  form.className = "claim-form";
  const needsDestination = report.now.includes("claim_win");

  const makeField = (labelText, name, value, placeholder) => {
    const wrap = document.createElement("div");
    wrap.className = "field";
    const lbl = document.createElement("label");
    lbl.textContent = labelText;
    const inp = document.createElement("input");
    inp.type = "text";
    inp.name = name;
    inp.value = value;
    inp.placeholder = placeholder || "";
    inp.autocomplete = "off";
    inp.spellcheck = false;
    wrap.append(lbl, inp);
    form.append(wrap);
    return inp;
  };

  const addrInput = makeField(
    needsDestination
      ? "Destination Bitcoin address (required to sweep payout)"
      : "Destination Bitcoin address (needed only for the final sweep step)",
    "address",
    "",
    "bc1… or tb1…",
  );
  const feeInput = makeField("Fee rate for final sweep (sat/vB)", "fee", "2", "2");
  const preimageInput = makeField("Ticket preimage (optional hex, if missing from records)", "preimage", "", "");

  const previewBtn = document.createElement("button");
  previewBtn.type = "submit";
  previewBtn.className = "btn btn-primary";
  previewBtn.textContent = "Preview transaction";
  form.append(previewBtn);

  const previewHost = document.createElement("div");
  card.append(form, previewHost);

  form.addEventListener("submit", async (ev) => {
    ev.preventDefault();
    previewHost.replaceChildren();
    try {
      const claimed = await settleChainQueries(wasm, esplora, () =>
        wasm.call({
          op: "claim",
          entry_id: report.entry_id,
          address: addrInput.value.trim(),
          fee_rate_sat_vb: Number(feeInput.value || "2"),
          ticket_preimage: preimageInput.value.trim(),
        }),
      );
      renderPreview(previewHost, esplora, claimed.plan);
    } catch (err) {
      const errEl = document.createElement("p");
      errEl.className = "warning-banner";
      errEl.textContent = `Cannot build transaction: ${err && err.message ? err.message : String(err)}`;
      previewHost.append(errEl);
    }
  });

  return card;
}

async function handleSubmit(ev) {
  ev.preventDefault();
  const nsecInput = byId("recover-nsec");
  const entriesSection = byId("recover-entries-section");
  const entriesEl = byId("recover-entries");
  const warningsEl = byId("recover-warnings");
  entriesEl.replaceChildren();
  warningsEl.replaceChildren();
  entriesSection.hidden = true;

  const nsec = nsecInput.value.trim();
  if (!nsec) {
    setStatus("Please enter your recovery key (nsec) or choose your key file.");
    return;
  }

  try {
    setStatus("Loading recovery WASM module…");
    const wasm = await loadWasmClient();

    const networkSetting = byId("recover-network").value;
    let activeNetwork =
      networkSetting === "auto" ? document.body.dataset.network || "bitcoin" : networkSetting;
    const kitFile = byId("recover-kit").files[0];
    let kitText = null;
    if (kitFile) {
      kitText = await kitFile.text();
      if (networkSetting === "auto") {
        try {
          const parsedKit = JSON.parse(kitText);
          if (parsedKit && typeof parsedKit.network === "string" && parsedKit.network) {
            activeNetwork = parsedKit.network;
          }
        } catch (_) {
          // Let WASM report the exact parse error below.
        }
      }
    }

    wasm.call({ op: "init", nsec, network: activeNetwork });
    // Wipe the input field immediately; the key now stays inside WASM.
    nsecInput.value = "";

    const coordinatorOverride = byId("recover-coordinator").value.trim();
    const extraRelays = parseLines(byId("recover-relays").value);
    const oracleBase = (byId("recover-oracle").value.trim() || document.body.dataset.oracle || "").replace(/\/+$/, "");

    let relays = [];
    const builtInFor = (net) => wasm.call({ op: "defaults", network: net });
    let builtIn = builtInFor(activeNetwork);

    if (coordinatorOverride) {
      wasm.call({ op: "set_coordinator", pubkey: coordinatorOverride });
    }
    if (kitText) {
      const kitRes = wasm.call({ op: "add_kit", kit: kitText });
      relays = relays.concat(kitRes.relays || []);
    }
    if (!coordinatorOverride && !kitText) {
      if (builtIn.coordinator_pubkey) {
        wasm.call({ op: "set_coordinator", pubkey: builtIn.coordinator_pubkey });
      } else if (networkSetting === "auto") {
        // If mainnet has no built-in key yet, fall back to signet's built-in coordinator key.
        const signetDefaults = builtInFor("signet");
        if (signetDefaults.coordinator_pubkey) {
          activeNetwork = "signet";
          builtIn = signetDefaults;
          wasm.call({ op: "set_network", network: activeNetwork });
          wasm.call({ op: "set_coordinator", pubkey: signetDefaults.coordinator_pubkey });
        }
      }
    }

    relays = [...new Set([...(builtIn.relays || []), ...relays, ...extraRelays])];

    if (relays.length > 0) {
      setStatus(`Reading your records from ${relays.length} relay(s)…`);
      const playerFilter = wasm.call({ op: "player_filter" });
      const playerEvents = await queryRelays(relays, [playerFilter], "Read player recovery records");
      wasm.call({ op: "add_events", events: playerEvents });
    }

    if (networkSetting === "auto") {
      const detected = wasm.call({ op: "recorded_networks" });
      if (Array.isArray(detected) && detected.length > 0 && !detected.includes(activeNetwork)) {
        activeNetwork = detected[0];
        wasm.call({ op: "set_network", network: activeNetwork });
      }
    }

    let loaded = wasm.call({ op: "load" });
    if (loaded.competition_filter && relays.length > 0) {
      setStatus("Downloading competition contracts from relays…");
      const compEvents = await queryRelays(
        relays,
        [loaded.competition_filter],
        "Read competition contracts",
      );
      wasm.call({ op: "add_events", events: compEvents });
      loaded = wasm.call({ op: "load" });
    }

    const wantedAttestations = wasm.call({ op: "attestation_requests" });
    if (wantedAttestations.length > 0) {
      setStatus("Checking for oracle attestations…");
      for (const req of wantedAttestations) {
        if (relays.length > 0 && req.filters) {
          const attEvents = await queryRelays(
            relays,
            req.filters,
            `Check relays for attestation ${req.event_id.slice(0, 12)}…`,
          );
          wasm.call({ op: "offer_attestation_events", events: attEvents });
        }
        if (oracleBase) {
          try {
            const resp = await network.http(
              `${oracleBase}/oracle/events/${req.event_id}`,
              {},
              `Check oracle attestation ${req.event_id.slice(0, 12)}…`,
            );
            if (resp.ok) {
              wasm.call({
                op: "offer_oracle_event",
                competition_id: req.competition_id,
                event: await resp.text(),
              });
            }
          } catch (_) {
            // Relays or records may already have the attestation.
          }
        }
      }
    }

    const esplora = (
      byId("recover-esplora").value.trim() ||
      ESPLORA_DEFAULTS[activeNetwork] ||
      ESPLORA_DEFAULTS.bitcoin
    ).replace(/\/+$/, "");

    setStatus("Checking chain status…");
    const tipHashResp = await esploraGet(esplora, "/blocks/tip/hash", "Read current block tip hash");
    const tipHash = (await tipHashResp.text()).trim();
    const tipBlock = await (
      await esploraGet(esplora, `/block/${tipHash}`, "Read current block tip header")
    ).json();
    wasm.call({ op: "set_tip", height: tipBlock.height, median_time_past: tipBlock.mediantime });
    try {
      const back = Math.min(144, tipBlock.height);
      if (back > 0) {
        const earlierHash = (
          await (
            await esploraGet(
              esplora,
              `/block-height/${tipBlock.height - back}`,
              "Estimate average block interval",
            )
          ).text()
        ).trim();
        const earlier = await (
          await esploraGet(esplora, `/block/${earlierHash}`, "Read earlier block header")
        ).json();
        wasm.call({
          op: "set_block_interval",
          seconds: Math.max(0, Math.round((tipBlock.mediantime - earlier.mediantime) / back)),
        });
      }
    } catch (_) {
      // Optional ETA estimate only.
    }

    const inspected = await settleChainQueries(wasm, esplora, () =>
      wasm.call({ op: "inspect", now: Math.floor(Date.now() / 1000) }),
    );

    entriesSection.hidden = false;
    setStatus(
      inspected.reports.length === 0
        ? `No entries found on ${activeNetwork}.`
        : `Found ${inspected.reports.length} ${inspected.reports.length === 1 ? "entry" : "entries"} on ${activeNetwork}.`,
    );

    for (const warning of inspected.warnings || []) {
      const el = document.createElement("p");
      el.className = "warning-banner";
      el.textContent = warning;
      warningsEl.append(el);
    }

    for (const { text, report } of inspected.reports) {
      entriesEl.append(renderEntryCard(wasm, esplora, text, report));
    }
  } catch (err) {
    setStatus(`Stopped: ${err && err.message ? err.message : String(err)}`);
  }
}

async function prefillFromCoordinator() {
  const infoUrl = document.body.dataset.infoUrl;
  if (!infoUrl) return;
  try {
    const resp = await network.http(infoUrl, {}, "Read coordinator recovery settings");
    if (!resp.ok) return;
    const info = await resp.json();
    const coord = byId("recover-coordinator");
    if (coord && !coord.value) coord.value = info.coordinator_pubkey || info.pubkey || "";
    const relays = byId("recover-relays");
    if (relays && !relays.value && Array.isArray(info.relays)) {
      relays.value = info.relays.join("\n");
    }
  } catch (_) {
    // Coordinator may be offline; built-in defaults handle that case.
  }
}

document.addEventListener("DOMContentLoaded", () => {
  const toggleBtn = byId("recover-toggle-nsec");
  const nsecInput = byId("recover-nsec");
  if (toggleBtn && nsecInput) {
    toggleBtn.addEventListener("click", () => {
      const showing = nsecInput.type === "text";
      nsecInput.type = showing ? "password" : "text";
      toggleBtn.textContent = showing ? "Show" : "Hide";
    });
  }

  const keyFileInput = byId("recover-key-file");
  const keyFileStatus = byId("recover-key-file-status");
  if (keyFileInput && nsecInput) {
    keyFileInput.addEventListener("change", async () => {
      const file = keyFileInput.files && keyFileInput.files[0];
      if (!file) return;
      const key = parseRecoveryKeyText(await file.text());
      nsecInput.value = key;
      if (keyFileStatus) {
        keyFileStatus.textContent = `Loaded recovery key from ${file.name} locally (never uploaded).`;
      }
    });
  }

  const form = byId("recover-form");
  if (form) form.addEventListener("submit", handleSubmit);
  prefillFromCoordinator();
});
