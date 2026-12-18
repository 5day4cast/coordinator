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

const ARKD_DEFAULTS = {
  bitcoin: "https://arkade.computer",
  signet: "https://mutinynet.arkade.sh",
};

const CLAIM_ACTIONS = new Set([
  "broadcast_outcome",
  "broadcast_expiry",
  "broadcast_split",
  "claim_win",
]);

const ARK_REFUND_ACTIONS = new Set(["refund_escrow", "recover_expired_escrow"]);

const DRIVE_BACKUP_FILENAME = "5day4cast recovery key (encrypted).json";
const GOOGLE_OAUTH_DEFAULT_URL = "https://accounts.google.com/o/oauth2/v2/auth";
const GOOGLE_DRIVE_API_DEFAULT_URL = "https://www.googleapis.com";
const GOOGLE_DRIVE_SCOPE = "https://www.googleapis.com/auth/drive.file";

let dynamicControlSeq = 0;

function bindLabelControl(lbl, control, prefix) {
  dynamicControlSeq += 1;
  const id = `recover-dyn-${prefix}-${dynamicControlSeq}`;
  control.id = id;
  lbl.htmlFor = id;
}

async function withBusyButton(button, busyText, work) {
  if (!button) return work();
  const prevText = button.textContent;
  button.disabled = true;
  button.setAttribute("aria-busy", "true");
  if (busyText) button.textContent = busyText;
  try {
    return await work();
  } finally {
    button.disabled = false;
    button.removeAttribute("aria-busy");
    if (busyText) button.textContent = prevText;
  }
}

// If this window was opened as the OAuth 2.0 redirect popup for Google Drive recovery,
// hand the access token back to the opener on the same origin, clear the URL fragment, and close.
if (window.opener && window.location.protocol !== "file:" && window.location.hash) {
  const hashParams = new URLSearchParams(window.location.hash.slice(1));
  if (hashParams.has("state") && (hashParams.has("access_token") || hashParams.has("error"))) {
    const payload = {
      type: "fdc-drive-oauth",
      state: hashParams.get("state") || "",
      access_token: hashParams.get("access_token") || "",
      error: hashParams.get("error") || "",
    };
    try {
      window.history.replaceState(null, "", window.location.pathname + window.location.search);
    } catch (_) {}
    try {
      window.opener.postMessage(payload, window.location.origin);
    } catch (_) {}
    window.close();
  }
}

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

  function openSocket(url) {
    return new WebSocket(url);
  }

  function relayQueryDetailed(url, filters, purpose, timeoutMs = 15000) {
    const done = logEntry("WSS", url, purpose);
    return new Promise((resolve) => {
      const events = [];
      const subId = `recover-${Math.random().toString(36).slice(2, 10)}`;
      let socket = null;
      let settled = false;
      const finish = (note, error = null) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        done(note);
        try {
          if (socket) socket.close();
        } catch (_) {
          // Ignore close errors.
        }
        resolve({ relay: url, events, events_found: events.length, error });
      };
      const timer = setTimeout(
        () => finish(`${events.length} events (timeout)`, "timed out"),
        timeoutMs,
      );
      try {
        socket = openSocket(url);
      } catch (err) {
        const msg = err && err.message ? err.message : String(err);
        finish(`error: ${msg}`, msg);
        return;
      }
      socket.onopen = () => {
        socket.send(JSON.stringify(["REQ", subId, ...filters]));
      };
      const MAX_EVENTS_PER_RELAY = 256;
      const MAX_BYTES_PER_RELAY = 16 * 1024 * 1024;
      let totalBytes = 0;
      socket.onmessage = (msg) => {
        if (typeof msg.data === "string") {
          totalBytes += msg.data.length;
          if (totalBytes > MAX_BYTES_PER_RELAY) {
            finish(`${events.length} events (byte limit)`);
            return;
          }
        }
        let parsed;
        try {
          parsed = JSON.parse(msg.data);
        } catch (_) {
          return;
        }
        if (!Array.isArray(parsed) || parsed[1] !== subId) return;
        if (parsed[0] === "EVENT" && parsed[2]) {
          events.push(parsed[2]);
          if (events.length >= MAX_EVENTS_PER_RELAY) {
            finish(`${events.length} events (limit)`);
          }
        }
        if (parsed[0] === "EOSE") {
          finish(`${events.length} events`);
        }
        if (parsed[0] === "CLOSED") {
          const reason = typeof parsed[2] === "string" && parsed[2] ? parsed[2] : "closed subscription";
          finish(`${events.length} events (${reason})`, events.length === 0 ? reason : null);
        }
      };
      socket.onerror = () => finish("connection error", "connection error");
      socket.onclose = () => finish(`${events.length} events`);
    });
  }

  async function relayQuery(url, filters, purpose, timeoutMs = 15000) {
    const res = await relayQueryDetailed(url, filters, purpose, timeoutMs);
    return res.events;
  }

  function relayPublish(url, events, purpose) {
    const done = logEntry("WSS", url, purpose);
    return new Promise((resolve) => {
      const pending = new Map();
      for (const ev of events) {
        const dTag = Array.isArray(ev.tags)
          ? (ev.tags.find((t) => Array.isArray(t) && t[0] === "d") || [])[1] || null
          : null;
        pending.set(ev.id, dTag);
      }
      let accepted = 0;
      const refused = [];
      let socket = null;
      let settled = false;
      const finish = (note, error = null) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        done(note);
        try {
          if (socket) socket.close();
        } catch (_) {
          // Ignore close errors.
        }
        resolve({ relay: url, accepted, refused, error });
      };
      const timer = setTimeout(() => {
        for (const [id, dTag] of pending.entries()) {
          refused.push({ id, d_tag: dTag, reason: "timed out waiting for OK" });
        }
        finish(`${accepted} accepted, ${refused.length} refused (timeout)`);
      }, 20000);
      try {
        socket = openSocket(url);
      } catch (err) {
        const msg = err && err.message ? err.message : String(err);
        finish(`error: ${msg}`, msg);
        return;
      }
      socket.onopen = () => {
        for (const ev of events) {
          socket.send(JSON.stringify(["EVENT", ev]));
        }
      };
      socket.onmessage = (msg) => {
        let parsed;
        try {
          parsed = JSON.parse(msg.data);
        } catch (_) {
          return;
        }
        if (!Array.isArray(parsed) || parsed[0] !== "OK") return;
        const id = String(parsed[1] || "");
        if (!pending.has(id)) return;
        const dTag = pending.get(id);
        pending.delete(id);
        if (parsed[2] === true) {
          accepted += 1;
        } else {
          refused.push({
            id,
            d_tag: dTag,
            reason: typeof parsed[3] === "string" && parsed[3] ? parsed[3] : "refused",
          });
        }
        if (pending.size === 0) {
          finish(`${accepted} accepted, ${refused.length} refused`);
        }
      };
      socket.onerror = () => finish("connection error", "connection error");
      socket.onclose = () => {
        if (pending.size > 0) {
          for (const [id, dTag] of pending.entries()) {
            refused.push({ id, d_tag: dTag, reason: "relay closed connection before OK" });
          }
        }
        finish(`${accepted} accepted, ${refused.length} refused`);
      };
    });
  }

  return { http, relayQuery, relayQueryDetailed, relayPublish };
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

function normalizeRelayUrl(raw) {
  return String(raw || "").trim().replace(/\/+$/, "");
}

function mergeRelaysInOrder(groups) {
  const seen = new Set();
  const ordered = [];
  for (const [source, list] of groups) {
    for (const raw of list || []) {
      const url = normalizeRelayUrl(raw);
      if (!url || seen.has(url)) continue;
      seen.add(url);
      ordered.push({ url, source });
    }
  }
  return ordered;
}

async function queryRelaysDetailed(relays, filters, purpose, timeoutMs = 15000) {
  const results = await Promise.all(
    relays.map((url) => network.relayQueryDetailed(url, filters, purpose, timeoutMs)),
  );
  const seenIds = new Set();
  const events = [];
  for (const res of results) {
    for (const ev of res.events) {
      const dedupeKey = ev && ev.id ? `${ev.id}:${ev.sig || ""}` : "";
      if (dedupeKey && seenIds.has(dedupeKey)) continue;
      if (dedupeKey) seenIds.add(dedupeKey);
      events.push(ev);
    }
  }
  return { events, reports: results };
}

function renderRelayTrialReport(trials, nip65Summary) {
  const section = byId("recover-relay-report-section");
  const host = byId("recover-relay-report");
  if (!section || !host) return;
  host.replaceChildren();
  if (trials.length === 0 && !nip65Summary) {
    section.hidden = true;
    return;
  }
  section.hidden = false;
  if (nip65Summary) {
    const summaryEl = document.createElement("p");
    summaryEl.className = "hint";
    summaryEl.textContent = nip65Summary;
    host.append(summaryEl);
  }
  const list = document.createElement("ul");
  list.className = "relay-trial-list";
  for (const item of trials) {
    const li = document.createElement("li");
    li.dataset.relay = item.url;
    li.dataset.source = item.source;
    const statusParts = [];
    if (item.events > 0 || item.errors.length === 0) {
      statusParts.push(`${item.events} event${item.events === 1 ? "" : "s"}`);
    }
    if (item.errors.length > 0) {
      statusParts.push(`error: ${item.errors.join("; ")}`);
    }
    li.textContent = `${item.url} (${item.source}): ${statusParts.join(", ")}`;
    list.append(li);
  }
  host.append(list);
}

