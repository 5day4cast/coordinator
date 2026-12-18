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
// Where this browser keeps the time of the newest message read, in seconds.
const WATCH_READ_KEY = "watch-read";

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
  // Pubkey hex to the avatar's { animated, still } images, for authors who picked one.
  avatars: new Map(),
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
    signIn: document.getElementById("watchSignIn"),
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

// The author's avatar, shown after their name as the header shows the player's
// own. The still frame stands in for players who ask for reduced motion.
function watchAvatar(avatar) {
  const picture = document.createElement("picture");
  picture.className = "watch-avatar";
  const still = document.createElement("source");
  still.media = "(prefers-reduced-motion: reduce)";
  still.srcset = avatar.still;
  const image = document.createElement("img");
  image.src = avatar.animated;
  // The name beside it already says who this is.
  image.alt = "";
  picture.append(still, image);
  return picture;
}

// A message's text, with each `:id:` of an avatar in the emoji picker as a copy of its
// picture. The rest stays text, so a message can never add markup of its own.
function watchSaid(content) {
  const parts = [];
  let last = 0;
  // The closing colon is only looked ahead to, so "10:30:ef1991-sunny:" still finds the sun.
  for (const match of content.matchAll(/:([a-z0-9-]+)(?=:)/g)) {
    if (match.index < last) continue;
    const picture = document.querySelector(`.watch-emoji [data-emoji="${match[1]}"] picture`);
    if (!picture) continue;
    parts.push(content.slice(last, match.index), picture.cloneNode(true));
    last = match.index + match[0].length + 1;
  }
  parts.push(content.slice(last));
  return parts;
}

// Puts the avatar picked in the emoji picker into the message as `:id:`, at the cursor.
function watchPickEmoji(event) {
  const choice = event.target.closest?.("[data-emoji]");
  const input = watchElements()?.input;
  if (!choice || !input || input.disabled) return;
  const code = `:${choice.dataset.emoji}:`;
  if ([...input.value].length + code.length > watchChat.limit) return;
  input.setRangeText(code, input.selectionStart, input.selectionEnd, "end");
  choice.closest("details").open = false;
  if (!touchScreen()) input.focus();
  watchCountdown();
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
  tagFill(said, message.content);

  const head = document.createElement("div");
  head.className = "watch-head";
  head.append(who);
  const avatar = watchChat.avatars.get(message.pubkey);
  if (avatar) head.append(watchAvatar(avatar));
  head.append(when);
  item.append(head, said);
  watchPlace(list, item, message.created_at);

  while (list.children.length > WATCH_MAX_ON_SCREEN) {
    const oldest = list.firstElementChild;
    watchChat.seen.delete(oldest.dataset.id);
    oldest.remove();
  }
  if (atBottom) list.scrollTop = list.scrollHeight;
  watchTally();
}

function watchNow() {
  return Math.floor(Date.now() / 1_000);
}

function watchRead() {
  try {
    // A first visit has missed nothing.
    return Number(localStorage.getItem(WATCH_READ_KEY)) || watchNow();
  } catch (_) {
    return watchNow();
  }
}

// The messages after `read`, oldest first. A clock that runs ahead can date one in the future,
// which would stay unread for as long.
function watchUnread(list, read) {
  return [...list.children].filter(({ dataset: { at } }) => at > read && at <= watchNow() + 60);
}

// Counts the messages missed while the chat is closed on its tab. While it is open they are read.
function watchTally() {
  const list = watchElements()?.list;
  if (!list) return;
  const read = watchRead();
  const missed = watchUnread(list, read);
  const open = list.checkVisibility();
  try {
    const last = open ? missed.at(-1)?.dataset.at : null;
    localStorage.setItem(WATCH_READ_KEY, String(Math.min(last ?? read, watchNow())));
  } catch (_) {
    // Storage is off, so this visit counts from when it began.
  }
  const count = open ? 0 : missed.length;
  for (const badge of document.querySelectorAll("#watchRoom .chat-unread")) {
    badge.hidden = count === 0;
    badge.textContent = count > 99 ? "99+" : String(count);
  }
  const label = count > 0 ? `Chat, ${count} new` : "Chat";
  document.querySelector('[data-side-tab="chat"]')?.setAttribute("aria-label", label);
}

// Marks where the messages missed start, as the chat's tab opens.
function watchMarkNew() {
  const list = watchElements()?.list;
  if (!list) return;
  list.querySelector(".watch-new")?.remove();
  const [first] = watchUnread(list, watchRead());
  list.scrollTop = list.scrollHeight;
  if (!first) return;
  const line = document.createElement("li");
  line.className = "watch-new";
  line.textContent = "New since you left";
  first.before(line);
  const above = line.getBoundingClientRect().top - list.getBoundingClientRect().top;
  if (above < 0) list.scrollTop += above;
}

