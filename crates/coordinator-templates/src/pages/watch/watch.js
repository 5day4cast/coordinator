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
  said.append(...watchSaid(message.content));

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
// show and in what order, the scan lines, theater mode, whether the chat shows, the contest
// picked and each tuning are kept in this browser.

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
  // Manually curated highlight clips from the site's media folder.
  highlights: { label: "Satellite Classics", displays: [], loops: "highlights", credit: "CSU/CIRA & NOAA" },
  // A live traffic camera in a city, so the room sees its weather on the ground right now.
  cam: { label: "Street Level", displays: [], follows: "cam" },
};

// Each monitor's channel until the player tunes it. A site with no satellite loops shows the
// fourth the hourly forecast instead.
const ROOM_DEFAULT_CHANNELS = ["full", "current", "extended", "loops"];

// How long a monitor shows each satellite loop, in milliseconds.
const ROOM_LOOP_MS = 20_000;
// Refresh live NOAA URLs and curated highlights in long-running tabs before R2 hashes expire.
const ROOM_LOOPS_REFRESH_MS = 10 * 60_000;
const ROOM_LOOPS_RETRY_MS = 30_000;
const ROOM_LOOP_CREDIT = "CSU/CIRA & NOAA";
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

// A tuner's search suggests nothing until it has this many letters, and at most this many cities.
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
let roomLoopChannels = { live: [], highlights: [] };
let roomLoopsRefreshTimer = 0;
let roomLoopsLastFetch = 0;
// The loop player of each monitor tuned to a satellite loop channel.
const roomLoopPlayers = new WeakMap();
// Per-room sync hook so `/watch/loops` updates channel dropdowns and rescues emptied channels.
const roomLoopSyncs = new WeakMap();
// What the channels that follow something can follow, by id, from the page: the player's running
// entries, the running contests, and the city cameras.
let roomFollowed = { entry: new Map(), contest: new Map(), cam: new Map() };
// hls.js, imported the first time a monitor shows a camera.
let roomHlsLoading = null;
// The player of each monitor tuned to Street Level.
const roomCamPlayers = new WeakMap();

// The saved setup, with anything no longer valid set back to its default. `places` are the
// listed cities by name, for a tuning saved before tunings kept where they are, and `contests`
// the ids the contest list offers.
function roomLoad(places, contests) {
  let saved = {};
  try {
    saved = JSON.parse(localStorage.getItem(ROOM_KEY)) ?? {};
  } catch (_) {
    // Nothing saved, or storage is off.
  }
  const names = [...places.keys()];
  const order = [0, 1, 2, 3];
  return {
    screens: [1, 2, 4].includes(saved.screens) ? saved.screens : 1,
    scanLines: saved.scanLines === true,
    chat: saved.chat !== false,
    theater: saved.theater === true,
    // The contest picked, with its cities in the order the screens show them.
    contest:
      contests.has(saved.contest?.id) && Array.isArray(saved.contest.cities)
        ? {
            id: saved.contest.id,
            cities: saved.contest.cities.map((place) => roomPlace(place, places)).filter(Boolean),
          }
        : null,
    // The monitor at each position on the wall.
    order:
      saved.order?.length === order.length && order.every((index) => saved.order.includes(index))
        ? saved.order
        : order,
    monitors: ROOM_DEFAULT_CHANNELS.map((channel, index) => {
      const monitor = saved.monitors?.[index];
      const fallback = names[index % names.length];
      const followed = Object.fromEntries(
        Object.entries(roomFollowed).map(([kind, known]) => [
          kind,
          known.has(monitor?.[kind]) ? monitor[kind] : undefined,
        ]),
      );
      const shows = (id) =>
        roomOffered(id) && (!ROOM_CHANNELS[id].follows || followed[ROOM_CHANNELS[id].follows]);
      return {
        ...(roomPlace(monitor, places) ?? { city: fallback, ...places.get(fallback) }),
        channel: [monitor?.channel, channel, "hourly"].find(shows),
        ...followed,
      };
    }),
  };
}

// A channel the monitors can show: a loop channel needs clips to play, and one that follows
// something needs something to follow.
function roomOffered(channel) {
  if (!Object.hasOwn(ROOM_CHANNELS, channel ?? "")) return false;
  const { loops, follows } = ROOM_CHANNELS[channel];
  return (
    (!loops || (roomLoopChannels[loops]?.length ?? 0) > 0) &&
    (!follows || roomFollowed[follows].size > 0)
  );
}