async function queryRelays(relays, filters, purpose) {
  const { events } = await queryRelaysDetailed(relays, filters, purpose);
  return events;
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

async function esploraTxHex(esplora, txid, purpose) {
  const resp = await esploraGet(esplora, `/tx/${txid}/hex`, purpose);
  if (!resp) {
    throw new Error(`transaction ${txid} was not found on Esplora`);
  }
  return (await resp.text()).trim();
}

async function esploraTxStatus(esplora, txid, purpose) {
  const resp = await esploraGet(esplora, `/tx/${txid}/status`, purpose);
  if (!resp) return null;
  return resp.json();
}

async function esploraOutspend(esplora, txid, vout, purpose) {
  const resp = await esploraGet(esplora, `/tx/${txid}/outspend/${vout}`, purpose);
  if (!resp) return null;
  return resp.json();
}

async function esploraBroadcastRaw(esplora, hex, txid, purpose) {
  // text/plain is a CORS-safelisted simple request (avoids OPTIONS preflight on mempool.space).
  const resp = await network.http(
    `${esplora}/tx`,
    {
      method: "POST",
      headers: { "Content-Type": "text/plain" },
      body: hex,
    },
    purpose,
  );
  const body = await resp.text();
  if (!resp.ok) {
    throw new Error(`broadcast of ${txid} refused: ${body}`);
  }
  return body.trim();
}

async function esploraBroadcastPackage(esplora, parentTxid, parentHex, childTxid, childHex, purpose) {
  // text/plain is a CORS-safelisted simple request (avoids OPTIONS preflight on mempool.space / mutinynet.com).
  const resp = await network.http(
    `${esplora}/txs/package`,
    {
      method: "POST",
      headers: { "Content-Type": "text/plain" },
      body: JSON.stringify([parentHex, childHex]),
    },
    purpose,
  );
  const body = await resp.text();
  if (resp.ok) {
    let packageMsg = null;
    try {
      const parsed = JSON.parse(body);
      if (parsed && typeof parsed.package_msg === "string") {
        packageMsg = parsed.package_msg;
      }
    } catch (_) {
      // Non-JSON 200 response means accepted.
    }
    if (packageMsg && packageMsg !== "success") {
      throw new Error(`package of ${parentTxid} and ${childTxid} refused: ${packageMsg}`);
    }
    return { method: "package", body };
  }
  if (resp.status !== 404 && resp.status !== 405) {
    throw new Error(`package of ${parentTxid} and ${childTxid} refused: ${body}`);
  }
  const existing = await esploraTxStatus(
    esplora,
    parentTxid,
    `Check if parent transaction ${parentTxid.slice(0, 12)}… is already on chain`,
  );
  if (!existing) {
    await esploraBroadcastRaw(esplora, parentHex, parentTxid, `Broadcast parent ${parentTxid.slice(0, 12)}…`);
  }
  await esploraBroadcastRaw(esplora, childHex, childTxid, `Broadcast CPFP child ${childTxid.slice(0, 12)}…`);
  return { method: "sequential", body: "" };
}

async function loadVerifiedFeeCoin(esplora, utxoStr) {
  const trimmed = String(utxoStr || "").trim();
  const match = /^([0-9a-fA-F]{64}):(\d+)$/.exec(trimmed);
  if (!match) {
    throw new Error("Enter the fee coin outpoint as txid:vout (64-char hex txid and output index).");
  }
  const txid = match[1].toLowerCase();
  const vout = Number(match[2]);
  const status = await esploraTxStatus(
    esplora,
    txid,
    `Check confirmation status of fee coin ${txid.slice(0, 12)}…:${vout}`,
  );
  if (!status || !status.confirmed) {
    throw new Error(
      `Fee coin ${txid}:${vout} is not confirmed yet: a CPFP child can only pay from a confirmed coin.`,
    );
  }
  const outspend = await esploraOutspend(
    esplora,
    txid,
    vout,
    `Check if fee coin ${txid.slice(0, 12)}…:${vout} is unspent`,
  );
  if (outspend && outspend.spent) {
    throw new Error(
      `Fee coin ${txid}:${vout} is already spent${outspend.txid ? ` by ${outspend.txid}` : ""}.`,
    );
  }
  const fundingTxHex = await esploraTxHex(
    esplora,
    txid,
    `Read funding transaction for fee coin ${txid.slice(0, 12)}…`,
  );
  return { outpoint: `${txid}:${vout}`, fundingTxHex };
}

function renderTxSummaryDl(txData, label, extraRows = []) {
  const dl = document.createElement("dl");
  dl.className = "preview-dl";
  const addRow = (k, v) => {
    const dt = document.createElement("dt");
    dt.textContent = k;
    const dd = document.createElement("dd");
    dd.textContent = v;
    dl.append(dt, dd);
  };
  addRow("Transaction", label ? `${label} (${txData.txid})` : String(txData.txid));
  const inputSummary = (txData.inputs || [])
    .map((inp) => `${inp.txid}:${inp.vout}`)
    .join(", ");
  addRow("Inputs", inputSummary || "(none)");
  const outputSummary = (txData.outputs || [])
    .map((out) => `${formatSats(out.value_sat)} → ${out.address || out.script_pubkey}`)
    .join("\n");
  addRow("Outputs", outputSummary || "(none)");
  for (const [k, v] of extraRows) {
    addRow(k, v);
  }
  return dl;
}

function renderCpfpBumpSection(container, wasm, esplora, step, defaultFeeRate = 5, openByDefault = false) {
  const details = document.createElement("details");
  details.className = "cpfp-bump-details";
  if (openByDefault) details.open = true;

  const summary = document.createElement("summary");
  summary.textContent = `Fee-bump ${step.label || "anchored transaction"} with a CPFP child`;
  details.append(summary);

  const hint = document.createElement("p");
  hint.className = "hint";
  hint.textContent =
    "Provide one confirmed P2WPKH or single-key P2TR coin (txid:vout) and its WIF private key. The key is used only inside WebAssembly, wiped immediately, and never sent anywhere.";
  details.append(hint);

  const form = document.createElement("form");
  form.className = "claim-form cpfp-form";

  const makeField = (labelText, name, value, placeholder, type = "text") => {
    const wrap = document.createElement("div");
    wrap.className = "field";
    const lbl = document.createElement("label");
    lbl.textContent = labelText;
    const inp = document.createElement("input");
    inp.type = type;
    inp.name = name;
    inp.value = value;
    inp.placeholder = placeholder || "";
    inp.autocomplete = "off";
    inp.spellcheck = false;
    bindLabelControl(lbl, inp, name);
    wrap.append(lbl, inp);
    form.append(wrap);
    return inp;
  };

  const utxoInput = makeField("Fee coin outpoint (txid:vout)", "fee_utxo", "", "txid:0");
  const keyInput = makeField("Fee key (WIF)", "fee_key_wif", "", "c… / K… / L…", "password");
  const rateInput = makeField(
    "Target package fee rate (sat/vB)",
    "cpfp_fee_rate",
    String(defaultFeeRate || 5),
    "5",
  );
  const changeInput = makeField(
    "Change address (optional — defaults to the fee coin's own address)",
    "fee_change",
    "",
    "bc1… or tb1…",
  );

  const previewBtn = document.createElement("button");
  previewBtn.type = "submit";
  previewBtn.className = "btn btn-secondary";
  previewBtn.dataset.action = "preview-cpfp";
  previewBtn.textContent = "Preview CPFP child";
  form.append(previewBtn);

  const host = document.createElement("div");
  host.className = "cpfp-preview-host";
  details.append(form, host);

  form.addEventListener("submit", async (ev) => {
    ev.preventDefault();
    host.replaceChildren();
    const utxoVal = utxoInput.value.trim();
    const wifVal = keyInput.value.trim();
    const rateVal = Number(rateInput.value || "5");
    const changeVal = changeInput.value.trim();
    // Wipe the WIF input immediately before any async work or WASM call.
    keyInput.value = "";
    try {
      if (!utxoVal) {
        throw new Error("Enter the fee coin outpoint (txid:vout).");
      }
      if (!wifVal) {
        throw new Error("Enter the fee coin's WIF private key.");
      }
      const { outpoint, fundingTxHex } = await loadVerifiedFeeCoin(esplora, utxoVal);
      const child = wasm.call({
        op: "bump_tx",
        parent_hex: step.hex,
        parent_fee_sat: step.fee_sat != null ? step.fee_sat : 0,
        fee_rate_sat_vb: rateVal,
        fee_utxo: outpoint,
        funding_tx_hex: fundingTxHex,
        fee_key_wif: wifVal,
        change_address: changeVal,
      });

      const box = document.createElement("div");
      box.className = "preview-box cpfp-preview-box";
      const h4 = document.createElement("h4");
      h4.textContent = "CPFP package preview — nothing is broadcast until you click Broadcast package";
      box.append(h4);

      const extraRows = [
        [
          "Package fee",
          `${formatSats(child.package_fee_sat)} total (child pays ${formatSats(child.child_fee_sat)}, ~${child.effective_sat_vb.toFixed(1)} sat/vB over ${child.package_vsize} vB)`,
        ],
      ];
      box.append(renderTxSummaryDl(child, "CPFP child", extraRows));

      const hexLabel = document.createElement("label");
      hexLabel.textContent = "Raw CPFP child hex";
      const hexArea = document.createElement("textarea");
      hexArea.className = "tx-hex";
      hexArea.readOnly = true;
      hexArea.value = child.hex;
      bindLabelControl(hexLabel, hexArea, "cpfp-hex");
      box.append(hexLabel, hexArea);

      const actions = document.createElement("div");
      actions.className = "actions";

      const broadcastPkgBtn = document.createElement("button");
      broadcastPkgBtn.type = "button";
      broadcastPkgBtn.className = "btn btn-primary";
      broadcastPkgBtn.dataset.action = "broadcast-package";
      broadcastPkgBtn.textContent = "Broadcast package (parent + CPFP child)";

      const copyPkgBtn = document.createElement("button");
      copyPkgBtn.type = "button";
      copyPkgBtn.className = "btn btn-secondary";
      copyPkgBtn.dataset.action = "copy-package";
      copyPkgBtn.textContent = "Copy package JSON";

      const logEl = document.createElement("pre");
      logEl.className = "broadcast-log";

      copyPkgBtn.addEventListener("click", async () => {
        const pkgJson = JSON.stringify([child.parent_hex, child.hex]);
        try {
          await navigator.clipboard.writeText(pkgJson);
          copyPkgBtn.textContent = "Copied package JSON";
        } catch (_) {
          logEl.textContent = `Package JSON:\n${pkgJson}`;
        }
      });

      broadcastPkgBtn.addEventListener("click", async () => {
        broadcastPkgBtn.disabled = true;
        try {
          const res = await esploraBroadcastPackage(
            esplora,
            child.parent_txid,
            child.parent_hex,
            child.txid,
            child.hex,
            `Broadcast CPFP package (${child.parent_txid.slice(0, 12)}… + ${child.txid.slice(0, 12)}…)`,
          );
          logEl.textContent = `Broadcast package (${res.method}): parent ${child.parent_txid} + child ${child.txid}`;
        } catch (err) {
          logEl.textContent = `Package broadcast error: ${err && err.message ? err.message : String(err)}`;
          broadcastPkgBtn.disabled = false;
        }
      });

      actions.append(broadcastPkgBtn, copyPkgBtn);
      box.append(actions, logEl);
      host.append(box);
    } catch (err) {
      const errEl = document.createElement("p");
      errEl.className = "warning-banner";
      errEl.textContent = `Cannot build CPFP child: ${err && err.message ? err.message : String(err)}`;
      host.append(errEl);
    }
  });

  container.append(details);
}

function renderPreview(container, wasm, esplora, plan, defaultFeeRate = 2) {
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

  for (const unc of plan.unconfirmed || []) {
    const p = document.createElement("p");
    p.className = "hint";
    p.textContent = `In mempool: ${unc.label} (${unc.txid}) — ${unc.bump || "unconfirmed"}`;
    box.append(p);
    if (unc.bump_status && unc.bump_status.kind === "anchor") {
      renderCpfpBumpSection(box, wasm, esplora, unc, Math.max(defaultFeeRate, 5), true);
    }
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
    bindLabelControl(hexLabel, hexArea, "tx-hex");
    box.append(hexLabel, hexArea);

    if (step.bump_status && step.bump_status.kind === "anchor") {
      renderCpfpBumpSection(box, wasm, esplora, step, Math.max(defaultFeeRate, 5), false);
    }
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

function createArkdClient(baseUrl) {
  const base = String(baseUrl || "").replace(/\/+$/, "");
  let cachedInfo = null;

  async function getInfo(force = false) {
    if (cachedInfo && !force) return cachedInfo;
    const resp = await network.http(`${base}/v1/info`, {}, "Read Arkade server info");
    if (!resp.ok) {
      throw new Error(`arkd /v1/info returned HTTP ${resp.status}: ${await resp.text()}`);
    }
    cachedInfo = await resp.json();
    return cachedInfo;
  }

  async function getVtxos(scriptHex) {
    const url = `${base}/v1/indexer/vtxos?scripts=${encodeURIComponent(scriptHex)}`;
    const resp = await network.http(url, {}, "Check Arkade escrow VTXO state");
    if (!resp.ok) {
      throw new Error(`arkd /v1/indexer/vtxos returned HTTP ${resp.status}: ${await resp.text()}`);
    }
    return resp.json();
  }

  async function getVtxoChain(txid, vout) {
    const all = [];
    let pageToken = "";
    for (let page = 0; page < 32; page += 1) {
      const qs = pageToken ? `?page_token=${encodeURIComponent(pageToken)}` : "";
      const url = `${base}/v1/indexer/vtxo/${encodeURIComponent(txid)}/${vout}/chain${qs}`;
      const resp = await network.http(url, {}, "Read Arkade escrow ancestry chain");
      if (!resp.ok) {
        throw new Error(`arkd /v1/indexer/vtxo/chain returned HTTP ${resp.status}: ${await resp.text()}`);
      }
      const data = await resp.json();
      if (Array.isArray(data.chain)) all.push(...data.chain);
      pageToken = data.nextPageToken || data.next_page_token || "";
      if (!pageToken) break;
    }
    return { chain: all };
  }

  async function getVirtualTxs(txids) {
    const txs = [];
    for (let i = 0; i < txids.length; i += 20) {
      const chunk = txids.slice(i, i + 20);
      const url = `${base}/v1/indexer/virtualTx/${chunk.map(encodeURIComponent).join(",")}`;
      const resp = await network.http(url, {}, "Read Arkade virtual transaction PSBTs");
      if (!resp.ok) {
        throw new Error(`arkd /v1/indexer/virtualTx returned HTTP ${resp.status}: ${await resp.text()}`);
      }
      const data = await resp.json();
      if (Array.isArray(data.txs)) txs.push(...data.txs);
    }
    return { txs };
  }

  async function postJson(path, body, purpose) {
    const send = async (info) => {
      const headers = { "Content-Type": "application/json" };
      if (info && info.digest) headers["x-digest"] = info.digest;
      return network.http(
        `${base}${path}`,
        { method: "POST", headers, body: JSON.stringify(body) },
        purpose,
      );
    };
    let info = await getInfo(false);
    let resp = await send(info);
    if (!resp.ok) {
      const text = await resp.text();
      if (text.includes("DIGEST_MISMATCH")) {
        info = await getInfo(true);
        resp = await send(info);
        if (resp.ok) {
          const okText = await resp.text();
          return okText ? JSON.parse(okText) : {};
        }
        const retryText = await resp.text();
        const err = new Error(`arkd ${path} failed (${resp.status}): ${retryText}`);
        err.responseText = retryText;
        throw err;
      }
      const err = new Error(`arkd ${path} failed (${resp.status}): ${text}`);
      err.responseText = text;
      throw err;
    }
    const okText = await resp.text();
    return okText ? JSON.parse(okText) : {};
  }

  async function openBatchEvents(topics, signal) {
    const info = await getInfo(false);
    const params = new URLSearchParams();
    for (const topic of topics) params.append("topics", topic);
    const headers = { Accept: "text/event-stream" };
    if (info && info.digest) headers["x-digest"] = info.digest;
    const resp = await network.http(
      `${base}/v1/batch/events?${params.toString()}`,
      { method: "GET", headers, signal },
      "Subscribe to Arkade recovery batch events",
    );
    if (!resp.ok) {
      throw new Error(`arkd /v1/batch/events returned HTTP ${resp.status}: ${await resp.text()}`);
    }
    if (!resp.body) {
      throw new Error("browser did not expose a readable stream for Arkade batch events");
    }
    const reader = resp.body.getReader();
    const decoder = new TextDecoder();
    let buffer = "";

    async function* events() {
      try {
        while (true) {
          const { value, done } = await reader.read();
          if (done) break;
          buffer += decoder.decode(value, { stream: true });
          let idx;
          while ((idx = buffer.indexOf("\n")) !== -1) {
            const line = buffer.slice(0, idx).replace(/\r$/, "");
            buffer = buffer.slice(idx + 1);
            if (!line.startsWith("data:")) continue;
            const payload = line.slice(5).trim();
            if (!payload) continue;
            let parsed;
            try {
              parsed = JSON.parse(payload);
            } catch (_) {
              continue;
            }
            yield parsed;
          }
        }
      } finally {
        try {
          await reader.cancel();
        } catch (_) {
          // Ignore stream cancel errors.
        }
      }
    }

    return events();
  }

  return { getInfo, getVtxos, getVtxoChain, getVirtualTxs, postJson, openBatchEvents };
}

function isRecoverableVtxoError(err) {
  const msg = String((err && (err.responseText || err.message)) || "").toLowerCase();
  return (
    msg.includes("vtxo_recoverable") ||
    msg.includes("recoverable") ||
    msg.includes("swept") ||
    msg.includes("expired")
  );
}

async function runSweptBatchRecovery(wasm, arkd, entryId, destination, info, statusEl) {
  const now = Math.floor(Date.now() / 1000);
  const reg = wasm.call({
    op: "ark_batch_start",
    entry_id: entryId,
    destination,
    info,
    now,
  });
  statusEl.textContent = "Subscribing to Arkade recovery batch stream…";
  const controller = new AbortController();
  const stream = await arkd.openBatchEvents(reg.topics, controller.signal);
  try {
    statusEl.textContent = "Registering recovery intent with Arkade…";
    const regResp = await arkd.postJson(
      "/v1/batch/registerIntent",
      { intent: { proof: reg.proof, message: reg.message } },
      "Register expired-escrow recovery intent",
    );
    const intentId = regResp.intentId || regResp.intent_id;
    if (!intentId) {
      throw new Error("arkd /v1/batch/registerIntent did not return intentId");
    }
    wasm.call({ op: "ark_batch_registered", intent_id: intentId });
    statusEl.textContent = `Recovery intent ${intentId} registered; waiting for next Arkade batch…`;

    for await (const event of stream) {
      const next = wasm.call({ op: "ark_batch_event", event });
      if (next.action === "confirm_registration") {
        statusEl.textContent = "Batch selected recovery intent; confirming registration…";
        await arkd.postJson(
          "/v1/batch/ack",
          { intentId: next.intent_id },
          "Confirm recovery intent in Arkade batch",
        );
      } else if (next.action === "submit_nonces") {
        statusEl.textContent = `Verified batch ${next.batch_id} VTXO tree; submitting MuSig2 nonces…`;
        await arkd.postJson(
          "/v1/batch/tree/submitNonces",
          {
            batchId: next.batch_id,
            pubkey: next.pubkey,
            treeNonces: next.tree_nonces,
          },
          "Submit Arkade batch tree nonces",
        );
      } else if (next.action === "submit_signatures") {
        statusEl.textContent = `Signing batch ${next.batch_id} VTXO tree…`;
        await arkd.postJson(
          "/v1/batch/tree/submitSignatures",
          {
            batchId: next.batch_id,
            pubkey: next.pubkey,
            treeSignatures: next.tree_signatures,
          },
          "Submit Arkade batch tree signatures",
        );
      } else if (next.action === "finalized") {
        controller.abort();
        return next;
      }
    }
    throw new Error("Arkade batch event stream closed before finalization");
  } finally {
    controller.abort();
  }
}

function renderArkRefundCardSection(card, wasm, report, escrowTarget, defaultArkdUrl) {
  const form = document.createElement("form");
  form.className = "claim-form ark-refund-form";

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
    bindLabelControl(lbl, inp, name);
    wrap.append(lbl, inp);
    form.append(wrap);
    return inp;
  };

  const destInput = makeField(
    "Destination Ark address (ark1… or tark1…)",
    "ark_destination",
    "",
    "ark1… or tark1…",
  );
  const arkdInput = makeField(
    "Arkade server URL",
    "arkd_url",
    defaultArkdUrl || "",
    "https://arkade.computer or https://mutinynet.arkade.sh",
  );

  const previewBtn = document.createElement("button");
  previewBtn.type = "submit";
  previewBtn.className = "btn btn-primary";
  previewBtn.textContent = "Preview refund";
  form.append(previewBtn);

  const previewHost = document.createElement("div");
  card.append(form, previewHost);

  form.addEventListener("submit", async (ev) => {
    ev.preventDefault();
    previewHost.replaceChildren();
    const destination = destInput.value.trim();
    const arkdUrl = arkdInput.value.trim();
    if (!destination) {
      const errEl = document.createElement("p");
      errEl.className = "warning-banner";
      errEl.textContent = "Enter a destination Ark address (ark1… or tark1…).";
      previewHost.append(errEl);
      return;
    }
    if (!arkdUrl) {
      const errEl = document.createElement("p");
      errEl.className = "warning-banner";
      errEl.textContent = "Enter an Arkade server URL.";
      previewHost.append(errEl);
      return;
    }
    try {
      const arkd = createArkdClient(arkdUrl);
      const info = await arkd.getInfo(true);
      const vtxosResp = await arkd.getVtxos(escrowTarget.script_pubkey_hex);
      const list = Array.isArray(vtxosResp.vtxos) ? vtxosResp.vtxos : [];
      const matched = list.find(
        (v) => v.outpoint && `${v.outpoint.txid}:${v.outpoint.vout || 0}` === escrowTarget.outpoint,
      );
      if (!matched) {
        throw new Error(`arkd at ${arkdUrl} does not list escrow VTXO ${escrowTarget.outpoint}`);
      }
      const now = Math.floor(Date.now() / 1000);
      const prep = wasm.call({
        op: "ark_refund_prepare",
        entry_id: report.entry_id,
        destination,
        info,
        vtxo: matched,
        now,
      });

      const box = document.createElement("div");
      box.className = "tx-preview";
      const h4 = document.createElement("h4");
      h4.textContent =
        prep.mode === "live"
          ? "Preview: Live Arkade escrow refund"
          : "Preview: Expired Arkade escrow recovery batch";
      const summary = document.createElement("p");
      summary.textContent =
        prep.mode === "live"
          ? `Refund ${formatSats(prep.amount_sat)} to ${prep.destination} (Ark tx ${prep.ark_txid}).`
          : `VTXO expired/swept: recover ${formatSats(prep.amount_sat)} to ${prep.destination} in the next Arkade batch.`;
      const actionRow = document.createElement("div");
      actionRow.className = "tx-actions";
      const submitBtn = document.createElement("button");
      submitBtn.type = "button";
      submitBtn.className = "btn btn-primary";
      submitBtn.textContent = "Submit refund to Arkade";
      const resultEl = document.createElement("p");
      resultEl.className = "hint";
      actionRow.append(submitBtn);
      box.append(h4, summary, actionRow, resultEl);
      previewHost.append(box);

      submitBtn.addEventListener("click", async () => {
        submitBtn.disabled = true;
        try {
          if (prep.mode === "swept") {
            const done = await runSweptBatchRecovery(
              wasm,
              arkd,
              report.entry_id,
              destination,
              info,
              resultEl,
            );
            resultEl.className = "status";
            resultEl.textContent = `Recovered ${formatSats(done.amount_sat)} into ${done.swap_vtxo} (batch ${done.batch_id}, commitment ${done.commitment_txid}).`;
            return;
          }

          resultEl.textContent = "Submitting signed refund transaction to Arkade…";
          let submitted;
          try {
            submitted = await arkd.postJson(
              "/v1/tx/submit",
              {
                signedArkTx: prep.signed_ark_tx,
                checkpointTxs: prep.checkpoint_txs,
              },
              "Submit Arkade escrow refund transaction",
            );
          } catch (submitErr) {
            if (isRecoverableVtxoError(submitErr)) {
              resultEl.textContent =
                "Escrow VTXO was swept; falling back to Arkade recovery batch…";
              const done = await runSweptBatchRecovery(
                wasm,
                arkd,
                report.entry_id,
                destination,
                info,
                resultEl,
              );
              resultEl.className = "status";
              resultEl.textContent = `Recovered ${formatSats(done.amount_sat)} into ${done.swap_vtxo} (batch ${done.batch_id}, commitment ${done.commitment_txid}).`;
              return;
            }
            throw submitErr;
          }

          const signedCheckpoints =
            submitted.signedCheckpointTxs || submitted.signed_checkpoint_txs || [];
          const finalArkTx =
            submitted.finalArkTx || submitted.final_ark_tx || "";
          const arkTxid = submitted.arkTxid || submitted.ark_txid || prep.ark_txid;
          resultEl.textContent = "Verifying and countersigning checkpoint transaction locally…";
          const finalized = wasm.call({
            op: "ark_refund_sign_checkpoints",
            entry_id: report.entry_id,
            expected_ark_tx: prep.signed_ark_tx,
            final_ark_tx: finalArkTx,
            expected_checkpoint_txs: prep.checkpoint_txs,
            signed_checkpoint_txs: signedCheckpoints,
          });
          resultEl.textContent = "Finalizing refund with Arkade…";
          await arkd.postJson(
            "/v1/tx/finalize",
            {
              arkTxid,
              finalCheckpointTxs: finalized.final_checkpoint_txs,
            },
            "Finalize Arkade escrow refund checkpoint",
          );
          resultEl.className = "status";
          resultEl.textContent = `Refunded ${formatSats(prep.amount_sat)} to ${prep.destination} in Ark transaction ${arkTxid}.`;
        } catch (err) {
          resultEl.className = "warning-banner";
          resultEl.textContent = `Arkade refund failed: ${err && err.message ? err.message : String(err)}`;
          submitBtn.disabled = false;
        }
      });
    } catch (err) {
      const errEl = document.createElement("p");
      errEl.className = "warning-banner";
      errEl.textContent = `Cannot prepare Arkade refund: ${err && err.message ? err.message : String(err)}`;
      previewHost.append(errEl);
    }
  });
}

function renderArkUnrollCardSection(card, wasm, esplora, report, escrowTarget, defaultArkdUrl) {
  const details = document.createElement("details");
  details.className = "ark-unroll-details";
  if (Array.isArray(report.now) && report.now.includes("unroll")) {
    details.open = true;
  }

  const summary = document.createElement("summary");
  summary.textContent = "Unroll escrow on chain (without Arkade server)";
  details.append(summary);

  const hint = document.createElement("p");
  hint.className = "hint";
  hint.textContent =
    "Publish the escrow's virtual transactions to Bitcoin L1, then sweep the unilateral refund leaf once its relative timelock expires. Nothing is broadcast until you click Broadcast.";
  details.append(hint);

  const form = document.createElement("form");
  form.className = "claim-form ark-unroll-form";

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
    bindLabelControl(lbl, inp, name);
    wrap.append(lbl, inp);
    form.append(wrap);
    return inp;
  };

  const arkdInput = makeField(
    "Arkade server URL (for virtual tx ancestry before unroll)",
    "unroll_arkd_url",
    defaultArkdUrl || "",
    "https://arkade.computer or https://mutinynet.arkade.sh",
  );
  const destInput = makeField(
    "Destination Bitcoin address (for final sweep after timelock)",
    "unroll_destination",
    "",
    "bc1… or tb1…",
  );
  const feeInput = makeField("Sweep fee rate (sat/vB)", "unroll_fee_rate", "2", "2");

  const previewBtn = document.createElement("button");
  previewBtn.type = "submit";
  previewBtn.className = "btn btn-secondary";
  previewBtn.dataset.action = "preview-unroll";
  previewBtn.textContent = "Preview unroll step";
  form.append(previewBtn);

  const host = document.createElement("div");
  host.className = "unroll-preview-host";
  details.append(form, host);
  card.append(details);

  form.addEventListener("submit", async (ev) => {
    ev.preventDefault();
    host.replaceChildren();
    const arkdUrl = arkdInput.value.trim();
    const destAddr = destInput.value.trim();
    const feeRate = Number(feeInput.value || "2");
    const [escrowTxid, escrowVoutStr] = String(escrowTarget.outpoint || "").split(":");
    const escrowVout = Number(escrowVoutStr || "0");

    try {
      // 1. Check whether the escrow output is already on chain.
      const escrowStatus = await esploraTxStatus(
        esplora,
        escrowTxid,
        `Check if escrow output ${escrowTxid.slice(0, 12)}… is on chain`,
      );
      if (escrowStatus) {
        if (!escrowStatus.confirmed || escrowStatus.block_height == null) {
          const p = document.createElement("p");
          p.className = "hint";
          p.textContent = `The escrow output ${escrowTarget.outpoint} is in the mempool; wait for it to confirm before sweeping.`;
          host.append(p);
          return;
        }
        const outspend = await esploraOutspend(
          esplora,
          escrowTxid,
          escrowVout,
          `Check if on-chain escrow ${escrowTarget.outpoint} is spent`,
        );
        if (outspend && outspend.spent) {
          const p = document.createElement("p");
          p.className = "hint";
          p.textContent = `The escrow output was already spent${outspend.txid ? ` by ${outspend.txid}` : ""}.`;
          host.append(p);
          return;
        }
        const tipHashResp = await esploraGet(esplora, "/blocks/tip/hash", "Read current block tip hash");
        const tipHash = (await tipHashResp.text()).trim();
        const tipBlockResp = await esploraGet(esplora, `/block/${tipHash}`, "Read current block header");
        const tipBlock = await tipBlockResp.json();
        const tipHeight = Number(tipBlock.height || 0);
        const tipMtp = Number(tipBlock.mediantime || 0);
        const confirmedHeight = Number(escrowStatus.block_height);

        let ready = true;
        if (escrowTarget.unilateral_refund_delay_blocks != null) {
          const opens = confirmedHeight + Number(escrowTarget.unilateral_refund_delay_blocks);
          if (tipHeight + 1 < opens) {
            ready = false;
            const p = document.createElement("p");
            p.className = "hint";
            p.textContent = `The escrow confirmed at block ${confirmedHeight}. Your unilateral refund leaf opens at block ${opens} (current tip: ${tipHeight}).`;
            host.append(p);
          }
        } else if (escrowTarget.unilateral_refund_delay_secs != null) {
          const prevHeight = Math.max(0, confirmedHeight - 1);
          const prevHashResp = await esploraGet(
            esplora,
            `/block-height/${prevHeight}`,
            `Read block hash at height ${prevHeight}`,
          );
          const prevHash = (await prevHashResp.text()).trim();
          const prevBlockResp = await esploraGet(
            esplora,
            `/block/${prevHash}`,
            `Read block header at height ${prevHeight}`,
          );
          const prevBlock = await prevBlockResp.json();
          const opensAt =
            Number(prevBlock.mediantime || 0) + Number(escrowTarget.unilateral_refund_delay_secs);
          if (tipMtp < opensAt) {
            ready = false;
            const p = document.createElement("p");
            p.className = "hint";
            p.textContent = `The escrow confirmed at block ${confirmedHeight}. Your unilateral refund leaf opens once chain median time passes ${formatTime(opensAt)}.`;
            host.append(p);
          }
        }
        if (!ready) return;

        if (!destAddr) {
          const p = document.createElement("p");
          p.className = "hint";
          p.textContent =
            "Your unilateral refund leaf is open! Enter a destination Bitcoin address above and click Preview unroll step to build the sweep transaction.";
          host.append(p);
          return;
        }

        const sweep = wasm.call({
          op: "unroll_sweep_tx",
          entry_id: report.entry_id,
          address: destAddr,
          fee_rate_sat_vb: feeRate,
        });

        const box = document.createElement("div");
        box.className = "preview-box unroll-sweep-preview";
        const h4 = document.createElement("h4");
        h4.textContent = "Unilateral sweep preview — nothing is broadcast until you click Broadcast sweep";
        box.append(h4);
        box.append(
          renderTxSummaryDl(sweep, "Unilateral refund sweep", [
            [
              "Fee",
              `${formatSats(sweep.fee_sat)} (~${(sweep.fee_sat / Math.max(sweep.vsize, 1)).toFixed(1)} sat/vB, ${sweep.vsize} vB)`,
            ],
          ]),
        );

        const hexLabel = document.createElement("label");
        hexLabel.textContent = "Raw sweep transaction hex";
        const hexArea = document.createElement("textarea");
        hexArea.className = "tx-hex";
        hexArea.readOnly = true;
        hexArea.value = sweep.hex;
        bindLabelControl(hexLabel, hexArea, "sweep-hex");
        box.append(hexLabel, hexArea);

        const actions = document.createElement("div");
        actions.className = "actions";
        const broadcastBtn = document.createElement("button");
        broadcastBtn.type = "button";
        broadcastBtn.className = "btn btn-primary";
        broadcastBtn.dataset.action = "broadcast-unroll-sweep";
        broadcastBtn.textContent = "Broadcast unilateral sweep";

        const copyBtn = document.createElement("button");
        copyBtn.type = "button";
        copyBtn.className = "btn btn-secondary";
        copyBtn.textContent = "Copy sweep hex";

        const logEl = document.createElement("pre");
        logEl.className = "broadcast-log";

        copyBtn.addEventListener("click", async () => {
          try {
            await navigator.clipboard.writeText(sweep.hex);
            copyBtn.textContent = "Copied sweep hex";
          } catch (_) {
            logEl.textContent = "Clipboard unavailable — copy from the hex box above.";
          }
        });
        broadcastBtn.addEventListener("click", async () => {
          broadcastBtn.disabled = true;
          try {
            await esploraBroadcastRaw(
              esplora,
              sweep.hex,
              sweep.txid,
              "Broadcast unilateral escrow sweep transaction",
            );
            logEl.textContent = `Broadcast unilateral sweep ${sweep.txid}`;
          } catch (err) {
            logEl.textContent = `Broadcast error: ${err && err.message ? err.message : String(err)}`;
            broadcastBtn.disabled = false;
          }
        });
        actions.append(broadcastBtn, copyBtn);
        box.append(actions, logEl);
        host.append(box);
        return;
      }

      // 2. Escrow output is not on chain yet: load virtual tx ancestry from arkd indexer.
      if (!arkdUrl) {
        throw new Error("Unrolling needs arkd's indexer for the virtual transactions: enter the Arkade server URL.");
      }
      const arkd = createArkdClient(arkdUrl);
      const vtxosResp = await arkd.getVtxos(escrowTarget.script_pubkey_hex);
      const list = Array.isArray(vtxosResp.vtxos) ? vtxosResp.vtxos : [];
      const matched = list.find(
        (v) => v.outpoint && `${v.outpoint.txid}:${v.outpoint.vout || 0}` === escrowTarget.outpoint,
      );
      if (!matched) {
        throw new Error(`arkd at ${arkdUrl} does not list escrow VTXO ${escrowTarget.outpoint}`);
      }
      const commitmentTxids = matched.commitmentTxids || matched.commitment_txids || [];
      const chainResp = await arkd.getVtxoChain(escrowTxid, escrowVout);
      const ordered = wasm.call({
        op: "unroll_chain_txids",
        entry_id: report.entry_id,
        chain: chainResp,
      });
      const vtxResp = await arkd.getVirtualTxs(ordered.ordered_txids);
      const commitmentHexes = [];
      for (const cTxid of commitmentTxids) {
        commitmentHexes.push(
          await esploraTxHex(
            esplora,
            cTxid,
            `Read commitment transaction ${String(cTxid).slice(0, 12)}…`,
          ),
        );
      }
      const tree = wasm.call({
        op: "unroll_finalize_tree",
        entry_id: report.entry_id,
        ordered_txids: ordered.ordered_txids,
        virtual_txs: vtxResp.txs || [],
        commitment_txs: commitmentHexes,
      });

      const box = document.createElement("div");
      box.className = "preview-box unroll-tree-preview";
      const h4 = document.createElement("h4");
      h4.textContent = "Escrow unroll preview — nothing is broadcast until you click Broadcast";
      box.append(h4);

      const finalizedTxs = tree.txs || [];
      let nextStep = null;
      for (const vtx of finalizedTxs) {
        const st = await esploraTxStatus(
          esplora,
          vtx.txid,
          `Check if virtual tx ${vtx.txid.slice(0, 12)}… is on chain`,
        );
        if (st) {
          const doneEl = document.createElement("p");
          doneEl.className = "hint";
          doneEl.textContent = `Already on chain: ${vtx.txid}${st.confirmed ? ` (block ${st.block_height})` : " (in mempool)"}`;
          box.append(doneEl);
          continue;
        }
        nextStep = vtx;
        break;
      }

      if (!nextStep) {
        const doneEl = document.createElement("p");
        doneEl.className = "hint";
        doneEl.textContent = `Every virtual transaction is on chain; once ${escrowTxid} confirms, check unroll status again to sweep it.`;
        box.append(doneEl);
        host.append(box);
        return;
      }

      const stepObj = { ...nextStep, label: "Next virtual transaction" };
      box.append(
        renderTxSummaryDl(stepObj, "Next virtual transaction", [
          ["Fee", stepObj.bump || "0 sat (needs CPFP child spending its anchor)"],
        ]),
      );
      const hexLabel = document.createElement("label");
      hexLabel.textContent = "Raw virtual transaction hex";
      const hexArea = document.createElement("textarea");
      hexArea.className = "tx-hex";
      hexArea.readOnly = true;
      hexArea.value = stepObj.hex;
      bindLabelControl(hexLabel, hexArea, "virtual-hex");
      box.append(hexLabel, hexArea);

      if (stepObj.bump_status && stepObj.bump_status.kind === "anchor") {
        renderCpfpBumpSection(box, wasm, esplora, stepObj, Math.max(feeRate, 5), true);
      } else {
        const actions = document.createElement("div");
        actions.className = "actions";
        const sendBtn = document.createElement("button");
        sendBtn.type = "button";
        sendBtn.className = "btn btn-primary";
        sendBtn.textContent = "Broadcast virtual transaction";
        const logEl = document.createElement("pre");
        logEl.className = "broadcast-log";
        sendBtn.addEventListener("click", async () => {
          sendBtn.disabled = true;
          try {
            await esploraBroadcastRaw(
              esplora,
              stepObj.hex,
              stepObj.txid,
              `Broadcast virtual tx ${stepObj.txid.slice(0, 12)}…`,
            );
            logEl.textContent = `Broadcast virtual tx ${stepObj.txid}`;
          } catch (err) {
            logEl.textContent = `Broadcast error: ${err && err.message ? err.message : String(err)}`;
            sendBtn.disabled = false;
          }
        });
        actions.append(sendBtn);
        box.append(actions, logEl);
      }

      host.append(box);
    } catch (err) {
      const errEl = document.createElement("p");
      errEl.className = "warning-banner";
      errEl.textContent = `Cannot prepare unroll: ${err && err.message ? err.message : String(err)}`;
      host.append(errEl);
    }
  });
}

function renderEntryCard(wasm, esplora, text, report, escrowTarget, defaultArkdUrl) {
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

  const canRefundArk =
    escrowTarget &&
    Array.isArray(report.now) &&
    report.now.some((a) => ARK_REFUND_ACTIONS.has(a));
  if (canRefundArk) {
    renderArkRefundCardSection(card, wasm, report, escrowTarget, defaultArkdUrl);
  }
  if (escrowTarget) {
    renderArkUnrollCardSection(card, wasm, esplora, report, escrowTarget, defaultArkdUrl);
  }

  const hasUnconfirmedContractTx =
    report.location &&
    (report.location.kind === "outcome" || report.location.kind === "split") &&
    report.location.confirmed_height == null;
  const canClaim =
    (Array.isArray(report.now) && report.now.some((a) => CLAIM_ACTIONS.has(a))) ||
    hasUnconfirmedContractTx;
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
    bindLabelControl(lbl, inp, name);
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
    await withBusyButton(previewBtn, "Building preview…", async () => {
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
        renderPreview(previewHost, wasm, esplora, claimed.plan, Number(feeInput.value || "2"));
      } catch (err) {
        const errEl = document.createElement("p");
        errEl.className = "warning-banner";
        errEl.setAttribute("role", "alert");
        errEl.textContent = `Cannot build transaction: ${err && err.message ? err.message : String(err)}`;
        previewHost.append(errEl);
      }
    });
  });

  return card;
}

