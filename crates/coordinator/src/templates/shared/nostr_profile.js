// A Nostr-extension sign-up's own profile name, so the player arrives with the
// name their other Nostr clients already show them by.
//
// A username sign-up needs none: its username is the name it is known by. An
// extension account has no username, so without this it shows as an npub until
// it sets a leaderboard name itself.
//
// The relays come from the page shell (ui_settings.profile_relays), because
// `connect-src` must name each one and a CSP cannot be chosen per player. With
// none configured this reads nothing. readProfileName checks each event's
// signature, kind and author in WASM, so a relay cannot name a sign-up after
// somebody else.

// One relay's answer, given up on after this long. Sign-up waits for this, so it
// is short: a missing name costs nothing and can be set on the Wallet page.
const PROFILE_READ_TIMEOUT_MS = 2_500;

function profileRelays() {
  return (document.body.dataset.profileRelays || "")
    .split(/\s+/)
    .filter(Boolean);
}

// Every kind 0 event one relay holds for `pubkey`, as JSON strings. It resolves
// with what arrived rather than rejecting, so one bad relay cannot fail sign-up.
function readProfileFromRelay(url, pubkey) {
  return new Promise((resolve) => {
    const events = [];
    let socket;
    let finished = false;
    const finish = () => {
      if (finished) return;
      finished = true;
      clearTimeout(timer);
      try {
        socket.close();
      } catch (_) {
        // Already closed.
      }
      resolve(events);
    };
    const timer = setTimeout(finish, PROFILE_READ_TIMEOUT_MS);
    try {
      socket = new WebSocket(url);
    } catch (_) {
      finish();
      return;
    }
    const subscription = `profile-${Math.random().toString(36).slice(2, 10)}`;
    socket.onopen = () =>
      socket.send(
        JSON.stringify(["REQ", subscription, { kinds: [0], authors: [pubkey], limit: 1 }]),
      );
    socket.onmessage = (frame) => {
      let data;
      try {
        data = JSON.parse(frame.data);
      } catch (_) {
        return;
      }
      if (!Array.isArray(data) || data[1] !== subscription) return;
      if (data[0] === "EVENT") events.push(JSON.stringify(data[2]));
      if (data[0] === "EOSE" || data[0] === "CLOSED") finish();
    };
    socket.onerror = finish;
    socket.onclose = finish;
  });
}

// The name to register a Nostr-extension account under, or null. Relays are read
// at once and the newest profile that holds up wins, so one slow relay does not
// decide how long sign-up waits.
async function readSignupProfileName(pubkeyHex) {
  const relays = profileRelays();
  if (relays.length === 0 || !pubkeyHex) return null;
  let found;
  try {
    found = await Promise.all(relays.map((relay) => readProfileFromRelay(relay, pubkeyHex)));
  } catch (error) {
    console.warn("Reading your Nostr profile failed:", error);
    return null;
  }
  let newest = null;
  for (const json of found.flat()) {
    let name;
    try {
      name = session.wasm.readProfileName(json, pubkeyHex);
    } catch (_) {
      // A signature, kind or author that does not hold up.
      continue;
    }
    if (!name) continue;
    const at = JSON.parse(json).created_at ?? 0;
    if (!newest || at > newest.at) newest = { name, at };
  }
  return newest?.name ?? null;
}

// Every NIP-65 relay list (kind 10002) event one relay holds for `pubkey`, as JSON strings.
function readNip65FromRelay(url, pubkey) {
  return new Promise((resolve) => {
    const events = [];
    let socket;
    let finished = false;
    const finish = () => {
      if (finished) return;
      finished = true;
      clearTimeout(timer);
      try {
        socket.close();
      } catch (_) {}
      resolve(events);
    };
    const timer = setTimeout(finish, PROFILE_READ_TIMEOUT_MS);
    try {
      socket = new WebSocket(url);
    } catch (_) {
      finish();
      return;
    }
    const subscription = `nip65-${Math.random().toString(36).slice(2, 10)}`;
    socket.onopen = () =>
      socket.send(
        JSON.stringify(["REQ", subscription, { kinds: [10002], authors: [pubkey], limit: 1 }]),
      );
    socket.onmessage = (frame) => {
      let data;
      try {
        data = JSON.parse(frame.data);
      } catch (_) {
        return;
      }
      if (!Array.isArray(data) || data[1] !== subscription) return;
      if (data[0] === "EVENT") events.push(JSON.stringify(data[2]));
      if (data[0] === "EOSE" || data[0] === "CLOSED") finish();
    };
    socket.onerror = finish;
    socket.onclose = finish;
  });
}

// Read the player's NIP-65 (kind 10002) `wss://` relays from `profileRelays()`, verifying the
// event signature in WASM, falling back to `window.nostr.getRelays()` if present.
async function readPlayerNip65Relays(pubkeyHex) {
  const relays = profileRelays();
  let newest = null;
  if (relays.length > 0 && pubkeyHex) {
    let found = [];
    try {
      found = await Promise.all(relays.map((relay) => readNip65FromRelay(relay, pubkeyHex)));
    } catch (error) {
      console.warn("Reading your Nostr relay list failed:", error);
    }
    for (const json of found.flat()) {
      let parsed;
      try {
        parsed = session.wasm.readNip65Relays(json, pubkeyHex);
      } catch (_) {
        continue;
      }
      if (!Array.isArray(parsed) || parsed.length === 0) continue;
      const at = JSON.parse(json).created_at ?? 0;
      if (!newest || at > newest.at) newest = { relays: parsed, at };
    }
  }
  if (newest && newest.relays.length > 0) {
    return newest.relays;
  }
  if (typeof window.nostr?.getRelays === "function") {
    try {
      const extMap = await window.nostr.getRelays();
      if (extMap && typeof extMap === "object") {
        const write = [];
        const read = [];
        for (const [rawUrl, perms] of Object.entries(extMap)) {
          const url = String(rawUrl || "").trim();
          if (!url.toLowerCase().startsWith("wss://")) continue;
          if (perms?.write !== false) write.push(url);
          else read.push(url);
        }
        return [...write, ...read];
      }
    } catch (_) {}
  }
  return [];
}
