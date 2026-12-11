// Browser-only encrypted Google Drive recovery key backup (`5day4cast recovery key (encrypted).json`).
//
// Zero Google third-party scripts: uses a hand-written OAuth 2.0 redirect flow (`drive.file` scope)
// and calls the Drive REST API directly with `fetch`. The coordinator never sees the Google
// identity, OAuth token, backup passphrase, or recovery key (`nsec`).

const DRIVE_BACKUP_FILENAME = "5day4cast recovery key (encrypted).json";
const GOOGLE_DRIVE_DEFAULT_OAUTH_URL = "https://accounts.google.com/o/oauth2/v2/auth";
const GOOGLE_DRIVE_DEFAULT_API_URL = "https://www.googleapis.com";
const GOOGLE_DRIVE_SCOPE = "https://www.googleapis.com/auth/drive.file";
const DRIVE_BACKUP_LOG_N = 20;
const DRIVE_BACKUP_R = 2;
const DRIVE_BACKUP_P = 1;
const DRIVE_VERIFIER_LOG_N = 17;
const DRIVE_VERIFIER_R = 8;
const DRIVE_VERIFIER_P = 1;
const DRIVE_REMINDER_STORAGE_KEY = "fdc_drive_backup_reminder_v1";
const DRIVE_REMINDER_INTERVAL_MS = 90 * 24 * 60 * 60 * 1000;

// Handle OAuth 2.0 redirect popup callback on this same origin without a server route.
if (
  typeof window !== "undefined" &&
  window.opener &&
  window.location &&
  window.location.hash
) {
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

function driveBackupConfig() {
  const ds = document.body?.dataset || {};
  return {
    clientId: (ds.googleDriveClientId || "").trim(),
    oauthUrl: (ds.googleDriveOauthUrl || GOOGLE_DRIVE_DEFAULT_OAUTH_URL).trim(),
    apiUrl: (ds.googleDriveApiUrl || GOOGLE_DRIVE_DEFAULT_API_URL)
      .trim()
      .replace(/\/+$/, ""),
  };
}

function isDriveBackupConfigured() {
  return Boolean(driveBackupConfig().clientId);
}

function randomBytes(len) {
  const buf = new Uint8Array(len);
  crypto.getRandomValues(buf);
  return buf;
}

function decodeBase64Bytes(b64) {
  const binary = atob(b64);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) {
    bytes[i] = binary.charCodeAt(i);
  }
  return bytes;
}

function checkDrivePassphrase(passphrase, username = "") {
  const value = String(passphrase || "");
  if (session.wasm && typeof session.wasm.checkBackupPassphrase === "function") {
    return session.wasm.checkBackupPassphrase(value, username || null) || null;
  }
  const trimmed = value.trim();
  if (trimmed.length < 12) {
    return "Backup passphrase must be at least 12 characters long.";
  }
  if (/^\d+$/.test(trimmed)) {
    return "Backup passphrase cannot be only numbers.";
  }
  if (new Set(trimmed.toLowerCase()).size < 5) {
    return "Backup passphrase is too repetitive; use a mix of words or characters.";
  }
  return null;
}

async function sealKeyForDrive(nsec, passphrase, username = "") {
  await initWasm();
  const weak = session.wasm.checkBackupPassphrase(passphrase, username || null);
  if (weak) {
    throw new Error(weak);
  }
  const salt = randomBytes(32);
  const nonce = randomBytes(24);
  let backupJson;
  if (
    typeof stretchDrivePassphrase === "function" &&
    typeof session.wasm.sealDriveBackupWithKey === "function"
  ) {
    const stretched = await stretchDrivePassphrase(
      passphrase,
      salt,
      DRIVE_BACKUP_LOG_N,
      DRIVE_BACKUP_R,
      DRIVE_BACKUP_P,
    );
    try {
      backupJson = session.wasm.sealDriveBackupWithKey(
        nsec,
        stretched,
        salt,
        nonce,
        DRIVE_BACKUP_LOG_N,
        DRIVE_BACKUP_R,
        DRIVE_BACKUP_P,
      );
    } finally {
      stretched.fill(0);
    }
  } else {
    backupJson = session.wasm.sealDriveBackup(nsec, passphrase, username || null);
  }
  const parsed = JSON.parse(backupJson);
  return { backupJson, npub: parsed.npub || "" };
}

async function createLocalPassphraseVerifier(passphrase) {
  await initWasm();
  if (
    typeof stretchDrivePassphrase === "function" &&
    typeof session.wasm.makePassphraseVerifierWithKey === "function"
  ) {
    const salt = randomBytes(32);
    const stretched = await stretchDrivePassphrase(
      passphrase,
      salt,
      DRIVE_VERIFIER_LOG_N,
      DRIVE_VERIFIER_R,
      DRIVE_VERIFIER_P,
    );
    try {
      return session.wasm.makePassphraseVerifierWithKey(
        stretched,
        salt,
        DRIVE_VERIFIER_LOG_N,
        DRIVE_VERIFIER_R,
        DRIVE_VERIFIER_P,
      );
    } finally {
      stretched.fill(0);
    }
  }
  return session.wasm.makePassphraseVerifier(passphrase);
}