async function resolveExternalDecryptions(wasm) {
  for (let round = 0; round < 4; round += 1) {
    const { requests } = wasm.call({ op: "pending_decryptions" });
    if (!Array.isArray(requests) || requests.length === 0) {
      return;
    }
    if (!window.nostr || !window.nostr.nip44 || typeof window.nostr.nip44.decrypt !== "function") {
      throw new Error(
        "Your Nostr extension does not support NIP-44 decryption (window.nostr.nip44.decrypt).",
      );
    }
    setStatus(`Asking your Nostr extension to decrypt ${requests.length} record(s)…`);
    const items = [];
    for (const req of requests) {
      try {
        const plaintext = await window.nostr.nip44.decrypt(req.peer_pubkey, req.ciphertext);
        items.push({
          peer_pubkey: req.peer_pubkey,
          ciphertext: req.ciphertext,
          plaintext: String(plaintext),
        });
      } catch (_) {
        // Skip records the extension cannot decrypt; load() will report warnings.
      }
    }
    if (items.length === 0) return;
    wasm.call({ op: "provide_decryptions", items });
  }
}

let loadedDriveBackupText = null;
let loadedDriveBackupSource = "";

function setLoadedDriveBackup(text, sourceLabel) {
  const parsed = JSON.parse(text);
  if (!parsed || parsed.v !== 1 || !parsed.ciphertext || !parsed.npub) {
    throw new Error("Not a valid 5day4cast encrypted recovery key backup JSON file.");
  }
  loadedDriveBackupText = text;
  loadedDriveBackupSource = sourceLabel;
  const wrap = byId("recover-drive-passphrase-wrap");
  if (wrap) wrap.hidden = false;
  const status = byId("recover-drive-file-status");
  if (status) {
    status.textContent = `Loaded encrypted backup (${parsed.npub.slice(0, 14)}… from ${sourceLabel}). Enter your backup passphrase below and click Find my entries.`;
  }
  const passInput = byId("recover-drive-passphrase");
  if (passInput) passInput.focus();
}

