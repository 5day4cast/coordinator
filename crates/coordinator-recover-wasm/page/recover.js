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
        socket = openSocket(url);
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

  return { http, relayQuery, relayPublish };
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

  return { getInfo, getVtxos, postJson, openBatchEvents };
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
          const arkTxid = submitted.arkTxid || submitted.ark_txid || prep.ark_txid;
          resultEl.textContent = "Countersigning checkpoint transaction locally…";
          const finalized = wasm.call({
            op: "ark_refund_sign_checkpoints",
            entry_id: report.entry_id,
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
  entriesEl.replaceChildren();
  warningsEl.replaceChildren();
  entriesSection.hidden = true;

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

    if (auth.mode === "extension") {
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
      const key = parseRecoveryKeyText(await file.text());
      nsecInput.value = key;
      if (keyFileStatus) {
        keyFileStatus.textContent = `Loaded recovery key from ${file.name} locally (never uploaded).`;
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