async function verifyLocalPassphrase(passphrase, verifierJson) {
  await initWasm();
  const parsed = JSON.parse(verifierJson);
  if (
    typeof stretchDrivePassphrase === "function" &&
    typeof session.wasm.verifyPassphraseVerifierWithKey === "function"
  ) {
    const salt = decodeBase64Bytes(parsed.salt);
    const stretched = await stretchDrivePassphrase(
      passphrase,
      salt,
      parsed.log_n,
      parsed.r,
      parsed.p,
    );
    try {
      return Boolean(session.wasm.verifyPassphraseVerifierWithKey(stretched, verifierJson));
    } finally {
      stretched.fill(0);
    }
  }
  return Boolean(session.wasm.verifyPassphraseVerifier(passphrase, verifierJson));
}

function requestGoogleDriveToken() {
  const { clientId, oauthUrl } = driveBackupConfig();
  if (!clientId) {
    return Promise.reject(new Error("Google Drive backup is not configured on this origin."));
  }
  return new Promise((resolve, reject) => {
    const state = Array.from(randomBytes(16), (b) => b.toString(16).padStart(2, "0")).join("");
    const redirectUri = `${window.location.origin}/`;
    const url = new URL(oauthUrl);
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
      reject(
        new Error(
          "Your browser blocked the Google sign-in window. Allow popups or untick Google Drive backup and use another save option.",
        ),
      );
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
    const onMessage = (event) => {
      if (event.origin !== window.location.origin) return;
      const data = event.data;
      if (!data || data.type !== "fdc-drive-oauth" || data.state !== state) return;
      if (data.error || !data.access_token) {
        finish(
          new Error(
            data.error
              ? `Google sign-in did not complete (${data.error}).`
              : "Google sign-in returned no access token.",
          ),
        );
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

async function uploadDriveBackupFile(token, backupJson) {
  const { apiUrl } = driveBackupConfig();
  const q = encodeURIComponent(`name = '${DRIVE_BACKUP_FILENAME}' and trashed = false`);
  const listResp = await fetch(
    `${apiUrl}/drive/v3/files?q=${q}&fields=files(id,name)&pageSize=1`,
    {
      method: "GET",
      headers: { Authorization: `Bearer ${token}` },
    },
  );
  if (!listResp.ok) {
    throw new Error(`Could not check Google Drive (HTTP ${listResp.status})`);
  }
  const listData = await listResp.json();
  const existingId = Array.isArray(listData.files) && listData.files[0]?.id;

  const boundary = `fdc-${Array.from(randomBytes(12), (b) => b.toString(16).padStart(2, "0")).join("")}`;
  const metadata = JSON.stringify({
    name: DRIVE_BACKUP_FILENAME,
    mimeType: "application/json",
  });
  const body =
    `--${boundary}\r\n` +
    `Content-Type: application/json; charset=UTF-8\r\n\r\n` +
    `${metadata}\r\n` +
    `--${boundary}\r\n` +
    `Content-Type: application/json; charset=UTF-8\r\n\r\n` +
    `${backupJson}\r\n` +
    `--${boundary}--`;

  const uploadUrl = existingId
    ? `${apiUrl}/upload/drive/v3/files/${encodeURIComponent(existingId)}?uploadType=multipart`
    : `${apiUrl}/upload/drive/v3/files?uploadType=multipart`;
  const uploadResp = await fetch(uploadUrl, {
    method: existingId ? "PATCH" : "POST",
    headers: {
      Authorization: `Bearer ${token}`,
      "Content-Type": `multipart/related; boundary=${boundary}`,
    },
    body,
  });
  if (!uploadResp.ok) {
    throw new Error(`Could not write encrypted backup to Google Drive (HTTP ${uploadResp.status})`);
  }
  const uploaded = await uploadResp.json().catch(() => ({}));
  return { fileId: uploaded.id || existingId || "", updated: Boolean(existingId) };
}

function readDriveReminderMap() {
  try {
    const raw = window.localStorage?.getItem(DRIVE_REMINDER_STORAGE_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw);
    return parsed && typeof parsed === "object" ? parsed : {};
  } catch (_) {
    return {};
  }
}

function writeDriveReminderMap(map) {
  try {
    window.localStorage?.setItem(DRIVE_REMINDER_STORAGE_KEY, JSON.stringify(map));
  } catch (_) {}
}

function saveDriveBackupReminder(npub, verifierJson, now = Date.now()) {
  if (!npub || !verifierJson) return;
  const map = readDriveReminderMap();
  map[npub] = { verifier: verifierJson, createdAt: now, lastCheckedAt: now };
  writeDriveReminderMap(map);
}

function getDriveBackupReminder(npub) {
  if (!npub) return null;
  const map = readDriveReminderMap();
  return map[npub] || null;
}

function hasAnyDriveBackupReminder() {
  return Object.keys(readDriveReminderMap()).length > 0;
}

function isDriveBackupReminderDue(npub, now = Date.now()) {
  const entry = getDriveBackupReminder(npub);
  if (!entry || !entry.verifier) return false;
  return now - Number(entry.lastCheckedAt || 0) >= DRIVE_REMINDER_INTERVAL_MS;
}

function markDriveBackupReminderChecked(npub, now = Date.now()) {
  const map = readDriveReminderMap();
  if (!map[npub]) return;
  map[npub].lastCheckedAt = now;
  writeDriveReminderMap(map);
}