function randomOAuthState() {
  const bytes = new Uint8Array(16);
  crypto.getRandomValues(bytes);
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}

function requestDriveAccessToken(clientId, oauthUrl) {
  return new Promise((resolve, reject) => {
    const state = randomOAuthState();
    const redirectUri = `${window.location.origin}${window.location.pathname}`;
    const url = new URL(oauthUrl || GOOGLE_OAUTH_DEFAULT_URL);
    url.searchParams.set("client_id", clientId);
    url.searchParams.set("redirect_uri", redirectUri);
    url.searchParams.set("response_type", "token");
    url.searchParams.set("scope", GOOGLE_DRIVE_SCOPE);
    url.searchParams.set("include_granted_scopes", "false");
    url.searchParams.set("prompt", "select_account");
    url.searchParams.set("state", state);

    const popup = window.open(
      url.toString(),
      "fdc-google-drive-oauth",
      "width=520,height=640",
    );
    if (!popup) {
      reject(new Error("Popup was blocked by your browser. Allow popups or download the backup file from Google Drive and choose it above."));
      return;
    }

    let settled = false;
    const cleanup = () => {
      window.removeEventListener("message", onMessage);
      clearInterval(pollTimer);
      clearTimeout(timeoutTimer);
    };
    const finish = (err, token) => {
      if (settled) return;
      settled = true;
      cleanup();
      if (err) reject(err);
      else resolve(token);
    };
    const onMessage = (ev) => {
      if (ev.origin !== window.location.origin) return;
      const data = ev.data;
      if (!data || data.type !== "fdc-drive-oauth" || data.state !== state) return;
      if (data.error || !data.access_token) {
        finish(new Error(data.error ? `Google sign-in failed: ${data.error}` : "Google sign-in returned no token."));
      } else {
        finish(null, data.access_token);
      }
    };
    window.addEventListener("message", onMessage);
    const pollTimer = setInterval(() => {
      if (popup.closed) {
        finish(new Error("Google sign-in window was closed before completing."));
      }
    }, 300);
    const timeoutTimer = setTimeout(() => {
      try {
        popup.close();
      } catch (_) {}
      finish(new Error("Google sign-in timed out."));
    }, 180000);
  });
}

