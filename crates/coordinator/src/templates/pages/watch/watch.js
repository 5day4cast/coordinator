// The Watch party's chat. One WebSocket carries a room's messages from the chat
// relay, and each message the player sends is signed in WASM and published to
// that relay. The coordinator never sees a message; it only resolves the names
// shown above them (/api/v1/users/names), so a player shows the name they chose
// and signing with another key cannot take it.
//
// readChatMessage checks every event's signature, kind and room before it
// reaches the page, so a relay cannot attribute a message to a player who did
// not sign it.

// Messages kept on screen, so a long session does not grow without bound.
const WATCH_MAX_ON_SCREEN = 200;
// Pubkeys per name lookup; the endpoint refuses more.
const WATCH_NAMES_PER_LOOKUP = 100;
// Reconnect delay, and its ceiling, so a relay that is down is not hammered.
const WATCH_BACKOFF_MS = 1_000;
const WATCH_BACKOFF_MAX_MS = 30_000;

const watchChat = {
  room: null,
  socket: null,
  subscription: null,
  // True while the page is open. A close event reconnects only then, so leaving
  // the page does not reopen the relay.
  live: false,
  backoff: WATCH_BACKOFF_MS,
  timer: null,
  // Event ids on screen, so a relay that repeats one shows it once.
  seen: new Set(),
  // Pubkey hex to the name shown, or null when the coordinator knows none.
  names: new Map(),
  // Pubkeys seen whose name has not been looked up yet.
  unresolved: new Set(),
  lookingUp: false,
  // Ids this page published, with the text, so a refusal names what was lost.
  sent: new Map(),
  limit: 1_000,
  // Set while watchStart runs, so one navigation opens one socket.
  starting: false,
  // A pending name-lookup retry, and how long the next one waits.
  namesRetry: null,
  namesBackoff: WATCH_BACKOFF_MS,
  // The form the submit listener is on, so a page swapped in while the module
  // loaded is wired exactly once.
  wired: null,
};

function watchElements() {
  const root = document.getElementById("watch");
  if (!root) return null;
  return {
    root,
    status: document.getElementById("watchStatus"),
    list: document.getElementById("watchMessages"),
    form: document.getElementById("watchForm"),
    input: document.getElementById("watchMessage"),
    send: document.getElementById("watchSend"),
    remaining: document.getElementById("watchRemaining"),
  };
}

function watchSay(text) {
  const elements = watchElements();
  if (elements?.status) elements.status.textContent = text;
}

// Shortened npub for an author the coordinator knows no name for.
function watchShortNpub(npub) {
  return npub.length > 16 ? `${npub.slice(0, 10)}…${npub.slice(-4)}` : npub;
}

function watchNameFor(message) {
  const name = watchChat.names.get(message.pubkey);
  return name || watchShortNpub(message.npub);
}

// Oldest first. The relay's first answer holds the newest messages in no
// particular order, and live ones arrive after, so each is placed by its time.
function watchPlace(list, item, createdAt) {
  for (const existing of list.children) {
    if (Number(existing.dataset.at) > createdAt) {
      list.insertBefore(item, existing);
      return;
    }
  }
  list.appendChild(item);
}

function watchShow(message) {
  const elements = watchElements();
  if (!elements?.list) return;
  const { list } = elements;
  // Keep the view at the bottom only when the reader is already there.
  const atBottom = list.scrollHeight - list.scrollTop - list.clientHeight < 40;

  const item = document.createElement("li");
  item.className = "watch-message";
  item.dataset.at = String(message.created_at);
  item.dataset.id = message.id;
  item.dataset.pubkey = message.pubkey;

  const who = document.createElement("span");
  who.className = "watch-who";
  who.textContent = watchNameFor(message);
  // The key behind the name, for a reader checking who is who.
  who.title = message.npub;

  const when = document.createElement("time");
  when.className = "watch-when";
  const at = new Date(message.created_at * 1_000);
  when.dateTime = at.toISOString();
  when.textContent = at.toLocaleTimeString(undefined, {
    hour: "numeric",
    minute: "2-digit",
  });

  const said = document.createElement("p");
  said.className = "watch-said";
  said.textContent = message.content;

  const head = document.createElement("div");
  head.className = "watch-head";
  head.append(who, when);
  item.append(head, said);
  watchPlace(list, item, message.created_at);

  while (list.children.length > WATCH_MAX_ON_SCREEN) {
    const oldest = list.firstElementChild;
    watchChat.seen.delete(oldest.dataset.id);
    oldest.remove();
  }
  if (atBottom) list.scrollTop = list.scrollHeight;
}