// Every name and avatar on screen, once the coordinator answers.
function watchRenameAll() {
  const elements = watchElements();
  if (!elements?.list) return;
  for (const item of elements.list.children) {
    const name = watchChat.names.get(item.dataset.pubkey);
    const who = item.querySelector(".watch-who");
    if (name && who) who.textContent = name;
    const avatar = watchChat.avatars.get(item.dataset.pubkey);
    if (avatar && who && !item.querySelector(".watch-avatar")) {
      who.after(watchAvatar(avatar));
    }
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
    const { names, avatars } = await response.json();
    for (const pubkey of asking) {
      // A pubkey the coordinator knows no name for is remembered as such, so it
      // is not asked for again.
      watchChat.names.set(pubkey, names?.[pubkey] ?? null);
      if (avatars?.[pubkey]) watchChat.avatars.set(pubkey, avatars[pubkey]);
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

// Enter sends and Shift+Enter starts a new line. Enter that finishes an input method's
// character is left to it. Clicking Send does nothing while it is disabled, so a message being
// signed is not sent twice.
function watchEnterSends(event) {
  if (event.key !== "Enter" || event.shiftKey || event.isComposing) return;
  event.preventDefault();
  watchElements()?.send?.click();
}

// The form and its counter, bound to whatever is on screen now. Called after the
// WASM module loads, and again on a later navigation, so it tracks the element
// rather than a one-time flag: htmx replaces the form on every navigation, and a
// listener left on a detached form would leave Send doing a native page GET with
// the player's message in the query string.
function watchWire(elements) {
  if (!elements.form || watchChat.wired === elements.form) return;
  elements.form.addEventListener("submit", watchSendMessage);
  elements.form.addEventListener("click", watchPickEmoji);
  elements.input?.addEventListener("input", watchCountdown);
  if (elements.input) tagWire(elements);
  elements.input?.addEventListener("keydown", watchEnterSends);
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

// The room around the chat: up to four WeatherStar 4000+ monitors, this site's own copy
// (vendor/ws4kp, served from /weatherstar/), each tuned to a city and a channel. How many
// show and in what order, the scan lines, the live line under each (live.js), theater mode, what
// the panel beside them shows (cities.js), the contest picked and each tuning are kept in this
// browser.

const ROOM_KEY = "watch-room";

// Every WeatherStar screen. A monitor's address names each one on or off, since an unnamed one
// falls back to what WeatherStar last saved in this browser, which every frame of it shares.
const ROOM_DISPLAYS = [
  "hazards",
  "current-weather",
  "latest-observations",
  "hourly",
  "hourly-graph",
  "travel",
  "regional-forecast",
  "local-forecast",
  "extended-forecast",
  "almanac",
  "climate",
  "spc-outlook",
  "radar",
  "future-radar",
  "pick-tracker",
  "standings",
  "city-board",
  "close-calls",
];

// What a monitor can show: the screens it loops through, and how many pages of some of them (a
// scrolling screen's pages are screenfuls of its list), which only our WeatherStar build reads.
// A channel that `follows` an entry, a contest or a camera is tuned to one in place of a city.
// Radar, the severe weather outlook and climate fetch from sites WeatherStar's CSP does not allow
// (api/public_headers.rs).
const ROOM_CHANNELS = {
  full: {
    label: "Full forecast",
    displays: [
      "hazards",
      "current-weather",
      "latest-observations",
      "hourly-graph",
      "local-forecast",
      "extended-forecast",
      "regional-forecast",
      "almanac",
    ],
  },
  city: {
    label: "Nowcast",
    displays: [
      "hazards",
      "current-weather",
      "latest-observations",
      "hourly",
      "hourly-graph",
      "regional-forecast",
      "extended-forecast",
    ],
    pages: { hazards: 2, hourly: 3, "regional-forecast": 1, "extended-forecast": 1 },
  },
  // One of the player's entries, on our WeatherStar's own screen of its picks.
  entry: { label: "Pick tracker", displays: ["pick-tracker"], follows: "entry" },
  // A contest's leaderboard, on our WeatherStar's own screen of it.
  standings: { label: "Standings", displays: ["standings"], follows: "contest" },
  // A contest at a glance: its standings, how everyone picked its cities, and the picks nearest
  // to flipping, which WeatherStar skips while there are none.
  desk: {
    label: "Contest Desk",
    displays: ["standings", "city-board", "close-calls"],
    follows: "contest",
  },
  current: { label: "Current conditions", displays: ["current-weather", "latest-observations"] },
  extended: { label: "Extended forecast", displays: ["local-forecast", "extended-forecast"] },
  // The graph draws from the hourly screen's data, so it needs that screen on too.
  hourly: { label: "Hourly forecast", displays: ["hourly", "hourly-graph"] },
  regional: { label: "Regional and travel", displays: ["regional-forecast", "travel"] },
  // NOAA GOES satellite loops of the last few hours, kept up to date.
  loops: { label: "Orbit Today", displays: [], loops: "live", credit: "NOAA GOES" },
  // The same satellites' loops of the region around the city.
  satellite: { label: "Satellite", displays: [], loops: "regions" },
  // Manually curated highlight clips from the site's media folder.
  highlights: { label: "Satellite Classics", displays: [], loops: "highlights", credit: "CSU/CIRA & NOAA" },
  // A live traffic camera in a city, so the room sees its weather on the ground right now.
  cam: { label: "Street Level", displays: [], follows: "cam" },
};

// Where the window is wide enough to start on four screens, as where the panel sits beside them
// (watch.css).
const ROOM_WIDE = "(min-width: 1024px)";
// Each monitor's channel until the player tunes it, in a narrower window, which starts on one. A site
// with no satellite loops shows the fourth the hourly forecast instead.
const ROOM_DEFAULT_CHANNELS = ["full", "current", "extended", "loops"];

// How long a monitor shows each satellite loop, in milliseconds.
const ROOM_LOOP_MS = 20_000;
// Refresh live NOAA URLs and curated highlights in long-running tabs before R2 hashes expire.
const ROOM_LOOPS_REFRESH_MS = 10 * 60_000;
const ROOM_LOOPS_RETRY_MS = 30_000;
const ROOM_LOOP_CREDIT = "CSU/CIRA & NOAA";
// What the Satellite channel plays for a city no region covers: the whole country.
const ROOM_WIDE_REGION = "conus";
// How long a camera whose stream failed waits before it starts over, in milliseconds.
const ROOM_CAM_RETRY_MS = 15_000;
// How long a contest's camera has to start before its screen moves on, in milliseconds.
const ROOM_CAM_START_MS = 10_000;
// The cameras of cities whose weather station goes by another name.
const ROOM_CAM_NAMES = {
  "Colorado Spring, CO": "Colorado Springs, CO",
  "Lake Tahoe, CA": "South Lake Tahoe, CA",
  "Washington, VA": "Washington, DC",
};

// A double tap is two taps this close together, in milliseconds.
const ROOM_DOUBLE_TAP_MS = 350;
// How long a tap shows a monitor's fullscreen button, in milliseconds.
const ROOM_CONTROLS_MS = 3_000;
// How far a plate moves before it drags its monitor, in pixels.
const ROOM_DRAG_PX = 6;

// How long after a queue's contest starts its pools may take to form, in milliseconds.
const ROOM_SPLIT_MS = 5 * 60_000;

// How far the tuner and the notes over the leaderboard and the map stay from what they are about and
// from the window's edges, in pixels.
const ROOM_EDGE_GAP = 8;

// The tuner's search looks beyond the cities it lists once it has this many letters, and shows at
// most this many.
const ROOM_SEARCH_MIN = 3;
const ROOM_SEARCH_MAX = 50;

const ROOM_STATES = {
  AK: "Alaska", AL: "Alabama", AR: "Arkansas", AZ: "Arizona", CA: "California", CO: "Colorado",
  CT: "Connecticut", DC: "District of Columbia", DE: "Delaware", FL: "Florida", GA: "Georgia",
  HI: "Hawaii", IA: "Iowa", ID: "Idaho", IL: "Illinois", IN: "Indiana", KS: "Kansas",
  KY: "Kentucky", LA: "Louisiana", MA: "Massachusetts", MD: "Maryland", ME: "Maine",
  MI: "Michigan", MN: "Minnesota", MO: "Missouri", MS: "Mississippi", MT: "Montana",
  NC: "North Carolina", ND: "North Dakota", NE: "Nebraska", NH: "New Hampshire",
  NJ: "New Jersey", NM: "New Mexico", NV: "Nevada", NY: "New York", OH: "Ohio", OK: "Oklahoma",
  OR: "Oregon", PA: "Pennsylvania", RI: "Rhode Island", SC: "South Carolina",
  SD: "South Dakota", TN: "Tennessee", TX: "Texas", UT: "Utah", VA: "Virginia", VT: "Vermont",
  WA: "Washington", WI: "Wisconsin", WV: "West Virginia", WY: "Wyoming",
};

// Station names spell a city's first word either way, so a search matches both.
const ROOM_FIRST_WORDS = {
  st: "saint",
  saint: "st",
  ft: "fort",
  fort: "ft",
  mt: "mount",
  mount: "mt",
};

// Rooms already wired, as htmx swaps a new one in on each visit.
const roomsWired = new WeakSet();

// Every city the oracle has a station in, fetched the first time a search needs it.
let roomCitiesLoading = null;
// The satellite channels' playlists, from the page and periodic `/watch/loops` refreshes.
let roomLoopChannels = { live: [], highlights: [], regions: {} };
let roomLoopsRefreshTimer = 0;
let roomLoopsLastFetch = 0;
// The loop player of each monitor tuned to a satellite loop channel.
const roomLoopPlayers = new WeakMap();
// Per-room sync hook so `/watch/loops` rescues monitors from emptied channels.
const roomLoopSyncs = new WeakMap();
// The running contests, from the page and `/watch/contests`, and when they were last read.
let roomContests = [];
let roomContestsRead = 0;
// The cities across the country, and the cameras by their city.
let roomCountry = [];
const roomCams = new Map();
// Per-room hook for when the contests are read again.
const roomContestSyncs = new WeakMap();
// Each room's tuner, for the page's own clicks and keys.
const roomTuners = new WeakMap();
// hls.js, imported the first time a monitor shows a camera.
let roomHlsLoading = null;
// The player of each monitor tuned to Street Level.
const roomCamPlayers = new WeakMap();

// The contest `id`, or the pool of it once a queue has split: the player's own, if they have one.
function roomContest(id) {
  if (!id) return undefined;
  const pools = roomContests.filter((contest) => contest.queue === id);
  return (
    roomContests.find((contest) => contest.id === id) ??
    pools.find((pool) => pool.mine.length > 0) ??
    pools[0]
  );
}

function roomStarted(contest) {
  return Date.parse(contest.start) <= Date.now();
}

// The contests the bar lists: the player's own, live ones first, else every live one.
function roomBarContests() {
  const mine = roomContests.filter((contest) => contest.mine.length > 0);
  if (mine.length === 0) return roomContests.filter(roomStarted);
  return mine.sort((a, b) => roomStarted(b) - roomStarted(a));
}

// A listed city as a tuning keeps it.
function roomCityPlace({ name, lat, lon, region }) {
  return { city: name, lat, lon, region };
}

// The contest the screens start on: of those the bar lists a live one first, and a daily one before
// a Survivor season, whose picks are a week apart.
function roomFeatured() {
  const rank = (contest) =>
    (roomStarted(contest) ? 0 : 4) +
    (contest.weekly ? 2 : 0) +
    (Date.parse(contest.end) < Date.now() ? 1 : 0);
  return [...roomBarContests()].sort((a, b) => rank(a) - rank(b))[0];
}

// What the monitors show until the player tunes them, each marked `auto` so that the next visit
// starts afresh. A wide window gets four kinds of channel: a city's Nowcast, the satellite over
// another, a street camera and the contest's desk. `spare` are the cities whose cameras stand in
// when the contest's have none, and `dead` the cameras that did not start.
function roomDefaults(places, spare, dead) {
  const offered = (channel, instead) => (roomOffered(channel) ? channel : instead);
  if (!matchMedia(ROOM_WIDE).matches) {
    const names = [...places.keys()];
    return ROOM_DEFAULT_CHANNELS.map((channel, index) => {
      const city = names[index % names.length];
      return { city, ...places.get(city), channel: offered(channel, "hourly"), auto: true };
    });
  }
  const contest = roomFeatured();
  const cities = (contest?.cities ?? roomCountry).map(roomCityPlace);
  return [
    { ...cities[0], channel: "city" },
    { ...cities[1 % cities.length], channel: offered("satellite", "hourly") },
    roomContestCam([...cities, ...spare], dead),
    contest ? roomFollow(cities[0], "desk", contest) : { ...cities[0], channel: "extended" },
  ].map((tuned) => ({ ...tuned, auto: true }));
}

// Whether a setup was saved before tunings were marked `auto`, by a player who had tuned nothing.
function roomUntuned({ monitors }) {
  const channels = monitors?.map(({ channel, auto }) => auto ?? channel).join();
  return channels === ROOM_DEFAULT_CHANNELS.join();
}

// The saved setup, with anything no longer valid set back to its default. `places` are the
// listed cities by name, for a tuning saved before tunings kept where they are, and `defaults` what
// the monitors show until they are tuned.
function roomLoad(places, defaults) {
  let saved = {};
  try {
    saved = JSON.parse(localStorage.getItem(ROOM_KEY)) ?? {};
  } catch (_) {
    // Nothing saved, or storage is off.
  }
  const order = [0, 1, 2, 3];
  if (roomUntuned(saved)) {
    saved = { ...saved, autoScreens: saved.screens === 1, monitors: undefined };
  }
  const autoScreens = ![1, 2, 4].includes(saved.screens) || saved.autoScreens === true;
  const contest = roomContest(saved.contest?.id);
  return {
    // Until the player picks how many, it is up to the window's width.
    autoScreens,
    screens: !autoScreens ? saved.screens : matchMedia(ROOM_WIDE).matches ? 4 : 1,
    scanLines: saved.scanLines === true,
    // The line of live weather under each city, until the player hides it.
    live: saved.live !== false,
    chat: saved.chat !== false,
    // The panel's tab: "chat", or "cities" once the player turns to it.
    tab: saved.tab === "cities" ? "cities" : "chat",
    theater: saved.theater === true,
    // The contest picked, with its cities in the order the screens show them.
    contest:
      contest && Array.isArray(saved.contest.cities)
        ? {
            id: contest.id,
            cities: saved.contest.cities.map((place) => roomPlace(place, places)).filter(Boolean),
          }
        : null,
    panel: citiesLoad(saved.panel),
    // The wall position tuned last, where a city goes unless the player picks another.
    last: order.includes(saved.last) ? saved.last : null,
    // The monitor at each position on the wall.
    order:
      saved.order?.length === order.length && order.every((index) => saved.order.includes(index))
        ? saved.order
        : order,
    monitors: defaults.map((fallback, index) => {
      const monitor = saved.monitors?.[index];
      if (!monitor || monitor.auto) return fallback;
      const place = ROOM_CHANNELS[fallback.channel].follows ? null : roomPlace(monitor, places);
      return roomTuned(monitor, places) ?? { ...fallback, ...place };
    }),
  };
}

// A saved tuning, or null when its channel has nothing to show any more.
function roomTuned(saved, places) {
  const place = roomPlace(saved, places);
  if (!place || !Object.hasOwn(ROOM_CHANNELS, saved.channel ?? "")) return null;
  const { channel, cam, entry, label, end } = saved;
  const { follows } = ROOM_CHANNELS[channel];
  if (follows === "cam") return roomCams.has(cam) ? { ...place, channel, cam } : null;
  if (!follows) return roomOffered(channel) ? { ...place, channel } : null;
  const contest =
    roomContest(saved.contest) ?? roomContests.find(({ mine }) => entry && mine.includes(entry));
  if (contest) return roomFollow(place, channel, contest, entry, label);
  // The page knows an unlisted contest only once its player is logged in.
  return Date.parse(end) > Date.now()
    ? { ...place, channel, contest: saved.contest, entry, label, end }
    : null;
}

// A tuning that follows `contest`, or its `entry` named `label`, with WeatherStar's clock and crawl
// at `place`.
function roomFollow(place, channel, contest, entry, label) {
  const { id, end } = contest;
  return channel === "entry"
    ? { ...place, channel, contest: id, entry, label: label ?? contest.label, end }
    : { ...place, channel, contest: id, label: contest.label, end };
}

// A channel the monitors can show: a loop channel needs clips to play, and one that follows
// something needs something to follow.
function roomOffered(channel) {
  if (!Object.hasOwn(ROOM_CHANNELS, channel ?? "")) return false;
  const { loops, follows } = ROOM_CHANNELS[channel];
  if (loops) return Object.keys(roomLoopChannels[loops] ?? []).length > 0;
  if (follows) return (follows === "cam" ? roomCams.size : roomContests.length) > 0;
  return true;
}

function roomPlace(monitor, places) {
  if (typeof monitor?.city !== "string") return null;
  if (Number.isFinite(monitor.lat) && Number.isFinite(monitor.lon)) {
    const region = monitor.region ?? places.get(monitor.city)?.region;
    return { city: monitor.city, lat: monitor.lat, lon: monitor.lon, region };
  }
  return places.has(monitor.city) ? { city: monitor.city, ...places.get(monitor.city) } : null;
}

// Tunes the monitors at wall positions `from` up to the screens shown to the picked contest: its
// Contest Desk, its Standings, its first city's Nowcast, then Street Level.
function roomTuneContest(state, from) {
  const { id, cities = [] } = state.contest ?? {};
  if (cities.length === 0) return;
  const contest = roomContest(id) ?? { id };
  const screens = [
    roomFollow(cities[0], "desk", contest),
    roomFollow(cities[0], "standings", contest),
    { ...cities[0], channel: "city" },
    roomContestCam(cities),
  ];
  for (let position = from; position < state.screens; position++) {
    state.monitors[state.order[position]] = screens[position];
  }
}

// Street Level in the first of a contest's `cities` with its own camera, leaving out the `dead`
// ones, or another Nowcast when there is none. The player's picks come first in the list.
function roomContestCam(cities, dead = new Set()) {
  for (const place of cities) {
    const cam = roomCamOf(place.city);
    if (cam && !dead.has(cam)) return { ...place, channel: "cam", cam };
  }
  return { ...cities[1 % cities.length], channel: "city" };
}

// Moves the camera on monitor `index` to the next of `cities` when it has not started in time. It
// leaves alone a screen the player tuned since, and waits while they have its tuner open.
function roomSkipDeadCam(room, state, index, cities, dead = new Set()) {
  const tuned = state.monitors[index];
  if (tuned.channel !== "cam") return;
  setTimeout(() => {
    const monitor = room.querySelectorAll(".monitor")[index];
    if (!room.isConnected || monitor.hidden || state.monitors[index] !== tuned) return;
    const video = monitor.querySelector(".cam video");
    if (video.readyState >= HTMLMediaElement.HAVE_CURRENT_DATA) return;
    if (!monitor.querySelector(".tuner:not([hidden])")) {
      dead.add(tuned.cam);
      state.monitors[index] = { ...roomContestCam(cities, dead), auto: tuned.auto };
      if (!tuned.auto) roomSave(state);
      // Only this screen, so a tuner open on another keeps what the player is picking.
      roomRenderPosition(room, state, state.order.indexOf(index));
      citiesArrived();
    }
    roomSkipDeadCam(room, state, index, cities, dead);
  }, ROOM_CAM_START_MS);
}

// The camera of the city named `name`, if it has its own. A station's name may add to its city's,
// as Buffalo-Niagara's does, and writes St. without the dot.
function roomCamOf(name) {
  const parts = (city) => city.replaceAll(".", "").split(", ");
  const [station, state] = parts(ROOM_CAM_NAMES[name] ?? name);
  return [...roomCams.keys()].find((cam) => {
    const [city, camState] = parts(cam);
    return (
      state === camState &&
      (station === city || station.startsWith(`${city}-`) || station.startsWith(`${city} `))
    );
  });
}

function roomShuffle(list) {
  for (let i = list.length - 1; i > 0; i--) {
    const j = Math.floor(Math.random() * (i + 1));
    [list[i], list[j]] = [list[j], list[i]];
  }
  return list;
}

function roomSave(state) {
  try {
    localStorage.setItem(ROOM_KEY, JSON.stringify(state));
  } catch (_) {
    // Storage is off, so the setup lasts this visit only.
  }
}

// WeatherStar in kiosk mode at a 4:3 picture, for the city and the screens of the channel a
// monitor is `tuned` to.
function roomWeatherstarUrl(tuned, scanLines) {
  const { displays: shown, pages = {}, follows } = ROOM_CHANNELS[tuned.channel];
  const query = new URLSearchParams({
    kiosk: "true",
    viewMode: "standard",
    units: "us",
    scanLines: String(scanLines),
  });
  for (const display of ROOM_DISPLAYS) query.set(display, String(shown.includes(display)));
  for (const [display, count] of Object.entries(pages)) query.set(`${display}-pages`, String(count));
  query.set("latLon", JSON.stringify({ lat: tuned.lat, lon: tuned.lon }));
  if (follows) query.set(follows, tuned[follows]);
  return `/weatherstar/?${query}`;
}

// The monitor at wall `position`. Monitors move by CSS order, since moving an iframe in the page
// reloads it.
function roomRenderMonitor(monitor, tuned, position, shown, scanLines) {
  monitor.hidden = !shown;
  monitor.style.order = String(position);
  const [city, channel] = roomPlateText(tuned);
  monitor.querySelector(".plate-city").textContent = city;
  monitor.querySelector(".plate-channel").textContent = channel;
  // A monitor that is off unloads, rather than play unseen.
  const loopKind = roomLoopKind(tuned);
  const cam = tuned.channel === "cam" ? roomCams.get(tuned.cam) : null;
  const frame = monitor.querySelector("iframe");
  const src = shown && !loopKind && !cam ? roomWeatherstarUrl(tuned, scanLines) : "about:blank";
  if (frame.dataset.src !== src) {
    frame.dataset.src = src;
    frame.src = src;
  }
  roomPlayLoops(monitor, shown ? loopKind : null);
  roomPlayCam(monitor, shown ? cam : null);
}

// What a monitor's plate says: its city and channel, what the channel follows in place of the
// city, or for a satellite loop channel that has no city, the channel and its credit.
function roomPlateText(tuned) {
  const { label, credit, follows } = ROOM_CHANNELS[tuned.channel];
  if (credit) return [label, credit];
  if (follows === "cam") return [tuned.cam, label];
  return [follows ? (tuned.label ?? "") : tuned.city, label];
}

// Which satellite loops a monitor plays, or null for none: a channel's own, or a region's.
function roomLoopKind(tuned) {
  const { loops = null } = ROOM_CHANNELS[tuned.channel];
  if (loops !== "regions") return loops;
  return Object.hasOwn(roomLoopChannels.regions, tuned.region ?? "") ? tuned.region : ROOM_WIDE_REGION;
}

function roomLoopList(kind) {
  return roomLoopChannels[kind] ?? roomLoopChannels.regions[kind] ?? [];
}

// A loop's file is named for its date and CIRA's description, such as "2019-06-24 The eruption
// of the volcano Raikoke - GOES-17 Band 2 (0.64 µm).mp4": a title, then what imaged it.
function roomLoopCaption(url) {
  const name = decodeURIComponent(url.split("/").pop()).replace(/\.[^.]+$/, "");
  const [, date = "", description = name] = name.match(/^(\d{4}-\d{2}-\d{2}) (.*)$/) ?? [];
  const [title, ...imagery] = description.split(" - ");
  return {
    title,
    about: [date, imagery.join(" - "), ROOM_LOOP_CREDIT].filter(Boolean).join(" · "),
  };
}

// Normalizes either a structured `{ url, title, about }` item or a legacy plain URL string.
function roomLoopItem(entry) {
  if (typeof entry === "string") return { url: entry, ...roomLoopCaption(entry) };
  return {
    url: entry?.url ?? "",
    title: entry?.title ?? "",
    about: entry?.about ?? "",
  };
}

// Refreshes live NOAA URLs and curated highlights from `/watch/loops` so open tabs pick up
// freshly mirrored weather loops before older R2 hashes expire.
async function roomRefreshLoops(room, { force = false } = {}) {
  if (!room?.isConnected || typeof fetch !== "function") return;
  const now = Date.now();
  if (!force && now - roomLoopsLastFetch < ROOM_LOOPS_RETRY_MS) return;
  roomLoopsLastFetch = now;
  try {
    const response = await fetch("/watch/loops", { headers: { Accept: "application/json" } });
    if (!response.ok) return;
    const data = await response.json();
    if (Array.isArray(data?.live)) roomLoopChannels.live = data.live;
    if (Array.isArray(data?.highlights)) roomLoopChannels.highlights = data.highlights;
    if (data?.regions) roomLoopChannels.regions = data.regions;
    // Empty each active player's remaining shuffle so the next rotation uses the fresh list.
    for (const monitor of room.querySelectorAll(".monitor")) {
      const player = roomLoopPlayers.get(monitor);
      if (player) player.order = [];
    }
    roomLoopSyncs.get(room)?.();
  } catch (_) {
    // Keep playing the current list; the next scheduled refresh will try again.
  }
}

// Moves each monitor off a channel a live refresh emptied, and says whether there was one.
function roomLeaveEmptied(state) {
  const emptied = state.monitors.filter(
    ({ channel }) => ROOM_CHANNELS[channel].loops && !roomOffered(channel),
  );
  for (const monitor of emptied) monitor.channel = "hourly";
  return emptied.length > 0;
}

// Covers the black screen of `box` with `text` until its video has a picture. Returns what changes
// the text.
function roomLoading(box, text) {
  const cover = box.querySelector(".screen-loading");
  const say = (words) => {
    cover.querySelector(".loading-text").textContent = words;
  };
  say(text);
  cover.hidden = false;
  box.querySelector("video").onloadeddata = () => {
    cover.hidden = true;
  };
  return say;
}

// Closes `dialog` with its X, or with a press that starts and ends outside it. A click alone can name
// the dialog from inside: on its own edge, or as it ends a press on two parts of it or an open list.
function roomWireDialog(dialog) {
  const isOutside = ({ target, clientX, clientY }) => {
    const { left, right, top, bottom } = dialog.getBoundingClientRect();
    return (
      target === dialog &&
      (clientX < left || clientX > right || clientY < top || clientY > bottom)
    );
  };
  let pressed = false;
  dialog.addEventListener("pointerdown", (event) => {
    pressed = isOutside(event);
  });
  dialog.addEventListener("click", (event) => {
    if (event.target.closest(".room-close") || (pressed && isOutside(event))) dialog.close();
    pressed = false;
  });
}

// Shows `note`, already filled in, over what is at `at` in the window, or under it at the top.
function roomNoteAt(note, at) {
  const size = note.getBoundingClientRect();
  const middle = at.left + at.width / 2 - size.width / 2;
  const right = window.innerWidth - size.width - ROOM_EDGE_GAP;
  const above = at.top - size.height - ROOM_EDGE_GAP;
  note.style.left = `${Math.max(ROOM_EDGE_GAP, Math.min(middle, right))}px`;
  note.style.top = `${above < ROOM_EDGE_GAP ? at.bottom + ROOM_EDGE_GAP : above}px`;
}

function prefersReducedMotion() {
  return typeof window !== "undefined" && Boolean(window.matchMedia?.("(prefers-reduced-motion: reduce)")?.matches);
}

// Plays the `kind` loops on `monitor`, each for ROOM_LOOP_MS, or stops them when `kind` is null.
// "live" and "highlights" play in a random order, and a region's in their own.
function roomPlayLoops(monitor, kind) {
  const box = monitor.querySelector(".loop");
  const video = box.querySelector("video");
  const player = roomLoopPlayers.get(monitor);
  const on = Boolean(kind) && roomLoopList(kind).length > 0;
  if (player && (!on || player.kind !== kind)) {
    clearInterval(player.timer);
    clearTimeout(player.skipTimer);
    video.removeEventListener("error", player.onError);
    video.removeEventListener("playing", player.onPlaying);
    roomLoopPlayers.delete(monitor);
    video.pause();
    video.removeAttribute("src");
    video.load();
  }
  box.hidden = !on;
  if (!on) return;
  if (roomLoopPlayers.get(monitor)?.kind === kind) return;

  const started = { kind, order: [], timer: 0, skipTimer: 0, errors: 0, onError: null, onPlaying: null };
  const play = (auto = false) => {
    // The page was left: htmx swapped the room out.
    if (!monitor.isConnected) return roomPlayLoops(monitor, null);
    if (auto && prefersReducedMotion() && video.paused) return;
    const list = roomLoopList(kind);
    if (list.length === 0) return roomPlayLoops(monitor, null);
    if (started.order.length === 0) {
      started.order = roomLoopChannels[kind] ? roomShuffle([...list]) : [...list].reverse();
    }
    const { url, title, about } = roomLoopItem(started.order.pop());
    if (!url) return;
    box.querySelector(".loop-title").textContent = title;
    box.querySelector(".loop-about").textContent = about;
    roomLoading(box, "Loading the satellite…");
    video.src = url;
    if (prefersReducedMotion()) {
      video.pause();
    } else {
      video.play().catch(() => {});
    }
  };
  started.onPlaying = () => {
    started.errors = 0;
  };
  started.onError = () => {
    if (roomLoopPlayers.get(monitor) !== started || !video.getAttribute("src")) return;
    started.errors += 1;
    roomRefreshLoops(monitor.closest("#watchRoom"));
    const limit = Math.max(roomLoopList(kind).length, 1);
    if (started.errors <= limit) {
      clearTimeout(started.skipTimer);
      started.skipTimer = setTimeout(() => play(false), 500);
    }
  };
  video.addEventListener("playing", started.onPlaying);
  video.addEventListener("error", started.onError);
  started.timer = setInterval(() => play(true), ROOM_LOOP_MS);
  roomLoopPlayers.set(monitor, started);
  play(false);
}

function roomHls(url) {
  roomHlsLoading ??= import(url).catch((error) => {
    // The next camera asks again.
    roomHlsLoading = null;
    throw error;
  });
  return roomHlsLoading;
}

// Plays `cam`'s live stream on `monitor`, or stops it when `cam` is null, through hls.js wherever
// the browser has Media Source Extensions. Chrome plays HLS itself too, but often stops these
// cameras partway with a media error, so only older iPhones, which have no Media Source
// Extensions, play it themselves. A camera's stream drops now and then, so one that fails starts
// over after ROOM_CAM_RETRY_MS.
async function roomPlayCam(monitor, cam) {
  const box = monitor.querySelector(".cam");
  const video = box.querySelector("video");
  const playing = roomCamPlayers.get(monitor);
  if ((playing?.cam ?? null) === cam) return;
  if (playing) {
    clearTimeout(playing.retry);
    playing.hls?.destroy();
    video.removeEventListener("error", playing.onError);
    roomCamPlayers.delete(monitor);
    video.removeAttribute("src");
    video.load();
  }
  box.hidden = !cam;
  if (!cam) return;

  box.querySelector(".loop-title").textContent = cam.place;
  box.querySelector(".loop-about").textContent = `Live · ${cam.source}`;
  const say = roomLoading(box, "Tuning in to the camera…");
  const player = { cam, hls: null, retry: 0, onError: null };
  player.onError = () => {
    if (roomCamPlayers.get(monitor) !== player || player.retry) return;
    say("This camera isn't answering. Trying again…");
    player.retry = setTimeout(() => {
      if (roomCamPlayers.get(monitor) !== player) return;
      roomPlayCam(monitor, null);
      if (monitor.isConnected) roomPlayCam(monitor, cam);
    }, ROOM_CAM_RETRY_MS);
  };
  roomCamPlayers.set(monitor, player);
  video.addEventListener("error", player.onError);
  if (!window.MediaSource && !window.ManagedMediaSource) {
    video.src = cam.url;
  } else {
    let Hls;
    try {
      ({ default: Hls } = await roomHls(monitor.closest("#watchRoom").dataset.hls));
    } catch (error) {
      console.warn("Street Level could not load hls.js:", error);
      return player.onError();
    }
    // Tuned elsewhere while hls.js loaded.
    if (roomCamPlayers.get(monitor) !== player) return;
    // hls.js would otherwise start a worker from a blob, and give a stream's timed metadata a
    // track loaded from a data: URL, both of which the page's policy refuses.
    player.hls = new Hls({
      enableWorker: false,
      enableID3MetadataCues: false,
      enableDateRangeMetadataCues: false,
      enableEmsgMetadataCues: false,
    });
    player.hls.on(Hls.Events.ERROR, (_, data) => data.fatal && player.onError());
    // htmx swapped the room out, and the live playlist would otherwise keep reloading.
    player.hls.on(Hls.Events.LEVEL_LOADED, () => {
      if (!monitor.isConnected) roomPlayCam(monitor, null);
    });
    player.hls.loadSource(cam.url);
    player.hls.attachMedia(video);
  }
  if (prefersReducedMotion()) {
    video.pause();
  } else {
    video.play().catch(() => {});
  }
}

function roomRender(room, state) {
  room.querySelector(".wall").dataset.screens = String(state.screens);
  room.classList.toggle("hide-chat", !state.chat);
  room.classList.toggle("is-theater", state.theater);
  room.classList.toggle("chat-under", state.theater && state.screens === 2);
  for (const button of room.querySelectorAll("[data-set-screens]")) {
    const pressed = Number(button.dataset.setScreens) === state.screens;
    button.setAttribute("aria-pressed", String(pressed));
  }
  room.querySelector("#roomScanLines").checked = state.scanLines;
  const contest = room.querySelector("#roomContest");
  contest.replaceChildren(
    new Option("Pick a contest", ""),
    ...roomBarContests().map(({ id, label }) => new Option(label, id)),
  );
  contest.closest("label").hidden = contest.options.length === 1;
  contest.value = state.contest?.id ?? "";
  // A contest the list no longer has.
  if (contest.selectedIndex < 0) contest.value = "";
  for (const button of room.querySelectorAll("[data-side-tab]")) {
    const pressed = button.dataset.sideTab === state.tab;
    button.setAttribute("aria-pressed", String(pressed));
  }
  room.querySelector("#watchCities").hidden = state.tab !== "cities";
  room.querySelector("#watchChat").hidden = state.tab !== "chat";
  room.querySelector("#roomChatShow").hidden = state.chat;
  for (const label of room.querySelectorAll(".theater-label")) {
    label.textContent = state.theater ? "Exit theater" : "Theater";
  }
  // One screen's own plate carries these buttons instead.
  room.querySelector("#roomMap").hidden = state.screens === 1;
  room.querySelector("#roomTheater").hidden = state.screens === 1;
  room.querySelector("#roomFullscreen").hidden = state.screens === 1;
  state.order.forEach((_, position) => roomRenderPosition(room, state, position));
  citiesRender(room, state);
  liveRender(room, state);
  watchTally();
}

// The monitor at wall `position`, and its tile in the master tuner.
function roomRenderPosition(room, state, position) {
  const index = state.order[position];
  const tuned = state.monitors[index];
  const monitor = room.querySelectorAll(".monitor")[index];
  const tile = room.querySelectorAll(".master-tile")[position];
  roomRenderMonitor(monitor, tuned, position, position < state.screens, state.scanLines);
  const [city, channel] = roomPlateText(tuned);
  tile.querySelector(".master-city").textContent = city;
  tile.querySelector(".master-channel").textContent = channel;
}

function roomCities() {
  roomCitiesLoading ??= fetch("/watch/cities")
    .then((response) => {
      if (!response.ok) throw new Error(`the city list answered ${response.status}`);
      return response.json();
    })
    .catch((error) => {
      // The next search asks again.
      roomCitiesLoading = null;
      throw error;
    });
  return roomCitiesLoading;
}

function roomSearchKeys(name) {
  const plain = name.toLowerCase().replaceAll(".", "");
  const [first, ...rest] = plain.split(" ");
  return Object.hasOwn(ROOM_FIRST_WORDS, first)
    ? [plain, [ROOM_FIRST_WORDS[first], ...rest].join(" ")]
    : [plain];
}

// The cities whose name starts with `query`, then the cities of each state whose name does.
function roomSearch(cities, query) {
  const named = cities.filter(({ name }) =>
    roomSearchKeys(name).some((key) => key.startsWith(query)),
  );
  const inState = cities.filter(
    (city) =>
      (ROOM_STATES[city.name.slice(-2)] ?? "").toLowerCase().startsWith(query) &&
      !named.includes(city),
  );
  return [...named, ...inState];
}

// The tuner: one popup, which opens over the monitor it changes. Its choices are for a city, and
// for a contest and one of its entries when there are any. `roomTuners` keeps what this returns.
function roomWireTuner(room, state, update) {
  const tuner = room.querySelector("#tuner");
  const part = (id) => tuner.querySelector(`#${id}`);
  const search = tuner.querySelector("input[name=search]");
  const contests = part("tunerContest").querySelector("select");
  // The wall position it changes, the place, contest and entry its choices are for, which of them
  // show, and the button that opened it.
  let open = null;

  const monitorAt = (position) => room.querySelectorAll(".monitor")[state.order[position]];

  // Keeps the tuner whole on screen, since a monitor can be smaller than it, or low in the window.
  const fit = () => {
    const full = room.classList.contains("is-fullscreen");
    const header = full ? 0 : (document.querySelector(".site-header")?.offsetHeight ?? 0);
    // Where a phone's one screen stays as its cities scroll.
    room.style.setProperty("--header-h", `${header}px`);
    if (!open) return;
    tuner.style.translate = "";
    const box = tuner.getBoundingClientRect();
    const spare = box.top - header - ROOM_EDGE_GAP;
    const below = box.bottom - (window.innerHeight - ROOM_EDGE_GAP);
    const up = Math.max(0, Math.min(below, spare));
    const right = Math.max(0, ROOM_EDGE_GAP - box.left);
    tuner.style.translate = `${right}px ${-up}px`;
  };
  new ResizeObserver(fit).observe(room);

  // Whether the screen already shows what `channel` would put there.
  const showing = (channel) => {
    const tuned = state.monitors[state.order[open.at]];
    if (tuned.channel !== channel) return false;
    const { credit, follows } = ROOM_CHANNELS[channel];
    if (credit) return true;
    if (follows === "entry") return tuned.entry === open.entry;
    if (follows === "contest") return tuned.contest === open.contest?.id;
    return tuned.city === open.place.city;
  };

  const showFound = async () => {
    const query = search.value.trim().toLowerCase().replaceAll(".", "");
    const cams = open.view === "cams";
    const choices = (title, cities) => {
      if (cities.length === 0) return [];
      const buttons = cities.map((city) =>
        citiesTag(
          "button",
          { type: "button", "aria-pressed": String(city.name === open.place.city), click: () => pick(city) },
          city.name,
        ),
      );
      return [
        citiesTag("h3", { class: "tuner-title" }, title),
        citiesTag("div", { class: "tuner-choices" }, buttons),
      ];
    };
    const matching = (cities) => (query ? roomSearch(cities, query) : cities);
    const contest = open.contest?.cities ?? [];
    const listed = new Set(contest.map(({ name }) => name));
    const lists = cams
      ? [["Cities with Street Level", matching([...roomCams.values()])]]
      : [
          [open.contest?.label ?? "", matching(contest)],
          ["Around the country", matching(roomCountry.filter(({ name }) => !listed.has(name)))],
        ];
    if (!cams && query.length >= ROOM_SEARCH_MIN) {
      const asked = search.value;
      let all = [];
      try {
        all = await roomCities();
      } catch (error) {
        console.warn("The tuner's search could not load its cities:", error);
      }
      // The player kept typing, or left, while the list loaded.
      if (open?.view !== "cities" || search.value !== asked) return;
      const shown = new Set(lists.flatMap(([, cities]) => cities.map(({ name }) => name)));
      const others = roomSearch(all, query).filter(({ name }) => !shown.has(name));
      lists.push(["More cities", others.slice(0, ROOM_SEARCH_MAX)]);
    }
    const found = lists.flatMap(([title, cities]) => choices(title, cities));
    const none = citiesTag("p", {}, "No city matches that.");
    part("tunerFound").replaceChildren(...(found.length > 0 ? found : [none]));
    fit();
  };

  const show = () => {
    const monitor = monitorAt(open.at);
    if (tuner.parentElement !== monitor) monitor.append(tuner);
    tuner.hidden = false;
    part("tunerCity").textContent = open.place.city;
    showNow();
    part("tunerScreens").hidden = state.screens === 1;
    for (const button of part("tunerScreens").querySelectorAll("button")) {
      const position = Number(button.dataset.screen) - 1;
      button.hidden = position >= state.screens;
      button.setAttribute("aria-pressed", String(position === open.at));
    }
    const choosing = open.view !== "channels";
    part("tunerChannels").hidden = choosing;
    part("tunerCities").hidden = !choosing;
    part("tunerChange").textContent = choosing ? "Back" : "Change city";
    part("tunerCams").setAttribute("aria-pressed", String(open.view === "cams"));
    for (const button of tuner.querySelectorAll("[data-channel]")) {
      const { channel } = button.dataset;
      button.hidden = !roomOffered(channel);
      button.setAttribute("aria-pressed", String(showing(channel)));
      if (channel === "entry") button.disabled = !open.entry;
      // A city without its own camera still shows Street Level, greyed out. Change city lists
      // the cities that have one.
      if (channel === "cam") {
        button.disabled = !roomCamOf(open.place.city);
        button.querySelector("small").textContent = button.disabled
          ? "No camera here"
          : "Live camera";
      }
    }
    part("tunerContest").hidden = !open.contest;
    contests.replaceChildren(...roomContests.map(({ id, label }) => new Option(label, id)));
    contests.value = open.contest?.id ?? "";
    for (const button of room.querySelectorAll("[aria-controls=tuner]")) {
      const tiles = [...room.querySelectorAll(".master-tune")];
      const own = button.closest(".monitor") === monitor || button === open.opener;
      button.setAttribute("aria-expanded", String(own || tiles.indexOf(button) === open.at));
    }
    if (choosing) showFound();
    fit();
  };

  const close = () => {
    if (!open) return;
    const focused = tuner.contains(document.activeElement);
    const { opener } = open;
    open = null;
    tuner.hidden = true;
    search.value = "";
    for (const button of room.querySelectorAll("[aria-controls=tuner]")) {
      button.setAttribute("aria-expanded", "false");
    }
    if (focused) citiesStill(room, opener)?.focus({ preventScroll: true });
  };

  const view = (name) => {
    open.view = name;
    search.value = "";
    part("tunerFound").scrollTop = 0;
    show();
    if (name === "channels") part("tunerChange").focus();
    else if (!touchScreen()) search.focus();
  };

  const tune = (channel) => {
    const { at, place, contest, entry } = open;
    const { follows } = ROOM_CHANNELS[channel];
    const cam = follows === "cam" ? roomCamOf(place.city) : null;
    state.monitors[state.order[at]] = cam
      ? { ...place, channel, cam }
      : follows
        ? roomFollow(place, channel, contest, entry, citiesEntryLabel(contest, entry))
        : { ...place, channel };
    state.last = at;
    close();
    update();
  };

  const pick = (city) => {
    const cams = open.view === "cams";
    open.place = roomCityPlace(city);
    if (cams) tune("cam");
    else view("channels");
  };

  const start = (at, { place, contest, entry }, opener) => {
    open = { at, place, contest, entry, view: "channels", opener };
    search.value = "";
    show();
    tuner.focus({ preventScroll: true });
    // A city's button can be a long way down a phone from the screen it changes.
    if (tuner.getBoundingClientRect().top < 0) monitorAt(at).scrollIntoView({ block: "center" });
    fit();
  };

  tuner.addEventListener("click", (event) => {
    const button = event.target.closest("button");
    if (!button || button.disabled) return;
    if (button.dataset.channel) tune(button.dataset.channel);
    else if (button.dataset.screen) {
      open.at = Number(button.dataset.screen) - 1;
      show();
      // Moving the tuner to another monitor drops the focus.
      button.focus({ preventScroll: true });
    }
  });
  part("tunerClose").addEventListener("click", close);
  part("tunerChange").addEventListener("click", () =>
    view(open.view === "channels" ? "cities" : "channels"),
  );
  part("tunerCams").addEventListener("click", () => view(open.view === "cams" ? "cities" : "cams"));
  contests.addEventListener("change", () => {
    open.contest = roomContest(contests.value);
    open.entry = citiesEntry(state, open.contest);
    show();
  });
  search.addEventListener("input", showFound);
  search.addEventListener("keydown", (event) => {
    if (event.key !== "Enter") return;
    event.preventDefault();
    part("tunerFound").querySelector("button")?.click();
  });
  tuner.addEventListener("keydown", (event) => {
    if (event.key !== "Tab" || tuner.hidden) return;
    const focusables = [
      ...tuner.querySelectorAll("button:not([disabled]), input:not([disabled]), select:not([disabled]), [tabindex]:not([tabindex='-1'])"),
    ].filter((el) => !el.hidden && !el.closest("[hidden]") && el.offsetParent !== null);
    if (focusables.length === 0) return;
    const first = focusables[0];
    const last = focusables[focusables.length - 1];
    if (event.shiftKey && (document.activeElement === first || document.activeElement === tuner)) {
      event.preventDefault();
      last.focus();
    } else if (!event.shiftKey && document.activeElement === last) {
      event.preventDefault();
      first.focus();
    }
  });

  const showNow = () => {
    part("tunerNow").textContent = citiesNow(open.place.city) ?? "";
  };

  return {
    isOpen: () => Boolean(open),
    // The city's temperature, when it arrives after the tuner opened.
    warm: () => open && showNow(),
    close,
    // Esc leaves the cities for the channels, then the tuner.
    back: () => (open.view === "channels" ? close() : view("channels")),
    // A monitor's own Tune button: what it shows now, and the panel's contest and entry.
    toggle: (at, opener) => {
      if (open?.at === at) return close();
      const tuned = state.monitors[state.order[at]];
      const contest = roomContest(tuned.contest) ?? citiesContest(state);
      const { city, lat, lon, region } = tuned;
      const entry = tuned.entry ?? citiesEntry(state, contest);
      start(at, { place: { city, lat, lon, region }, contest, entry }, opener);
    },
    // The city button it opened from, which the panel draws again as its readings change.
    from: () => open?.opener.dataset.key,
    // A city's Tune button. One already on a screen opens there, and any other on the one tuned last.
    openCity: (place, contest, entry, opener) => {
      if (open && open.opener.dataset.key === opener.dataset.key) return close();
      const on = citiesOn(state, place.city)[0];
      const at = on ?? Math.min(state.last ?? 3, state.screens - 1);
      start(at, { place, contest, entry }, opener);
    },
    // Puts a city's tag from the chat on a screen, and brings that screen into view.
    put: (at, place, channel) => {
      open = { at, place };
      tune(channel);
      monitorAt(at).scrollIntoView({ block: "nearest" });
    },
  };
}

function roomOpenTuner() {
  const tuner = roomTuners.get(document.getElementById("watchRoom"));
  return tuner?.isOpen() ? tuner : null;
}

// Reads the running contests again, signed when the player is logged in, so theirs are marked.
async function roomReadContests(room) {
  roomContestsRead = Date.now();
  const url = `${location.origin}/watch/contests`;
  const signer = session.nostrClient;
  try {
    const response = await (signer?.isSignerReady?.()
      ? new AuthorizedClient(signer).get(url)
      : fetch(url));
    if (!response.ok) throw new Error(`the contests answered ${response.status}`);
    const contests = await response.json();
    // Logged out, or into another account, since, which reads them again.
    if (!room.isConnected || session.nostrClient !== signer) return;
    roomContests = contests;
    roomContestSyncs.get(room)?.();
  } catch (error) {
    console.warn("The Watch page could not read its contests:", error);
  }
}

// Whether a contest started or ended since the contests were read. A queue takes a few minutes to
// split into its pools, so each is read for again after ROOM_SPLIT_MS.
function roomContestsDue() {
  return roomContests
    .flatMap(({ start, end }) => [Date.parse(start), Date.parse(end)])
    .flatMap((time) => [time, time + ROOM_SPLIT_MS])
    .some((time) => roomContestsRead < time && time <= Date.now());
}

// With two or four screens, a monitor's plate drags it onto another and the two swap places.
// Dragging `handle` moves `item` with the pointer, and dropping it on another of the room's
// `selector` items swaps the two wall positions `position` reads from them. A plate drags its
// monitor, and a master tuner tile itself.
function roomWireDrag(handle, item, selector, position, state, update) {
  handle.addEventListener("pointerdown", (down) => {
    if (state.screens === 1 || down.button !== 0 || down.target.closest("button")) return;
    handle.setPointerCapture(down.pointerId);
    let target = null;
    const move = (event) => {
      const dx = event.clientX - down.clientX;
      const dy = event.clientY - down.clientY;
      if (!item.classList.contains("is-dragging") && Math.hypot(dx, dy) < ROOM_DRAG_PX) return;
      item.classList.add("is-dragging");
      item.style.translate = `${dx}px ${dy}px`;
      const over = document
        .elementsFromPoint(event.clientX, event.clientY)
        .map((element) => element.closest(selector))
        .find((found) => found && found !== item && !found.hidden);
      if (over === target) return;
      target?.classList.remove("is-drop-target");
      target = over ?? null;
      target?.classList.add("is-drop-target");
    };
    const end = (event) => {
      handle.removeEventListener("pointermove", move);
      handle.removeEventListener("pointerup", end);
      handle.removeEventListener("pointercancel", end);
      item.classList.remove("is-dragging");
      item.style.translate = "";
      target?.classList.remove("is-drop-target");
      if (!target || event.type === "pointercancel") return;
      const from = position(item);
      const to = position(target);
      [state.order[from], state.order[to]] = [state.order[to], state.order[from]];
      update();
    };
    handle.addEventListener("pointermove", move);
    handle.addEventListener("pointerup", end);
    handle.addEventListener("pointercancel", end);
  });
}

function roomShowFullscreen(room, on) {
  room.classList.toggle("is-fullscreen", on);
  for (const label of room.querySelectorAll(".fullscreen-label")) {
    label.textContent = on ? "Exit fullscreen" : "Fullscreen";
  }
}

// iPhones cannot put a page element fullscreen, so there the class alone fills the window.
function roomToggleFullscreen(room) {
  const on = !room.classList.contains("is-fullscreen");
  roomShowFullscreen(room, on);
  if (!document.fullscreenEnabled) return;
  if (on) room.requestFullscreen().catch(() => {});
  else if (document.fullscreenElement) document.exitFullscreen();
}

function roomWireMonitor(room, monitor, index, state, update) {
  monitor
    .querySelector(".tune")
    .addEventListener("click", ({ currentTarget }) =>
      roomTuners.get(room).toggle(state.order.indexOf(index), currentTarget),
    );
  roomWireDrag(
    monitor.querySelector(".plate"),
    monitor,
    "#watchRoom .monitor",
    (found) => state.order.indexOf([...room.querySelectorAll(".monitor")].indexOf(found)),
    state,
    update,
  );

  // A tap shows the fullscreen button for a moment, since a touch screen has no hover, and a
  // double tap or double click goes in or out of fullscreen. Taps are timed here because
  // iPhones do not reliably send dblclick.
  let hideControls = null;
  let lastTap = 0;
  monitor.querySelector(".screen-tap").addEventListener("click", (event) => {
    if (event.timeStamp - lastTap < ROOM_DOUBLE_TAP_MS) {
      lastTap = 0;
      roomToggleFullscreen(room);
      return;
    }
    lastTap = event.timeStamp;
    const pausedVideo = monitor.querySelector(".loop:not([hidden]) video, .cam:not([hidden]) video");
    if (pausedVideo?.paused) pausedVideo.play().catch(() => {});
    monitor.classList.add("show-controls");
    clearTimeout(hideControls);
    hideControls = setTimeout(() => monitor.classList.remove("show-controls"), ROOM_CONTROLS_MS);
  });
}

function setupWatchRoom(room) {
  if (roomsWired.has(room)) return;
  roomsWired.add(room);
  roomContests = JSON.parse(room.dataset.contests ?? "[]");
  roomContestsRead = Date.now();
  roomCountry = JSON.parse(room.dataset.country ?? "[]");
  roomCams.clear();
  for (const cam of JSON.parse(room.dataset.cams ?? "[]")) roomCams.set(cam.name, cam);
  roomLoopChannels = {
    live: [],
    highlights: [],
    regions: {},
    ...JSON.parse(room.dataset.loops ?? "{}"),
  };
  const places = new Map(
    [...roomContests.flatMap(({ cities }) => cities), ...roomCountry].map((city) => {
      const { city: name, ...place } = roomCityPlace(city);
      return [name, place];
    }),
  );
  clearInterval(roomLoopsRefreshTimer);
  roomLoopsRefreshTimer = setInterval(() => {
    if (!room.isConnected) {
      clearInterval(roomLoopsRefreshTimer);
      roomLoopsRefreshTimer = 0;
      return;
    }
    roomRefreshLoops(room, { force: true });
  }, ROOM_LOOPS_REFRESH_MS);
  const spare = roomShuffle(roomCountry.map(roomCityPlace));
  const dead = new Set();
  const state = roomLoad(places, roomDefaults(places, spare, dead));
  const update = () => {
    roomSave(state);
    roomRender(room, state);
  };
  roomLoopSyncs.set(room, () => roomLeaveEmptied(state) && update());
  const tuner = roomWireTuner(room, state, update);
  roomTuners.set(room, tuner);
  citiesWire(room, state, tuner);
  boardWire(room, state);
  mapWire(room, state, tuner);
  liveWire(room, state, update);
  // A camera the screens start on gives way when it does not start, as a contest's does.
  const skipDead = () => {
    const index = state.monitors.findIndex(({ channel, auto }) => auto && channel === "cam");
    const cities = (roomFeatured()?.cities ?? []).map(roomCityPlace);
    if (index >= 0) roomSkipDeadCam(room, state, index, [...cities, ...spare], dead);
  };
  // What follows a queue that has split moves to its pool, and a monitor not tuned yet to the
  // player's own contest, once they are known.
  roomContestSyncs.set(room, () => {
    const defaults = roomDefaults(places, spare, dead);
    for (const [index, tuned] of state.monitors.entries()) {
      if (tuned.auto) {
        if (JSON.stringify(tuned) === JSON.stringify(defaults[index])) continue;
        state.monitors[index] = defaults[index];
        if (defaults[index].channel === "cam") skipDead();
        continue;
      }
      const contest = roomContest(tuned.contest);
      if (!contest) continue;
      state.monitors[index] = roomFollow(tuned, tuned.channel, contest, tuned.entry, tuned.label);
    }
    const picked = roomContest(state.contest?.id);
    if (picked) state.contest.id = picked.id;
    update();
  });

  const tuneContest = (from) => {
    roomTuneContest(state, from);
    update();
    const cities = state.contest?.cities ?? [];
    if (from < 4 && state.screens === 4 && cities.length > 0) {
      roomSkipDeadCam(room, state, state.order[3], cities);
    }
  };

  room.querySelectorAll(".monitor").forEach((monitor, index) => {
    roomWireMonitor(room, monitor, index, state, update);
  });
  for (const [position, tile] of room.querySelectorAll(".master-tile").entries()) {
    const positionOf = (found) => [...room.querySelectorAll(".master-tile")].indexOf(found);
    roomWireDrag(tile, tile, "#watchRoom .master-tile", positionOf, state, update);
    tile
      .querySelector(".master-tune")
      .addEventListener("click", ({ currentTarget }) => tuner.toggle(position, currentTarget));
  }
  for (const button of room.querySelectorAll("[data-set-screens]")) {
    button.addEventListener("click", () => {
      const shown = state.screens;
      state.screens = Number(button.dataset.setScreens);
      state.autoScreens = false;
      tuneContest(shown);
      skipDead();
    });
  }
  room.querySelector("#roomContest").addEventListener("change", (event) => {
    const contest = roomContest(event.target.value);
    if (!contest) {
      state.contest = null;
      return update();
    }
    const cities = contest.cities.map(roomCityPlace);
    // The player's own cities first, then the contest's others, each set in a random order.
    state.contest = {
      id: contest.id,
      cities: [
        ...roomShuffle(cities.slice(0, contest.picked)),
        ...roomShuffle(cities.slice(contest.picked)),
      ],
    };
    // The panel follows the screens. Picking a contest in the panel leaves the screens alone.
    citiesTurn(state, contest);
    tuneContest(0);
  });
  room.querySelector("#roomScanLines").addEventListener("change", (event) => {
    state.scanLines = event.target.checked;
    update();
  });
  for (const [id, shown] of [
    ["roomChatHide", false],
    ["roomChatShow", true],
  ]) {
    room.querySelector(`#${id}`).addEventListener("click", () => {
      state.chat = shown;
      update();
    });
  }
  for (const button of room.querySelectorAll("[data-side-tab]")) {
    button.addEventListener("click", () => {
      const { sideTab } = button.dataset;
      if (sideTab === state.tab) return;
      state.tab = sideTab;
      room.querySelector("#watchChat").hidden = sideTab !== "chat";
      if (sideTab === "chat") watchMarkNew();
      update();
    });
  }
  for (const button of room.querySelectorAll("[data-fullscreen]")) {
    button.addEventListener("click", () => roomToggleFullscreen(room));
  }
  for (const button of room.querySelectorAll("[data-theater]")) {
    button.addEventListener("click", () => {
      state.theater = !state.theater;
      update();
    });
  }
  roomRender(room, state);
  skipDead();
}

// htmx processes the page itself at start and every swapped-in element after,
// so the room and chat start when the Watch party arrives and the chat stops
// when it leaves.
function setupWatch() {
  const begin = () => {
    const room = document.getElementById("watchRoom");
    if (room) setupWatchRoom(room);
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
  // Leaving fullscreen with Esc or the browser's own control, not the room's buttons.
  document.addEventListener("fullscreenchange", () => {
    const room = document.getElementById("watchRoom");
    if (room && !document.fullscreenElement) roomShowFullscreen(room, false);
  });
  // A click or tap anywhere but the open tuner or a Tune button closes the tuner, and so does Esc.
  // The same goes for the emoji picker and a tag's screens.
  document.addEventListener("pointerdown", (event) => {
    if (!event.target.closest?.("#tuner, [aria-controls=tuner]")) roomOpenTuner()?.close();
    if (!event.target.closest?.(".watch-ask, .watch-tag")) tagAskClose();
    const emoji = document.querySelector(".watch-emoji[open]");
    if (emoji && !emoji.contains(event.target)) emoji.open = false;
  });
  document.addEventListener("keydown", (event) => {
    if (event.key !== "Escape") return;
    roomOpenTuner()?.back();
    tagAskClose();
    const emoji = document.querySelector(".watch-emoji[open]");
    if (!emoji) return;
    const focused = emoji.contains(document.activeElement);
    emoji.open = false;
    if (focused) emoji.querySelector("summary").focus();
  });
  // Logging in or out changes whether there is a signer to sign with
  // (components/modals/modals.js announces both). The form shows only with one.
  for (const [event, signedIn] of [
    ["fw:login", true],
    ["fw:logout", false],
  ]) {
    document.body.addEventListener(event, () => {
      const elements = watchElements();
      if (elements?.form) elements.form.hidden = !signedIn;
      if (elements?.signIn) elements.signIn.hidden = signedIn;
      const room = document.getElementById("watchRoom");
      // Another player's own entries and picks.
      citiesForget();
      if (room) roomReadContests(room);
      if (!watchChat.live) return;
      watchEnable(Boolean(watchChat.socket));
      watchResolveNames();
    });
  }
  begin();
}