async function handleDriveLoad() {
  const statusEl = byId("recover-drive-load-status");
  if (window.location.protocol === "file:") {
    const msg =
      "Opened from disk there is no web origin for Google sign-in. Download 5day4cast recovery key (encrypted).json from your Google Drive and choose it above.";
    if (statusEl) statusEl.textContent = msg;
    setStatus(msg);
    return;
  }
  const clientId = (document.body.dataset.googleDriveClientId || "").trim();
  if (!clientId) {
    const msg =
      "Google Drive sign-in is not configured on this origin. Download 5day4cast recovery key (encrypted).json from your Google Drive and choose it above.";
    if (statusEl) statusEl.textContent = msg;
    setStatus(msg);
    return;
  }
  const oauthUrl = (document.body.dataset.googleDriveOauthUrl || GOOGLE_OAUTH_DEFAULT_URL).trim();
  const apiBase = (document.body.dataset.googleDriveApiUrl || GOOGLE_DRIVE_API_DEFAULT_URL)
    .trim()
    .replace(/\/+$/, "");

  try {
    setStatus("Waiting for Google Drive sign-in…");
    const token = await requestDriveAccessToken(clientId, oauthUrl);
    setStatus("Searching your Google Drive for the encrypted recovery key backup…");
    const q = encodeURIComponent(`name = '${DRIVE_BACKUP_FILENAME}' and trashed = false`);
    const listResp = await network.http(
      `${apiBase}/drive/v3/files?q=${q}&fields=files(id,name,modifiedTime)&orderBy=modifiedTime%20desc&pageSize=1`,
      { headers: { Authorization: `Bearer ${token}` } },
      "Find encrypted recovery key backup in Google Drive",
    );
    if (!listResp.ok) {
      throw new Error(`Google Drive search failed (HTTP ${listResp.status})`);
    }
    const listJson = await listResp.json();
    const match = Array.isArray(listJson.files) && listJson.files[0];
    if (!match || !match.id) {
      throw new Error(`No "${DRIVE_BACKUP_FILENAME}" file found in your Google Drive.`);
    }
    const dlResp = await network.http(
      `${apiBase}/drive/v3/files/${encodeURIComponent(match.id)}?alt=media`,
      { headers: { Authorization: `Bearer ${token}` } },
      "Download encrypted recovery key backup from Google Drive",
    );
    if (!dlResp.ok) {
      throw new Error(`Google Drive download failed (HTTP ${dlResp.status})`);
    }
    const text = await dlResp.text();
    setLoadedDriveBackup(text, "Google Drive");
    if (statusEl) {
      statusEl.textContent = "Downloaded encrypted backup from Google Drive. Enter your backup passphrase above and click Find my entries.";
    }
    setStatus("Encrypted backup fetched from Google Drive. Enter your backup passphrase to unseal locally.");
  } catch (err) {
    const msg = err && err.message ? err.message : String(err);
    if (statusEl) statusEl.textContent = msg;
    setStatus(`Stopped: ${msg}`);
  }
}