// Every name on screen, once the coordinator answers.
function watchRenameAll() {
  const elements = watchElements();
  if (!elements?.list) return;
  for (const item of elements.list.children) {
    const name = watchChat.names.get(item.dataset.pubkey);
    const who = item.querySelector(".watch-who");
    if (name && who) who.textContent = name;
  }
}

// Names for the authors on screen, in one signed request. A failure leaves the
// npub showing, so chat keeps working when the lookup is unavailable.
//
// `/api/v1/users/names` shares a rate limiter with log-in and sign-up, keyed by
// address, so a failure must never retry at once: that would spend the whole
// bucket and lock the player, and anyone behind the same address, out of logging
// in. A failed attempt waits, and only an attempt that resolved something asks
// again straight away.
async function watchResolveNames() {
  if (watchChat.lookingUp || watchChat.unresolved.size === 0) return;
  if (!session.nostrClient?.isSignerReady?.()) return;
  if (watchChat.namesRetry) return;
  watchChat.lookingUp = true;
  const asking = [...watchChat.unresolved].slice(0, WATCH_NAMES_PER_LOOKUP);
  let resolved = false;
  try {
    const client = new AuthorizedClient(session.nostrClient, document.body.dataset.apiBase);
    const response = await client.post(
      `${document.body.dataset.apiBase}/api/v1/users/names`,
      { pubkeys: asking },
    );
    const { names } = await response.json();
    for (const pubkey of asking) {
      // A pubkey the coordinator knows no name for is remembered as such, so it
      // is not asked for again.
      watchChat.names.set(pubkey, names?.[pubkey] ?? null);
      watchChat.unresolved.delete(pubkey);
    }
    resolved = true;
    watchChat.namesBackoff = WATCH_BACKOFF_MS;
    watchRenameAll();
  } catch (error) {
    console.warn("Resolving chat names failed:", error);
  } finally {
    watchChat.lookingUp = false;
  }
  if (!resolved) {
    // Nothing was taken off `unresolved`, so asking again now would loop without
    // end. Wait, lengthening the wait each time, and leave the npubs showing.
    const wait = watchChat.namesBackoff;
    watchChat.namesBackoff = Math.min(wait * 2, WATCH_BACKOFF_MAX_MS);
    watchChat.namesRetry = setTimeout(() => {
      watchChat.namesRetry = null;
      watchResolveNames();
    }, wait);
    return;
  }
  // More authors may have arrived while this request was out.
  if (watchChat.unresolved.size > 0) watchResolveNames();
}

// One event the relay sent, shown when it holds up.
function watchAccept(raw) {
  let message;
  try {
    message = session.wasm.readChatMessage(JSON.stringify(raw), watchChat.room);
  } catch (_) {
    // Wrong room, wrong kind, or a signature that does not match its author.
    return;
  }
  if (watchChat.seen.has(message.id)) return;
  watchChat.seen.add(message.id);
  watchChat.sent.delete(message.id);
  if (!watchChat.names.has(message.pubkey)) watchChat.unresolved.add(message.pubkey);
  watchShow(message);
  watchResolveNames();
}

function watchFilter() {
  return {
    // From WASM, so the subscription and readChatMessage cannot disagree.
    kinds: [session.wasm.chatMessageKind()],
    "#h": [watchChat.room],
    limit: WATCH_MAX_ON_SCREEN,
  };
}