function roomPlace(monitor, places) {
  if (typeof monitor?.city !== "string") return null;
  if (Number.isFinite(monitor.lat) && Number.isFinite(monitor.lon)) {
    return { city: monitor.city, lat: monitor.lat, lon: monitor.lon };
  }
  return places.has(monitor.city) ? { city: monitor.city, ...places.get(monitor.city) } : null;
}

// Tunes the monitors at wall positions `from` up to the screens shown to the picked contest: its
// Contest Desk, its Standings, its first city's Nowcast, then Street Level.
function roomTuneContest(state, from) {
  const { id, cities = [] } = state.contest ?? {};
  if (cities.length === 0) return;
  const screens = [
    { ...cities[0], channel: "desk", contest: id },
    { ...cities[0], channel: "standings", contest: id },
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

// Moves the contest's camera on the fourth screen to the next one when it has not started in time.
// It leaves alone a screen the player tuned since, and waits while they have its tuner open.
function roomSkipDeadCam(room, state, cities, dead = new Set()) {
  const index = state.order[3];
  const tuned = state.monitors[index];
  if (tuned.channel !== "cam") return;
  setTimeout(() => {
    const monitor = room.querySelectorAll(".monitor")[index];
    if (!room.isConnected || monitor.hidden || state.monitors[index] !== tuned) return;
    const video = monitor.querySelector(".cam video");
    if (video.readyState >= HTMLMediaElement.HAVE_CURRENT_DATA) return;
    if (monitor.querySelector(".tuner").hidden) {
      dead.add(tuned.cam);
      state.monitors[index] = roomContestCam(cities, dead);
      roomSave(state);
      // Only this screen, so a tuner open on another keeps what the player is picking.
      roomRenderPosition(room, state, state.order.indexOf(index));
    }
    roomSkipDeadCam(room, state, cities, dead);
  }, ROOM_CAM_START_MS);
}

// The camera of the city named `name`, if it has its own. A station's name may add to its city's,
// as Buffalo-Niagara's does, and writes St. without the dot.
function roomCamOf(name) {
  const parts = (city) => city.replaceAll(".", "").split(", ");
  const [station, state] = parts(ROOM_CAM_NAMES[name] ?? name);
  return [...roomFollowed.cam.keys()].find((cam) => {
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

// Selects `place` in a tuner's city list. A city found by search joins the list on its own.
function roomSelectCity(select, place) {
  if (![...select.options].some((option) => option.value === place.city)) {
    let found = select.querySelector("optgroup.found");
    if (!found) {
      found = document.createElement("optgroup");
      found.className = "found";
      found.label = "Found by search";
      select.append(found);
    }
    const option = new Option(place.city, place.city);
    option.dataset.lat = String(place.lat);
    option.dataset.lon = String(place.lon);
    found.replaceChildren(option);
  }
  select.value = place.city;
}

// The monitor at wall `position`. Monitors move by CSS order, since moving an iframe in the page
// reloads it.
function roomRenderMonitor(monitor, tuned, position, shown, scanLines) {
  monitor.hidden = !shown;
  monitor.style.order = String(position);
  roomSelectCity(monitor.querySelector("select[name=city]"), tuned);
  monitor.querySelector("select[name=channel]").value = tuned.channel;
  for (const kind of Object.keys(roomFollowed)) {
    if (tuned[kind]) monitor.querySelector(`select[name=${kind}]`).value = tuned[kind];
  }
  roomShowTunerFields(monitor.querySelector(".tuner"), tuned.channel);
  const [city, channel] = roomPlateText(tuned);
  monitor.querySelector(".plate-city").textContent = city;
  monitor.querySelector(".plate-channel").textContent = channel;
  // A monitor that is off unloads, rather than play unseen.
  const { loops: loopKind = null, follows } = ROOM_CHANNELS[tuned.channel];
  const cam = follows === "cam" ? roomFollowed.cam.get(tuned.cam) : null;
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
// city, or for a satellite loop channel, which shows no city, the channel and its credit.
function roomPlateText(tuned) {
  const { label, loops, credit, follows } = ROOM_CHANNELS[tuned.channel];
  if (loops) return [label, credit ?? ROOM_LOOP_CREDIT];
  return [follows ? roomFollowed[follows].get(tuned[follows]).label : tuned.city, label];
}

// A channel that follows an entry or a contest asks for one; loop channels need no city.
function roomShowTunerFields(tuner, channel) {
  const { follows, loops } = ROOM_CHANNELS[channel];
  const hideCity = Boolean(follows) || Boolean(loops);
  tuner.querySelector(".tuner-search").hidden = hideCity;
  tuner.querySelector(".tuner-city").hidden = hideCity;
  for (const kind of Object.keys(roomFollowed)) {
    const field = tuner.querySelector(`.tuner-${kind}`);
    if (!field) continue;
    field.hidden = kind !== follows;
    // The browser refuses to send a form with a required list it cannot show.
    field.querySelector("select").required = !field.hidden;
  }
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

// Rebuilds a tuner's channel dropdown when channels appear or disappear after a live refresh.
function roomSyncChannels(room, state) {
  let changed = false;
  for (const monitor of state.monitors) {
    if (!roomOffered(monitor.channel)) {
      monitor.channel = "hourly";
      changed = true;
    }
  }
  room.querySelectorAll(".monitor").forEach((monitor, index) => {
    const select = monitor.querySelector("select[name=channel]");
    if (!select) return;
    // An open tuner keeps what the player picked but has not tuned in to yet.
    const current = select.value;
    select.replaceChildren(...roomChannelOptions());
    if (roomOffered(current)) {
      select.value = current;
    } else {
      select.value = state.monitors[index].channel;
      roomShowTunerFields(monitor.querySelector(".tuner"), select.value);
    }
  });
  if (changed) {
    roomSave(state);
    roomRender(room, state);
  }
}

// Plays the `kind` ("live" or "highlights") loops on `monitor` in a random order, each for
// ROOM_LOOP_MS, or stops them when `kind` is null.
function roomPlayLoops(monitor, kind) {
  const box = monitor.querySelector(".loop");
  const video = box.querySelector("video");
  const player = roomLoopPlayers.get(monitor);
  const on = Boolean(kind) && (roomLoopChannels[kind]?.length ?? 0) > 0;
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
  const play = () => {
    // The page was left: htmx swapped the room out.
    if (!monitor.isConnected) return roomPlayLoops(monitor, null);
    const list = roomLoopChannels[kind] ?? [];
    if (list.length === 0) return roomPlayLoops(monitor, null);
    if (started.order.length === 0) started.order = roomShuffle([...list]);
    const { url, title, about } = roomLoopItem(started.order.pop());
    if (!url) return;
    box.querySelector(".loop-title").textContent = title;
    box.querySelector(".loop-about").textContent = about;
    video.src = url;
    video.play().catch(() => {});
  };
  started.onPlaying = () => {
    started.errors = 0;
  };
  started.onError = () => {
    if (roomLoopPlayers.get(monitor) !== started || !video.getAttribute("src")) return;
    started.errors += 1;
    roomRefreshLoops(monitor.closest("#watchRoom"));
    const limit = Math.max((roomLoopChannels[kind] ?? []).length, 1);
    if (started.errors <= limit) {
      clearTimeout(started.skipTimer);
      started.skipTimer = setTimeout(play, 500);
    }
  };
  video.addEventListener("playing", started.onPlaying);
  video.addEventListener("error", started.onError);
  started.timer = setInterval(play, ROOM_LOOP_MS);
  roomLoopPlayers.set(monitor, started);
  play();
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
  const player = { cam, hls: null, retry: 0, onError: null };
  player.onError = () => {
    if (roomCamPlayers.get(monitor) !== player || player.retry) return;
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
  video.play().catch(() => {});
}

// The Showing list's choices. Street Level says how many cameras it has, so a player knows there is
// a list of them to browse.
function roomChannelOptions() {
  return Object.entries(ROOM_CHANNELS)
    .filter(([id]) => roomOffered(id))
    .map(([id, { label }]) => {
      const cams = id === "cam" ? ` · ${roomFollowed.cam.size} cams` : "";
      return new Option(label + cams, id);
    });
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
  if (contest) contest.value = state.contest?.id ?? "";
  // The picked contest's cities come first in each tuner.
  for (const select of room.querySelectorAll(".monitor select[name=city]")) {
    const group = [...select.querySelectorAll("optgroup[data-contest]")].find(
      (optgroup) => optgroup.dataset.contest === state.contest?.id,
    );
    if (group && select.firstElementChild !== group) select.prepend(group);
  }
  room.querySelector("#roomChatShow").hidden = state.chat;
  for (const label of room.querySelectorAll(".theater-label")) {
    label.textContent = state.theater ? "Exit theater" : "Theater";
  }
  // One screen's own plate carries these buttons instead.
  room.querySelector("#roomTheater").hidden = state.screens === 1;
  room.querySelector("#roomFullscreen").hidden = state.screens === 1;
  state.order.forEach((_, position) => roomRenderPosition(room, state, position));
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
  tile
    .querySelector(".master-tune")
    .setAttribute("aria-controls", monitor.querySelector(".tuner").id);
}

// Each Tune button names its tuner in aria-controls: the monitor's own, and in theater with one or
// four screens the master tuner's tile for where the monitor sits.
function roomTuneButtons(tuner) {
  return document.querySelectorAll(`#watchRoom [aria-controls="${tuner.id}"]`);
}

function roomShowTuner(monitor, open) {
  const tuner = monitor.querySelector(".tuner");
  tuner.hidden = !open;
  for (const button of roomTuneButtons(tuner)) {
    button.setAttribute("aria-expanded", String(open));
  }
  if (!open) {
    // Through the search's own handler, which also puts back the city it blanked.
    const input = tuner.querySelector("input[name=search]");
    input.value = "";
    input.dispatchEvent(new Event("input"));
  }
}

function roomCities() {
  roomCitiesLoading ??= fetch("/watch/cities")
    .then((response) => {
      if (!response.ok) throw new Error(`the city list answered ${response.status}`);
      return response.json();
    })
    .then((cities) =>
      cities.map((city) => ({
        ...city,
        keys: roomSearchKeys(city.name),
        state: (ROOM_STATES[city.name.slice(-2)] ?? "").toLowerCase(),
      })),
    )
    .catch((error) => {
      // The next search asks again.
      roomCitiesLoading = null;
      throw error;
    });
  return roomCitiesLoading;
}

function roomSearchKeys(name) {
  const plain = name.toLowerCase();
  const [first, ...rest] = plain.split(" ");
  return Object.hasOwn(ROOM_FIRST_WORDS, first)
    ? [plain, [ROOM_FIRST_WORDS[first], ...rest].join(" ")]
    : [plain];
}

// The cities whose name starts with `query`, then the cities of each state whose name does.
function roomSearch(cities, query) {
  const named = cities.filter((city) => city.keys.some((key) => key.startsWith(query)));
  const inState = cities.filter((city) => city.state.startsWith(query) && !named.includes(city));
  return [...named, ...inState].slice(0, ROOM_SEARCH_MAX);
}

// The tuner's search lists matching cities as the player types, and blanks the City list
// meanwhile. A click, or the arrow keys and Enter, tunes in to one.
function roomWireSearch(monitor) {
  const tuner = monitor.querySelector(".tuner");
  const input = monitor.querySelector("input[name=search]");
  const list = monitor.querySelector(".tuner-suggestions");
  const select = monitor.querySelector("select[name=city]");
  let matches = [];
  let active = -1;
  // The city the list showed before the player typed, put back if they pick none.
  let before = null;
  const show = (found) => {
    matches = found;
    active = -1;
    list.replaceChildren(
      ...found.map((city, index) => {
        const item = document.createElement("li");
        item.id = `${list.id}-${index}`;
        item.setAttribute("role", "option");
        item.dataset.index = String(index);
        item.textContent = city.name;
        return item;
      }),
    );
    list.hidden = found.length === 0;
    input.setAttribute("aria-expanded", String(!list.hidden));
    input.removeAttribute("aria-activedescendant");
  };
  const highlight = (index) => {
    list.querySelector("[aria-selected=true]")?.removeAttribute("aria-selected");
    active = index;
    const item = list.children[index];
    item.setAttribute("aria-selected", "true");
    item.scrollIntoView({ block: "nearest" });
    input.setAttribute("aria-activedescendant", item.id);
  };
  const restore = () => {
    if (before !== null) select.value = before;
    before = null;
  };
  const pick = (city) => {
    before = null;
    roomSelectCity(select, { city: city.name, lat: city.lat, lon: city.lon });
    tuner.requestSubmit();
  };

  input.addEventListener("input", async () => {
    const typed = input.value;
    if (typed.trim() === "") {
      restore();
      return show([]);
    }
    if (before === null) {
      before = select.value;
      select.selectedIndex = -1;
    }
    const query = typed.trim().toLowerCase().replaceAll(".", "");
    if (query.length < ROOM_SEARCH_MIN) return show([]);
    let cities;
    try {
      cities = await roomCities();
    } catch (error) {
      console.warn("The tuner's search could not load its cities:", error);
      return show([]);
    }
    // The player kept typing while the list loaded.
    if (input.value !== typed) return;
    show(roomSearch(cities, query));
  });
  input.addEventListener("keydown", (event) => {
    if (list.hidden) return;
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      const step = event.key === "ArrowDown" ? 1 : -1;
      highlight(
        active < 0 && step < 0
          ? matches.length - 1
          : (active + step + matches.length) % matches.length,
      );
    } else if (event.key === "Enter") {
      event.preventDefault();
      pick(matches[Math.max(active, 0)]);
    } else if (event.key === "Escape") {
      // Ends the search, not the tuner.
      event.stopPropagation();
      input.value = "";
      restore();
      show([]);
    }
  });
  input.addEventListener("blur", () => {
    restore();
    show([]);
  });
  // Keeps the focus in the box, so its blur does not empty the list before a click lands.
  list.addEventListener("mousedown", (event) => event.preventDefault());
  list.addEventListener("click", (event) => {
    const item = event.target.closest("[role=option]");
    if (item) pick(matches[Number(item.dataset.index)]);
  });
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
  const channel = monitor.querySelector("select[name=channel]");
  channel.append(...roomChannelOptions());
  const city = monitor.querySelector("select[name=city]");
  const cam = monitor.querySelector("select[name=cam]");
  const tuner = monitor.querySelector(".tuner");
  monitor
    .querySelector(".tune")
    .addEventListener("click", () => roomShowTuner(monitor, tuner.hidden));
  channel.addEventListener("change", () => {
    roomShowTunerFields(tuner, channel.value);
    // Street Level asks which city, unless one of its cameras is already on.
    const tuned = state.monitors[index];
    cam.value = tuned.channel === "cam" ? tuned.cam : "";
  });
  // The hidden City list follows the camera, for when the player goes on to another channel.
  cam.addEventListener("change", () => {
    const { city: name, lat, lon } = cam.selectedOptions[0].dataset;
    roomSelectCity(city, { city: name, lat, lon });
  });
  tuner.addEventListener("submit", (event) => {
    event.preventDefault();
    const { follows } = ROOM_CHANNELS[channel.value];
    const followed = follows
      ? tuner.querySelector(`select[name=${follows}]`).selectedOptions[0]
      : null;
    if (followed) {
      state.monitors[index] = {
        city: followed.dataset.city,
        lat: Number(followed.dataset.lat),
        lon: Number(followed.dataset.lon),
        channel: channel.value,
        [follows]: followed.value,
      };
    } else {
      const place = city.selectedOptions[0];
      if (!place) return;
      state.monitors[index] = {
        city: place.value,
        lat: Number(place.dataset.lat),
        lon: Number(place.dataset.lon),
        channel: channel.value,
      };
    }
    roomShowTuner(monitor, false);
    update();
  });
  roomWireSearch(monitor);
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
    monitor.classList.add("show-controls");
    clearTimeout(hideControls);
    hideControls = setTimeout(() => monitor.classList.remove("show-controls"), ROOM_CONTROLS_MS);
  });
}

function setupWatchRoom(room) {
  if (roomsWired.has(room)) return;
  roomsWired.add(room);
  const places = new Map(
    [...room.querySelector(".monitor select[name=city]").options].map((option) => [
      option.value,
      { lat: Number(option.dataset.lat), lon: Number(option.dataset.lon) },
    ]),
  );
  const contest = room.querySelector("#roomContest");
  const contests = new Set([...(contest?.options ?? [])].map((option) => option.value));
  contests.delete("");
  roomLoopChannels = {
    live: JSON.parse(room.dataset.loops ?? "[]"),
    highlights: JSON.parse(room.dataset.highlights ?? "[]"),
  };
  clearInterval(roomLoopsRefreshTimer);
  roomLoopsRefreshTimer = setInterval(() => {
    if (!room.isConnected) {
      clearInterval(roomLoopsRefreshTimer);
      roomLoopsRefreshTimer = 0;
      return;
    }
    roomRefreshLoops(room, { force: true });
  }, ROOM_LOOPS_REFRESH_MS);
  roomFollowed = Object.fromEntries(
    Object.keys(roomFollowed).map((kind) => [
      kind,
      new Map(
        [...(room.querySelector(`.monitor select[name=${kind}]`)?.options ?? [])]
          .filter((option) => option.value)
          .map((option) => [option.value, { label: option.textContent, ...option.dataset }]),
      ),
    ]),
  );
  const state = roomLoad(places, contests);
  roomLoopSyncs.set(room, () => roomSyncChannels(room, state));
  const update = () => {
    roomSave(state);
    roomRender(room, state);
  };

  const tuneContest = (from) => {
    roomTuneContest(state, from);
    update();
    const cities = state.contest?.cities ?? [];
    if (from < 4 && state.screens === 4 && cities.length > 0) roomSkipDeadCam(room, state, cities);
  };

  room.querySelectorAll(".monitor").forEach((monitor, index) => {
    roomWireMonitor(room, monitor, index, state, update);
  });
  for (const tile of room.querySelectorAll(".master-tile")) {
    const position = (found) => [...room.querySelectorAll(".master-tile")].indexOf(found);
    roomWireDrag(tile, tile, "#watchRoom .master-tile", position, state, update);
  }
  for (const button of room.querySelectorAll(".master-tune")) {
    button.addEventListener("click", () => {
      const tuner = document.getElementById(button.getAttribute("aria-controls"));
      roomShowTuner(tuner.closest(".monitor"), tuner.hidden);
    });
  }
  for (const button of room.querySelectorAll("[data-set-screens]")) {
    button.addEventListener("click", () => {
      const shown = state.screens;
      state.screens = Number(button.dataset.setScreens);
      tuneContest(shown);
    });
  }
  contest?.addEventListener("change", () => {
    const option = contest.selectedOptions[0];
    if (!option?.value) {
      state.contest = null;
      update();
    } else {
      const cities = JSON.parse(option.dataset.cities).map(({ name, lat, lon }) => ({
        city: name,
        lat,
        lon,
      }));
      // The player's own cities first, then the contest's others, each set in a random order.
      const picked = Number(option.dataset.picked ?? 0);
      state.contest = {
        id: option.value,
        cities: [...roomShuffle(cities.slice(0, picked)), ...roomShuffle(cities.slice(picked))],
      };
      tuneContest(0);
    }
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
  // A click or tap anywhere but an open tuner or a Tune button for it closes the tuner, and so does
  // Esc. The same goes for the emoji picker.
  document.addEventListener("pointerdown", (event) => {
    for (const tuner of document.querySelectorAll("#watchRoom .tuner:not([hidden])")) {
      const monitor = tuner.closest(".monitor");
      if (tuner.contains(event.target)) continue;
      if ([...roomTuneButtons(tuner)].some((button) => button.contains(event.target))) continue;
      roomShowTuner(monitor, false);
    }
    const emoji = document.querySelector(".watch-emoji[open]");
    if (emoji && !emoji.contains(event.target)) emoji.open = false;
  });
  document.addEventListener("keydown", (event) => {
    if (event.key !== "Escape") return;
    for (const tuner of document.querySelectorAll("#watchRoom .tuner:not([hidden])")) {
      const monitor = tuner.closest(".monitor");
      const focused = tuner.contains(document.activeElement);
      roomShowTuner(monitor, false);
      if (focused) [...roomTuneButtons(tuner)].find((button) => button.checkVisibility())?.focus();
    }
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
      if (!watchChat.live) return;
      watchEnable(Boolean(watchChat.socket));
      watchResolveNames();
    });
  }
  begin();
}