async function handleSubmit(ev) {
  ev.preventDefault();
  const nsecInput = byId("recover-nsec");
  const nsec = nsecInput.value.trim();
  if (nsec) {
    await runRecovery({ mode: "nsec", nsec });
    return;
  }
  if (loadedDriveBackupText) {
    const passInput = byId("recover-drive-passphrase");
    const passphrase = passInput ? passInput.value : "";
    if (!passphrase) {
      setStatus("Please enter your backup passphrase to unseal the encrypted backup file.");
      if (passInput) passInput.focus();
      return;
    }
    await runRecovery({ mode: "drive_backup", backup: loadedDriveBackupText, passphrase });
    return;
  }
  setStatus(
    "Please enter your recovery key (nsec), choose a key or encrypted Drive backup file, or sign in with your Nostr extension.",
  );
}

function isPasskeyOriginAllowed() {
  const proto = window.location.protocol;
  const host = (window.location.hostname || "").toLowerCase();
  const allowedHost =
    host === "5day4cast.com" || host.endsWith(".5day4cast.com") || host === "localhost";
  const allowedProto = proto === "https:" || (proto === "http:" && host === "localhost");
  return Boolean(
    allowedProto &&
      allowedHost &&
      typeof window.PublicKeyCredential !== "undefined" &&
      navigator.credentials &&
      typeof navigator.credentials.get === "function",
  );
}