function watchReconnect() {
  if (!watchChat.live || watchChat.timer) return;
  const wait = watchChat.backoff;
  watchChat.backoff = Math.min(watchChat.backoff * 2, WATCH_BACKOFF_MAX_MS);
  watchSay(`Chat disconnected. Reconnecting in ${Math.round(wait / 1_000)} s…`);
  watchChat.timer = setTimeout(() => {
    watchChat.timer = null;
    watchConnect();
  }, wait);
}

function watchConnect() {
  const relay = document.body.dataset.chatRelay;
  if (!relay || !watchChat.live) return;
  let socket;
  try {
    socket = new WebSocket(relay);
  } catch (_) {
    watchReconnect();
    return;
  }
  watchChat.socket = socket;
  watchChat.subscription = `watch-${Math.random().toString(36).slice(2, 10)}`;

  socket.onopen = () => {
    watchSay("Loading the chat…");
    socket.send(JSON.stringify(["REQ", watchChat.subscription, watchFilter()]));
  };

  socket.onmessage = (frame) => {
    let data;
    try {
      data = JSON.parse(frame.data);
    } catch (_) {
      return;
    }
    if (!Array.isArray(data)) return;
    const [verb] = data;
    if (verb === "EVENT" && data[1] === watchChat.subscription) {
      watchAccept(data[2]);
    } else if (verb === "EOSE" && data[1] === watchChat.subscription) {
      // The relay has sent what it holds; the subscription stays open for more.
      watchChat.backoff = WATCH_BACKOFF_MS;
      watchSay("");
      watchEnable(true);
    } else if (verb === "OK" && watchChat.sent.has(data[1])) {
      // Only for a message this page published: otherwise a relay could print
      // text of its own choosing into the page's status line.
      const text = watchChat.sent.get(data[1]);
      watchChat.sent.delete(data[1]);
      if (data[2] !== true) {
        watchSay(`The relay refused your message${data[3] ? `: ${data[3]}` : "."}`);
        const elements = watchElements();
        // Give the text back, so it is not lost to a refusal.
        if (text && elements?.input && !elements.input.value) elements.input.value = text;
      }
    } else if (verb === "NOTICE") {
      console.warn("chat relay:", data[1]);
    } else if (verb === "CLOSED" && data[1] === watchChat.subscription) {
      watchSay("The relay closed the chat subscription.");
      watchEnable(false);
    }
  };

  socket.onerror = () => watchSay("The chat relay could not be reached.");
  socket.onclose = () => {
    if (watchChat.socket === socket) {
      watchChat.socket = null;
      watchEnable(false);
      watchReconnect();
    }
  };
}

function watchEnable(ready) {
  const elements = watchElements();
  if (!elements) return;
  const signed = Boolean(session.nostrClient?.isSignerReady?.());
  if (elements.send) elements.send.disabled = !ready || !signed;
  if (elements.input) elements.input.disabled = !ready || !signed;
}

function watchCountdown() {
  const elements = watchElements();
  if (!elements?.input || !elements.remaining) return;
  // Code points, as the signer counts with chars(), not UTF-16 units.
  const left = watchChat.limit - [...elements.input.value.trim()].length;
  // Only near the limit, so the count does not distract.
  elements.remaining.textContent = left <= 100 ? `${left} left` : "";
}

async function watchSendMessage(event) {
  event.preventDefault();
  const elements = watchElements();
  if (!elements?.input) return;
  const text = elements.input.value.trim();
  if (!text) return;
  if (!session.nostrClient?.isSignerReady?.()) {
    watchSay("Log in to join the chat.");
    return;
  }
  const socket = watchChat.socket;
  if (!socket || socket.readyState !== WebSocket.OPEN) {
    watchSay("Chat is not connected yet.");
    return;
  }
  elements.send.disabled = true;
  try {
    const json = await session.nostrClient.signChatMessage(watchChat.room, text);
    const signed = JSON.parse(json);
    watchChat.sent.set(signed.id, text);
    socket.send(JSON.stringify(["EVENT", signed]));
    // The relay returns the message on this page's own subscription, which is
    // what puts it on screen, so a message appears only once it is stored.
    elements.input.value = "";
    watchCountdown();
  } catch (error) {
    console.error("Signing the chat message failed:", error);
    watchSay("That message could not be signed.");
  } finally {
    elements.send.disabled = false;
  }
}

// The form and its counter, bound to whatever is on screen now. Called after the
// WASM module loads, and again on a later navigation, so it tracks the element
// rather than a one-time flag: htmx replaces the form on every navigation, and a
// listener left on a detached form would leave Send doing a native page GET with
// the player's message in the query string.
function watchWire(elements) {
  if (!elements.form || watchChat.wired === elements.form) return;
  elements.form.addEventListener("submit", watchSendMessage);
  elements.input?.addEventListener("input", watchCountdown);
  watchChat.wired = elements.form;
}

async function watchStart(root) {
  const relay = document.body.dataset.chatRelay;
  if (!watchElements()) return;
  // htmx processes several elements per navigation, and this function waits for
  // the WASM module, so without this two runs could open two sockets.
  if (watchChat.starting) return;
  watchChat.starting = true;
  try {
    await watchOpen(root, relay);
  } finally {
    watchChat.starting = false;
  }
}

async function watchOpen(root, relay) {
  watchChat.room = root.dataset.room || "lobby";
  if (!relay) {
    watchSay("Chat is off: this site has no chat relay configured.");
    watchEnable(false);
    return;
  }
  watchEnable(false);

  try {
    await initWasm();
  } catch (_) {
    watchSay("Chat could not start: the signer failed to load.");
    return;
  }
  // The page may have been navigated away from, or swapped for a new one, while
  // the module loaded. Take the elements on screen now: a relay nobody is
  // watching must not be opened, and the form that is showing must be the one
  // that is wired.
  const elements = watchElements();
  if (!elements) return;
  watchChat.limit = session.wasm.maxChatMessageChars();
  if (elements.input) elements.input.maxLength = watchChat.limit;
  watchWire(elements);
  watchCountdown();
  if (!session.nostrClient?.isSignerReady?.()) {
    watchSay("Log in to join the chat.");
  }
  watchChat.live = true;
  watchChat.backoff = WATCH_BACKOFF_MS;
  watchConnect();
}

function watchStop() {
  watchChat.live = false;
  clearTimeout(watchChat.timer);
  watchChat.timer = null;
  clearTimeout(watchChat.namesRetry);
  watchChat.namesRetry = null;
  watchChat.namesBackoff = WATCH_BACKOFF_MS;
  // The form goes with the page, so the next one is wired afresh.
  watchChat.wired = null;
  const socket = watchChat.socket;
  watchChat.socket = null;
  try {
    socket?.close();
  } catch (_) {
    // Already closed.
  }
  watchChat.seen.clear();
  watchChat.unresolved.clear();
  watchChat.sent.clear();
}

// htmx processes the page itself at start and every swapped-in element after,
// so the chat starts when the Watch party arrives and stops when it leaves.
function setupWatch() {
  const begin = () => {
    const root = document.getElementById("watch");
    if (root && !watchChat.live) watchStart(root);
    // Already live and the page came back: htmx swapped in a new form, so wire
    // that one. Nothing else restarts, since the socket is still good.
    if (root && watchChat.live) {
      const elements = watchElements();
      if (elements) {
        watchWire(elements);
        if (elements.input) elements.input.maxLength = watchChat.limit;
        watchCountdown();
        watchEnable(Boolean(watchChat.socket));
      }
    }
    if (!root && watchChat.live) watchStop();
  };
  document.addEventListener("htmx:after:process", begin);
  // Logging in or out changes whether there is a signer to sign with
  // (components/modals/modals.js announces both).
  for (const event of ["fw:login", "fw:logout"]) {
    document.body.addEventListener(event, () => {
      if (!watchChat.live) return;
      watchEnable(Boolean(watchChat.socket));
      watchResolveNames();
    });
  }
  begin();
}