function bytesToHex(bytes) {
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}

function hexToBytes(hex) {
  const out = new Uint8Array(hex.length / 2);
  for (let i = 0; i < out.length; i += 1) {
    out[i] = parseInt(hex.slice(i * 2, i * 2 + 2), 16);
  }
  return out;
}

function bytesToBase64Url(bytes) {
  let binary = "";
  for (let i = 0; i < bytes.length; i += 1) {
    binary += String.fromCharCode(bytes[i]);
  }
  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

async function handlePasskeySignIn() {
  const statusHint = byId("recover-passkey-status");
  if (!isPasskeyOriginAllowed()) {
    const msg =
      "Passkeys are bound to 5day4cast.com and cannot be used from disk or another site. Use your saved recovery key (nsec) or encrypted Google Drive backup instead.";
    if (statusHint) statusHint.textContent = msg;
    setStatus(msg);
    return;
  }
  try {
    setStatus("Loading recovery WASM module…");
    const wasm = await loadWasmClient();
    const { salt_hex: saltHex } = wasm.call({ op: "passkey_prf_salt" });
    const salt = hexToBytes(saltHex);
    const challenge = new Uint8Array(32);
    crypto.getRandomValues(challenge);

    setStatus("Waiting for your passkey…");
    const assertion = await navigator.credentials.get({
      publicKey: {
        rpId: window.location.hostname || "localhost",
        challenge,
        userVerification: "required",
        extensions: { prf: { eval: { first: salt } } },
      },
    });
    if (!assertion || !assertion.response) {
      throw new Error("No passkey was selected.");
    }
    const userHandle = assertion.response.userHandle;
    if (!userHandle || userHandle.byteLength !== 32) {
      throw new Error("This passkey does not carry a 5day4cast account public key.");
    }
    const prfRes = assertion.getClientExtensionResults?.()?.prf?.results?.first;
    if (!prfRes || prfRes.byteLength !== 32) {
      throw new Error(
        "Your passkey provider did not return a PRF secret. Use your saved recovery key (nsec) or encrypted Google Drive backup instead.",
      );
    }
    const pubkeyHex = bytesToHex(new Uint8Array(userHandle));
    const credentialId = bytesToBase64Url(new Uint8Array(assertion.rawId));
    const prfBytes = new Uint8Array(prfRes);
    const prfOutputHex = bytesToHex(prfBytes);
    prfBytes.fill(0);
    await runRecovery({ mode: "passkey", pubkey: pubkeyHex, credentialId, prfOutputHex });
  } catch (err) {
    const msg = err && err.message ? err.message : String(err);
    if (statusHint) statusHint.textContent = msg;
    setStatus(`Stopped: ${msg}`);
  }
}

async function handleExtensionSignIn() {
  const statusHint = byId("recover-extension-status");
  if (!window.nostr || typeof window.nostr.getPublicKey !== "function") {
    const msg =
      window.location.protocol === "file:"
        ? "Browser Nostr extensions do not inject into local file:// pages by default. Open the hosted recovery page (for example https://5day4cast.com/recover) to sign in with an extension, or paste your nsec above."
        : "No Nostr extension (window.nostr) was found in this browser.";
    if (statusHint) statusHint.textContent = msg;
    setStatus(msg);
    return;
  }
  if (!window.nostr.nip44 || typeof window.nostr.nip44.decrypt !== "function") {
    const msg =
      "Your Nostr extension does not expose window.nostr.nip44.decrypt. Update your extension or paste your nsec above.";
    if (statusHint) statusHint.textContent = msg;
    setStatus(msg);
    return;
  }
  try {
    setStatus("Requesting public key from your Nostr extension…");
    const pubkey = String(await window.nostr.getPublicKey()).trim();
    if (!pubkey) {
      throw new Error("Nostr extension returned an empty public key");
    }
    await runRecovery({ mode: "extension", pubkey });
  } catch (err) {
    setStatus(`Stopped: ${err && err.message ? err.message : String(err)}`);
  }
}

async function runRecovery(auth) {
  const nsecInput = byId("recover-nsec");
  const entriesSection = byId("recover-entries-section");
  const entriesEl = byId("recover-entries");
  const warningsEl = byId("recover-warnings");
  const startBtn = byId("recover-start");
  const busyButtons = [startBtn, byId("recover-passkey-btn"), byId("recover-extension-btn")].filter(Boolean);
  const prevStartText = startBtn ? startBtn.textContent : "";
  busyButtons.forEach((btn) => {
    btn.disabled = true;
    btn.setAttribute("aria-busy", "true");
  });
  if (startBtn) startBtn.textContent = "Searching…";
  entriesEl.replaceChildren();
  warningsEl.replaceChildren();
  entriesSection.hidden = true;
  renderRelayTrialReport([], null);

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

    const coordinatorOverride = byId("recover-coordinator").value.trim();
    const extraRelays = parseLines(byId("recover-relays").value);
    const oracleBase = (byId("recover-oracle").value.trim() || document.body.dataset.oracle || "").replace(/\/+$/, "");

    let kitRelays = [];
    const builtInFor = (net) => wasm.call({ op: "defaults", network: net });
    let builtIn = builtInFor(activeNetwork);

    if (auth.mode === "passkey") {
      let passkeyKitRelays = [];
      let kitCoord = "";
      if (kitText) {
        try {
          const parsedKit = JSON.parse(kitText);
          if (Array.isArray(parsedKit.relays)) passkeyKitRelays = parsedKit.relays;
          if (typeof parsedKit.coordinator_pubkey === "string") kitCoord = parsedKit.coordinator_pubkey;
        } catch (_) {}
      }
      let passkeyCoord = coordinatorOverride || kitCoord || builtIn.coordinator_pubkey || "";
      if (!passkeyCoord && networkSetting === "auto") {
        const signetDefaults = builtInFor("signet");
        if (signetDefaults.coordinator_pubkey) {
          activeNetwork = "signet";
          builtIn = signetDefaults;
          passkeyCoord = signetDefaults.coordinator_pubkey;
        }
      }
      const keyRelays = [...new Set([...(builtIn.relays || []), ...passkeyKitRelays, ...extraRelays])];
      let keyEvents = [];
      if (passkeyCoord && keyRelays.length > 0) {
        setStatus(`Looking up your passkey key record on ${keyRelays.length} relay(s)…`);
        const keyFilterRes = wasm.call({
          op: "passkey_key_filter",
          pubkey: auth.pubkey,
          network: activeNetwork,
          coordinator_pubkey: passkeyCoord,
        });
        keyEvents = await queryRelays(
          keyRelays,
          [keyFilterRes.filter],
          "Read passkey key record",
        );
      }
      setStatus("Unsealing your recovery key with your passkey inside WebAssembly…");
      try {
        wasm.call({
          op: "init_passkey",
          pubkey: auth.pubkey,
          credential_id: auth.credentialId,
          prf_output_hex: auth.prfOutputHex,
          network: activeNetwork,
          coordinator_pubkey: passkeyCoord || undefined,
          events: keyEvents,
          kit: kitText || undefined,
        });
      } finally {
        auth.prfOutputHex = "";
      }
    } else if (auth.mode === "extension") {
      wasm.call({ op: "init_pubkey", pubkey: auth.pubkey, network: activeNetwork });
    } else if (auth.mode === "drive_backup") {
      setStatus("Unsealing encrypted backup inside WebAssembly (scrypt)…");
      // Yield one frame so the status message paints before scrypt runs.
      await new Promise((r) => setTimeout(r, 20));
      const passInput = byId("recover-drive-passphrase");
      try {
        wasm.call({
          op: "init_drive_backup",
          backup: auth.backup,
          passphrase: auth.passphrase,
          network: activeNetwork,
        });
      } finally {
        if (passInput) passInput.value = "";
      }
    } else {
      wasm.call({ op: "init", nsec: auth.nsec, network: activeNetwork });
      // Wipe the input field immediately; the key now stays inside WASM.
      nsecInput.value = "";
    }

    if (coordinatorOverride) {
      wasm.call({ op: "set_coordinator", pubkey: coordinatorOverride });
    }
    if (kitText) {
      const kitRes = wasm.call({ op: "add_kit", kit: kitText });
      kitRelays = kitRelays.concat(kitRes.relays || []);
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

    // FCAST-23 discovery order:
    // 1. built-in relays, 2. relays in the recovery file, 3. player's NIP-65 list (kind 10002)
    // read from index relays, 4. relays the player typed.
    let nip65Relays = [];
    let nip65Summary = null;
    try {
      const nip65Req = wasm.call({ op: "nip65_filter" });
      const indexRelays = Array.isArray(nip65Req.index_relays) ? nip65Req.index_relays : [];
      if (indexRelays.length > 0 && nip65Req.filter) {
        setStatus(`Checking ${indexRelays.length} index relay(s) for your NIP-65 relay list…`);
        const { events: nip65Events } = await queryRelaysDetailed(
          indexRelays,
          [nip65Req.filter],
          "Read player NIP-65 relay list (kind 10002)",
          6000,
        );
        const parsedNip65 = wasm.call({ op: "parse_nip65", events: nip65Events });
        if (parsedNip65 && parsedNip65.found_list) {
          nip65Relays = Array.isArray(parsedNip65.relays) ? parsedNip65.relays : [];
          nip65Summary =
            nip65Relays.length > 0
              ? `NIP-65 relay list found (${nip65Relays.length} relay${nip65Relays.length === 1 ? "" : "s"}): ${nip65Relays.join(", ")}`
              : "NIP-65 relay list found with no wss:// relays.";
        } else {
          nip65Summary = `Checked ${indexRelays.length} index relay(s) for a NIP-65 relay list (none found).`;
        }
      }
    } catch (_) {
      // Index relay discovery is best-effort; continue with remaining relay sources.
    }

    const discoveredRelays = mergeRelaysInOrder([
      ["built-in", builtIn.relays || []],
      ["recovery file", kitRelays],
      ["NIP-65", nip65Relays],
      ["typed", extraRelays],
    ]);
    const relays = discoveredRelays.map((r) => r.url);
    const trialMap = new Map(
      discoveredRelays.map((r) => [r.url, { url: r.url, source: r.source, events: 0, errors: [] }]),
    );
    const recordRelayReports = (reports) => {
      for (const rep of reports) {
        const key = normalizeRelayUrl(rep.relay);
        const entry = trialMap.get(key);
        if (!entry) continue;
        entry.events += rep.events_found || 0;
        if (rep.error && !entry.errors.includes(rep.error)) {
          entry.errors.push(rep.error);
        }
      }
      renderRelayTrialReport([...trialMap.values()], nip65Summary);
    };
    renderRelayTrialReport([...trialMap.values()], nip65Summary);

    if (relays.length > 0) {
      setStatus(`Reading your records from ${relays.length} relay(s)…`);
      const playerFilter = wasm.call({ op: "player_filter" });
      const { events: playerEvents, reports: playerReports } = await queryRelaysDetailed(
        relays,
        [playerFilter],
        "Read player recovery records",
      );
      recordRelayReports(playerReports);
      wasm.call({ op: "add_events", events: playerEvents });
    }

    if (auth.mode === "extension") {
      await resolveExternalDecryptions(wasm);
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
      const { events: compEvents, reports: compReports } = await queryRelaysDetailed(
        relays,
        [loaded.competition_filter],
        "Read competition contracts",
      );
      recordRelayReports(compReports);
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

    const arkdOverride = (byId("recover-arkd")?.value || "").trim().replace(/\/+$/, "");
    const { targets: escrowTargets } = wasm.call({ op: "escrow_targets" });
    const escrowTargetMap = new Map();
    const escrowArkdMap = new Map();
    if (Array.isArray(escrowTargets) && escrowTargets.length > 0) {
      setStatus("Checking Arkade escrow status…");
      const nowSecs = Math.floor(Date.now() / 1000);
      for (const target of escrowTargets) {
        escrowTargetMap.set(target.entry_id, target);
        const arkdBase = (
          arkdOverride ||
          target.arkd_url ||
          ARKD_DEFAULTS[activeNetwork] ||
          ""
        ).replace(/\/+$/, "");
        escrowArkdMap.set(target.entry_id, arkdBase);
        if (!arkdBase) continue;
        try {
          const arkd = createArkdClient(arkdBase);
          const vtxos = await arkd.getVtxos(target.script_pubkey_hex);
          wasm.call({
            op: "apply_escrow_vtxos",
            entry_id: target.entry_id,
            vtxos,
            now: nowSecs,
          });
        } catch (err) {
          wasm.call({
            op: "set_escrow_state",
            entry_id: target.entry_id,
            state: {
              kind: "unreachable",
              reason: `cannot reach arkd at ${arkdBase}: ${err && err.message ? err.message : String(err)}`,
            },
          });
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
      entriesEl.append(
        renderEntryCard(
          wasm,
          esplora,
          text,
          report,
          escrowTargetMap.get(report.entry_id) || null,
          escrowArkdMap.get(report.entry_id) || "",
        ),
      );
    }
  } catch (err) {
    setStatus(`Stopped: ${err && err.message ? err.message : String(err)}`);
  } finally {
    busyButtons.forEach((btn) => {
      btn.disabled = false;
      btn.removeAttribute("aria-busy");
    });
    if (startBtn) startBtn.textContent = prevStartText;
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

async function handleMirrorRecords() {
  const relaysInput = byId("recover-mirror-relays");
  const reportEl = byId("recover-mirror-report");
  const btn = byId("recover-mirror-btn");
  if (!reportEl) return;
  reportEl.replaceChildren();

  const targets = parseLines(relaysInput ? relaysInput.value : "").filter((u) =>
    /^wss?:\/\//i.test(u),
  );
  if (targets.length === 0) {
    reportEl.textContent = "Enter at least one destination relay (wss://...).";
    return;
  }

  if (btn) btn.disabled = true;
  try {
    reportEl.textContent = "Preparing verified signed recovery records…";
    const wasm = await loadWasmClient();
    let events = [];
    const kitFile = byId("recover-kit")?.files?.[0];
    try {
      const res = wasm.call({ op: "mirror_events" });
      if (Array.isArray(res.events)) events = res.events;
    } catch (_) {
      // No active session yet — fall back to a selected v2 recovery file below.
    }
    if (events.length === 0 && kitFile) {
      const kitText = await kitFile.text();
      const res = wasm.call({ op: "kit_mirror_events", kit: kitText });
      if (Array.isArray(res.events)) events = res.events;
    }
    if (events.length === 0) {
      reportEl.textContent =
        "No signed recovery records are loaded yet. Either select a v2 recovery file above or click Find my entries first.";
      return;
    }

    reportEl.textContent = `Copying ${events.length} signed record(s) to ${targets.length} relay(s)…`;
    const reports = await Promise.all(
      targets.map((url) =>
        network.relayPublish(url, events, `Copy ${events.length} recovery records`),
      ),
    );
    reportEl.replaceChildren();
    for (const r of reports) {
      const block = document.createElement("div");
      block.className = "mirror-relay-result";
      const line = document.createElement("p");
      if (r.error) {
        line.textContent = `${r.relay}: failed (${r.error})`;
      } else {
        line.textContent = `${r.relay}: accepted ${r.accepted}/${events.length}, refused ${r.refused.length}`;
      }
      block.append(line);
      if (r.refused && r.refused.length > 0) {
        const list = document.createElement("ul");
        for (const item of r.refused) {
          const li = document.createElement("li");
          li.textContent = `${item.d_tag || item.id}: ${item.reason}`;
          list.append(li);
        }
        block.append(list);
      }
      reportEl.append(block);
    }
  } catch (err) {
    reportEl.textContent = `Stopped: ${err && err.message ? err.message : String(err)}`;
  } finally {
    if (btn) btn.disabled = false;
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
      try {
        const key = parseRecoveryKeyText(await file.text());
        nsecInput.value = key;
        if (keyFileStatus) {
          keyFileStatus.textContent = `Loaded recovery key from ${file.name} locally (never uploaded).`;
        }
      } catch (err) {
        if (keyFileStatus) {
          keyFileStatus.textContent = `Could not read recovery key file: ${err && err.message ? err.message : String(err)}`;
        }
      }
    });
  }

  const driveFileInput = byId("recover-drive-file");
  const driveFileStatus = byId("recover-drive-file-status");
  if (driveFileInput) {
    driveFileInput.addEventListener("change", async () => {
      const file = driveFileInput.files && driveFileInput.files[0];
      if (!file) return;
      try {
        setLoadedDriveBackup(await file.text(), file.name);
      } catch (err) {
        loadedDriveBackupText = null;
        if (driveFileStatus) {
          driveFileStatus.textContent = err && err.message ? err.message : String(err);
        }
      }
    });
  }

  const driveLoadBtn = byId("recover-drive-load-btn");
  const driveLoadStatus = byId("recover-drive-load-status");
  if (window.location.protocol === "file:") {
    if (driveLoadBtn) driveLoadBtn.hidden = true;
    if (driveLoadStatus) {
      driveLoadStatus.textContent =
        "Opened from disk there is no web origin for Google sign-in. Download 5day4cast recovery key (encrypted).json from your Google Drive and choose it above.";
    }
  } else if (!(document.body.dataset.googleDriveClientId || "").trim()) {
    if (driveLoadBtn) driveLoadBtn.hidden = true;
    if (driveLoadStatus) {
      driveLoadStatus.textContent =
        "Download 5day4cast recovery key (encrypted).json from your Google Drive and choose it above.";
    }
  }
  if (driveLoadBtn) driveLoadBtn.addEventListener("click", handleDriveLoad);

  const passkeyBtn = byId("recover-passkey-btn");
  const passkeyStatus = byId("recover-passkey-status");
  const passkeyUnavailable = byId("recover-passkey-unavailable");
  if (!isPasskeyOriginAllowed()) {
    if (passkeyBtn) passkeyBtn.hidden = true;
    if (passkeyStatus) passkeyStatus.hidden = true;
    if (passkeyUnavailable) passkeyUnavailable.hidden = false;
  } else if (passkeyBtn) {
    passkeyBtn.addEventListener("click", handlePasskeySignIn);
  }

  const extBtn = byId("recover-extension-btn");
  const extStatus = byId("recover-extension-status");
  if (extStatus && window.location.protocol === "file:") {
    extStatus.textContent =
      "Extensions do not inject into local file:// pages by default. Use the hosted recovery page (https://5day4cast.com/recover) to sign in with a Nostr extension, or paste your nsec above.";
  }
  if (extBtn) extBtn.addEventListener("click", handleExtensionSignIn);

  const mirrorBtn = byId("recover-mirror-btn");
  if (mirrorBtn) mirrorBtn.addEventListener("click", handleMirrorRecords);

  const form = byId("recover-form");
  if (form) form.addEventListener("submit", handleSubmit);
  prefillFromCoordinator();
});
