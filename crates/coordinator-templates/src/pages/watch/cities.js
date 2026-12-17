// The Watch party's Cities tab: the cities of one entry, any player's in any running contest, or
// only the player's favorites among them, with how each pick is doing and a button that puts the
// city on a screen. The picks and readings are the leaderboard's own, which holds them back
// until a contest starts, except a player's own, for which the request is signed.

// How often the panel is drawn again, and how old what it read may be by then, in milliseconds.
const CITIES_EVERY_MS = 60_000;
const CITIES_FRESH_MS = 55_000;
// The same for a city's temperature, which stations report about hourly, and for a player's own
// picks before a contest starts, which a Nostr extension may ask them to sign for.
const CITIES_SLOW_MS = 10 * 60_000;
// A reading older than this is not the temperature now.
const CITIES_OLD_MS = 3 * 60 * 60_000;
// Where cities fold to a line each, as narrow as where the monitors stack (watch.css).
const CITIES_PHONE = "(max-width: 640px)";

const CITIES_STATS = { temp_high: "High", temp_low: "Low", wind_speed: "Wind" };
// How a pick stands, by its mark: for good once its reading can no longer turn it, else if the
// contest ended now.
const CITIES_STANDINGS = {
  "is-right": "Won",
  "is-leaning-right": "Winning",
  "is-leaning-wrong": "Losing",
  "is-wrong": "Lost",
};
// How an entry's bar runs, from right to wrong, as WeatherStar's Standings draws it.
const CITIES_MARKS = ["is-right", "is-leaning-right", "is-open", "is-leaning-wrong", "is-wrong"];

// What the panel has read, by address: the data, when, and whether it is being read now.
const citiesHeld = new Map();
// Draws the panel again once something it asked for arrives.
let citiesArrived = () => {};
let citiesTimer = 0;
// The menu open in the panel ("contest" or "entry"), and the city unfolded on a phone.
let citiesMenu = null;
let citiesUnfolded = null;

// An element with `props`, whose functions are listeners, around `children`. The page's policy
// allows no HTML from a script.
function citiesTag(tag, props = {}, ...children) {
  const element = document.createElement(tag);
  for (const [name, value] of Object.entries(props)) {
    if (typeof value === "function") element.addEventListener(name, value);
    else if (value === true) element.setAttribute(name, "");
    else if (value !== false && value != null) element.setAttribute(name, value);
  }
  element.append(...children.flat().filter((child) => child != null && child !== false));
  return element;
}

// What the panel showed last. A null contest or entry is the player's own, if they have one, and
// the "all" entry is every city in the contest with nobody's picks.
function citiesLoad(saved) {
  const text = (value) => (typeof value === "string" ? value : null);
  const favorites = Array.isArray(saved?.favorites) ? saved.favorites : [];
  return {
    contest: text(saved?.contest),
    entry: text(saved?.entry),
    // The favorite cities by name, in whichever entry they come up, and whether only they show.
    favorites: favorites.filter(text),
    onlyFavorites: saved?.onlyFavorites === true,
  };
}

// Turns the panel to `contest`, at the player's own entry.
function citiesTurn(state, contest) {
  Object.assign(state.panel, { contest: contest.id, entry: null });
  citiesMenu = null;
}

// Drops what was read, as another player may be logged in.
function citiesForget() {
  citiesHeld.clear();
}

// What is held from `url`, read again once it is `fresh` milliseconds old.
function citiesRead(url, fresh = CITIES_FRESH_MS, signer = null) {
  const held = citiesHeld.get(url) ?? { data: null, at: -Infinity, reading: false };
  citiesHeld.set(url, held);
  if (held.reading || Date.now() - held.at < fresh) return held.data;
  held.reading = true;
  (signer ? new AuthorizedClient(signer).get(url) : fetch(url))
    .then((response) => {
      if (!response.ok) throw new Error(`${url} answered ${response.status}`);
      return response.json();
    })
    .then((data) => {
      held.data = data;
    })
    .catch((error) => console.warn("The Cities panel could not read:", error))
    .finally(() => {
      held.reading = false;
      held.at = Date.now();
      citiesArrived();
    });
  return held.data;
}

function citiesApi(path) {
  return `${document.body.dataset.apiBase ?? ""}/api/v1/${path}`;
}

function citiesBoard(contest) {
  return citiesRead(citiesApi(`competitions/${contest.id}/board`));
}

// An entry's place and picks. Its own player's are signed for while only they may see them: until
// the contest starts, and in a Survivor's open week.
function citiesProgress(contest, entry) {
  const url = citiesApi(`entries/${entry}/progress`);
  const hidden = contest.mine.includes(entry) && (contest.weekly || !roomStarted(contest));
  const signer = hidden && session.nostrClient?.isSignerReady?.() ? session.nostrClient : null;
  return citiesRead(url, signer ? CITIES_SLOW_MS : CITIES_FRESH_MS, signer);
}

// A contest city's temperature now, as `37°`, from the last report of its station: null when the
// station gives none, and undefined until it has been asked, or for any other city.
function citiesNow(name) {
  const city = roomContests.flatMap(({ cities }) => cities).find((known) => known.name === name);
  if (!city?.station) return undefined;
  const url = `https://api.weather.gov/stations/${city.station}/observations/latest`;
  const report = citiesRead(url, CITIES_SLOW_MS)?.properties;
  if (!report && citiesHeld.get(url).at < 0) return undefined;
  const celsius = report?.temperature?.value;
  if (typeof celsius !== "number" || Date.now() - Date.parse(report.timestamp) > CITIES_OLD_MS) {
    return null;
  }
  return `${Math.round(celsius * 1.8 + 32)}°`;
}

// The contest the panel shows: the one picked, the bar's, or the first one worth watching.
function citiesContest(state) {
  return (
    roomContest(state.panel.contest) ??
    roomContest(state.contest?.id) ??
    roomBarContests()[0] ??
    roomContests[0]
  );
}

// The entry of `contest` the panel shows, or null for every city with nobody's picks.
function citiesEntry(state, contest) {
  const own = contest?.mine[0] ?? null;
  const { entry } = state.panel;
  if (!contest || contest !== citiesContest(state) || !entry) return own;
  if (entry === "all") return null;
  if (contest.mine.includes(entry)) return entry;
  // Other players' open once the contest starts.
  return roomStarted(contest) ? entry : own;
}

// The entries of `contest` as its leaderboard ranks them, each named: the player's own by number,
// and another's by their player, numbered when they have more than one.
function citiesEntries(contest, board) {
  const { mine } = contest;
  const rows = board?.rows ?? mine.map((entry) => ({ entry, picks: [] }));
  return rows.map((row) => {
    const own = mine.includes(row.entry);
    // Ids are in the order the entries were made.
    const theirs = own
      ? mine
      : rows
          .filter(({ entry, player }) => player === row.player && !mine.includes(entry))
          .map(({ entry }) => entry)
          .sort();
    const number = theirs.length > 1 ? ` ${theirs.indexOf(row.entry) + 1}` : "";
    const name = own ? `Your entry${number}` : `${row.player}${number && ` ·${number}`}`;
    return { ...row, own, name };
  });
}

// An entry as a monitor's plate names it. The player's own go by their contest.
function citiesEntryLabel(contest, entry) {
  const own = contest?.mine.indexOf(entry) ?? -1;
  if (own >= 0) return contest.label + (contest.mine.length > 1 ? ` · entry ${own + 1}` : "");
  const board = contest && citiesBoard(contest);
  return citiesEntries(contest ?? { mine: [] }, board).find((row) => row.entry === entry)?.name;
}

// The wall positions of the screens shown that are tuned to the city `name`.
function citiesOn(state, name) {
  return state.order
    .slice(0, state.screens)
    .map((index, position) => [state.monitors[index], position])
    .filter(([{ channel, city }]) => {
      const { credit, follows } = ROOM_CHANNELS[channel];
      return city === name && !credit && (!follows || follows === "cam");
    })
    .map(([, position]) => position);
}

// `Over 42°`, `49–52°` or a Survivor's `Warmer`, for a narrow column.
function citiesCall(call) {
  return call
    .replace("In range ", "")
    .replace(" than forecast", "")
    .replaceAll("°F", "°")
    .replaceAll(" knots", " kt")
    .replace(/\.0(?=\D)/g, "");
}

// How a pick stands in a word. One with no reading yet, or left out of the score, says so itself.
function citiesStanding({ mark, standing }) {
  return CITIES_STANDINGS[mark] ?? standing;
}

// How many picks stand each way, as `2 won`, the settled ones first. A folded city's one line.
function citiesTally(picks) {
  const counts = new Map();
  for (const pick of ["is-right", "is-wrong", "is-leaning-right", "is-leaning-wrong"]) {
    const count = picks.filter(({ mark }) => mark === pick).length;
    if (count > 0) counts.set(pick, `${count} ${CITIES_STANDINGS[pick].toLowerCase()}`);
  }
  return [...counts];
}

// When a contest starts or ends.
function citiesWhen({ start, end }) {
  const left = (time) => untilText((Date.parse(time) - Date.now()) / 1_000);
  if (Date.parse(start) > Date.now()) return `Starts in ${left(start)}`;
  if (Date.parse(end) > Date.now()) return `Ends in ${left(end)}`;
  return "Waiting for the result";
}

function citiesSats(sats) {
  // The amount and its unit stay on one line.
  return `${sats.toLocaleString("en-US")}\u00a0sats`;
}

// What stands between an entry and the next prize up, or what it wins as things are.
function citiesPrize({ winnings, next_prize: next, lead }) {
  if (next) {
    const behind = next.points > 0 ? `${next.score} from` : "Tied for";
    const note = winnings > 0 ? `Winning ${citiesSats(winnings)} now` : "";
    return [`${behind} ${citiesSats(next.sats)}`, next.points > 0 ? note : "Behind on the tiebreak"];
  }
  if (winnings > 0) return [citiesSats(winnings), lead === 0 ? "Ahead on the tiebreak" : "Winning now"];
  return null;
}

// The button of the panel that `button` was, drawn again since, or `button` itself.
function citiesStill(room, button) {
  if (button.isConnected) return button;
  return [...room.querySelectorAll("#watchCities [data-key]")].find(
    ({ dataset }) => dataset.key === button.dataset.key,
  );
}

function citiesWire(room, state, tuner) {
  citiesMenu = null;
  citiesUnfolded = null;
  let drawing = false;
  // Several answers can arrive at once, and a button being pressed must outlast them.
  citiesArrived = () => {
    if (drawing) return;
    drawing = true;
    const draw = () => {
      if (room.querySelector("#watchCities:active")) return setTimeout(draw, 200);
      drawing = false;
      citiesRender(room, state);
      boardRender(room, state);
      tuner.warm();
    };
    setTimeout(draw);
  };
  clearInterval(citiesTimer);
  citiesTimer = setInterval(() => {
    if (!room.isConnected) return clearInterval(citiesTimer);
    if (document.hidden) return;
    if (roomContestsDue()) roomReadContests(room);
    citiesArrived();
  }, CITIES_EVERY_MS);
  const phone = matchMedia(CITIES_PHONE);
  phone.addEventListener("change", () => room.isConnected && citiesArrived());
}

// Draws the panel, which asks for what it needs as it goes and is drawn again as that arrives.
function citiesRender(room, state) {
  const box = room.querySelector("#watchCities");
  if (box.hidden || !state.chat || !box.isConnected) return;
  const { panel } = state;
  const focused = box.contains(document.activeElement) ? document.activeElement : null;
  const change = (changes) => {
    Object.assign(panel, changes);
    citiesMenu = null;
    roomSave(state);
    citiesRender(room, state);
  };
  const contest = citiesContest(state);
  const shown = contest
    ? citiesOne(room, state, contest, change)
    : [citiesTag("p", { class: "cities-note" }, "No contest is running right now.")];
  box.replaceChildren(...shown.filter(Boolean));
  if (focused?.dataset.key) citiesStill(room, focused)?.focus({ preventScroll: true });
}

// One entry: the contest and entry lists, its place, and its cities.
function citiesOne(room, state, contest, change) {
  const entry = citiesEntry(state, contest);
  const board = citiesBoard(contest);
  const entries = citiesEntries(contest, board);
  const row = entries.find((known) => known.entry === entry);
  const menu = (name, value) =>
    citiesTag(
      "div",
      { class: "cities-pick" },
      citiesTag("span", { class: "tuner-title", "aria-hidden": "true" }, name),
      citiesTag(
        "button",
        {
          type: "button",
          "data-key": `menu ${name}`,
          "aria-expanded": String(citiesMenu === name),
          "aria-label": `${name}: ${value}`,
          click: () => {
            citiesMenu = citiesMenu === name ? null : name;
            citiesRender(room, state);
          },
        },
        citiesTag("span", {}, value),
      ),
    );
  const menus = citiesTag(
    "div",
    { class: "cities-picks" },
    menu("Contest", contest.label),
    menu("Entry", entry ? (row?.name ?? "Loading…") : "Every city"),
  );
  if (citiesMenu === "Contest") return [menus, citiesContestMenu(contest, change)];
  if (citiesMenu === "Entry") return [menus, citiesEntryMenu(contest, entry, entries, board, change)];

  const started = roomStarted(contest);
  const progress = entry && citiesProgress(contest, entry);
  // Each city with its picks, or why there are none.
  let cities = [];
  let note = null;
  if (!entry) {
    // Everyone's view of the contest: the readings so far, where anyone has a pick.
    cities = contest.cities.map(({ name }) => [name, board?.cities ?? []]);
  } else if (!progress) {
    note = "Loading the picks…";
  } else if (progress.picks.length === 0) {
    note = contest.weekly
      ? "This week's pick shows here once the week's picks lock."
      : "No picks to show.";
  } else {
    cities = [...new Set(progress.picks.map(({ city }) => city))].map((city) => [city, progress.picks]);
  }
  const { favorites, onlyFavorites } = state.panel;
  const starred = cities.filter(([city]) => favorites.includes(city));
  if (onlyFavorites && cities.length > 0 && starred.length === 0) {
    note = "None of these cities is a favorite. Turn off Only favorites to see them and add some.";
  }
  const cards = (onlyFavorites ? starred : cities).map(([city, lines]) =>
    citiesCard(room, state, {
      contest,
      entry,
      city,
      picks: lines.filter((line) => line.city === city),
    }),
  );
  const tied = entries.filter(({ place }) => place && place === row?.place).length > 1;
  const [place, of] = progress?.place?.split(" of ") ?? [];
  const prize = progress && started && citiesPrize(progress);
  const count = board?.rows.length ?? contest.entries;
  const about = [
    entry ? progress?.score : `${count} ${count === 1 ? "entry" : "entries"}`,
    citiesWhen(contest),
  ];
  const summary = citiesTag(
    "div",
    { class: "cities-summary" },
    citiesTag(
      "div",
      {},
      place &&
        citiesTag(
          "strong",
          { class: "cities-rank" },
          `${tied ? "Tied " : ""}${place}`,
          citiesTag("small", {}, ` of ${of}`),
        ),
      citiesTag("p", {}, about.filter(Boolean).join(" · ")),
    ),
    prize &&
      citiesTag(
        "div",
        { class: "cities-prize" },
        citiesTag("strong", {}, prize[0]),
        citiesTag("p", {}, prize[1]),
      ),
  );
  const leaderboard =
    started &&
    citiesTag(
      "button",
      { type: "button", "data-key": "board", click: () => boardOpen(room, state, contest) },
      "Leaderboard",
    );
  const filter = citiesTag(
    "button",
    {
      type: "button",
      "data-key": "only favorites",
      "aria-pressed": String(onlyFavorites),
      click: () => change({ onlyFavorites: !onlyFavorites }),
    },
    `★ Only favorites (${starred.length})`,
  );
  return [
    menus,
    citiesTag("h2", { class: "cities-who" }, entry ? (row?.name ?? "") : "Every city"),
    summary,
    citiesTag("div", { class: "cities-actions" }, leaderboard, cities.length > 0 && filter),
    note && citiesTag("p", { class: "cities-note" }, note),
    ...cards,
  ];
}

// The running contests under their titles, the player's own and the live ones first.
function citiesGroups() {
  return ["Your", "Other"]
    .flatMap((whose) =>
      ["live", "upcoming"].map((when) => [
        `${whose} ${when} contests`,
        roomContests.filter(
          (contest) =>
            contest.mine.length > 0 === (whose === "Your") &&
            roomStarted(contest) === (when === "live"),
        ),
      ]),
    )
    .filter(([, contests]) => contests.length > 0);
}

function citiesContestMenu(shown, change) {
  return citiesTag(
    "div",
    { class: "cities-menu" },
    citiesGroups().flatMap(([title, contests]) => [
      citiesTag("h3", { class: "tuner-title" }, title),
      ...contests.map((contest) => {
        const { id, label, entries, mine } = contest;
        const count = `${entries} ${entries === 1 ? "entry" : "entries"}`;
        return citiesTag(
          "button",
          {
            type: "button",
            "data-key": `contest ${id}`,
            "aria-pressed": String(contest === shown),
            click: () => change({ contest: id, entry: null }),
          },
          citiesTag("span", { class: "cities-name" }, label, citiesTag("small", {}, citiesWhen(contest))),
          citiesTag("small", {}, mine.length > 0 ? `${mine.length} of ${count} yours` : count),
        );
      }),
    ]),
  );
}

function citiesEntryMenu(contest, shown, entries, board, change) {
  const line = ({ entry, name, place, score, picks }) => {
    const ordered = [...picks].sort((a, b) => CITIES_MARKS.indexOf(a) - CITIES_MARKS.indexOf(b));
    return citiesTag(
      "button",
      {
        type: "button",
        "data-key": `entry ${entry}`,
        "aria-pressed": String(entry === shown),
        click: () => change({ contest: contest.id, entry }),
      },
      citiesTag("span", { class: "cities-place" }, place ?? ""),
      citiesTag("span", { class: "cities-name" }, name),
      citiesTag(
        "span",
        { class: "cities-bar", "aria-hidden": "true" },
        ordered.map((mark) => citiesTag("i", { class: mark })),
      ),
      citiesTag("span", { class: "cities-score" }, place ? (score ?? "").replace(" pts", "") : ""),
    );
  };
  const own = entries.filter((row) => row.own);
  const others = entries.filter((row) => !row.own);
  const title = (text) => citiesTag("h3", { class: "tuner-title" }, text);
  const opens = new Date(contest.start).toLocaleString(undefined, {
    weekday: "short",
    hour: "numeric",
    minute: "2-digit",
  });
  const locked = others.length === 1 ? "1 other entry. You" : `${others.length} other entries. You`;
  return citiesTag(
    "div",
    { class: "cities-menu" },
    own.length > 0 && [title("Yours"), ...own.map(line)],
    !board && citiesTag("p", { class: "cities-note" }, "Loading the entries…"),
    others.length > 0 && [
      title(own.length > 0 ? "Other players" : "Players"),
      ...(roomStarted(contest)
        ? others.map(line)
        : [
            citiesTag(
              "p",
              { class: "cities-note" },
              `${locked} can open ${others.length === 1 ? "it" : "them"} when the contest starts, ${opens}.`,
            ),
          ]),
    ],
    title("No entry"),
    citiesTag(
      "button",
      {
        type: "button",
        "data-key": "entry all",
        "aria-pressed": String(!shown),
        click: () => change({ contest: contest.id, entry: "all" }),
      },
      citiesTag("span", { class: "cities-name" }, "Every city in the contest, nobody's picks"),
    ),
  );
}

// A city, its picks and how each stands, its Tune button, and whether it is a favorite. On a phone
// it is folded to one line until pressed.
function citiesCard(room, state, { contest, entry, city: name, picks }) {
  const { panel } = state;
  const city = contest.cities.find((known) => known.name === name);
  const key = `${contest.id} ${entry ?? "all"} ${name}`;
  const favorite = panel.favorites.includes(name);
  const phone = matchMedia(CITIES_PHONE).matches;
  const unfolded = !phone || citiesUnfolded === key;
  const tuner = roomTuners.get(room);
  const on = state.screens > 1 ? citiesOn(state, name).map((position) => position + 1) : [];
  // Before the start there is nothing to say of any pick.
  const judged = (pick) => pick.mark && roomStarted(contest);
  const tally = citiesTally(picks.filter(judged));

  const now = citiesNow(name);
  const heading = [
    citiesTag(
      "span",
      { class: "city-name" },
      name,
      now !== undefined &&
        citiesTag(
          "span",
          {
            class: now ? "city-now" : "city-now is-missing",
            title: !now && "Its weather station isn't reporting a temperature right now",
          },
          now ?? "–",
          citiesTag("small", {}, now ? " now" : " missing"),
        ),
    ),
    !unfolded &&
      tally.length > 0 &&
      citiesTag(
        "small",
        { class: "city-tally" },
        tally.map(([mark, text]) => citiesTag("span", { class: mark }, text)),
      ),
  ];
  const head = phone
    ? citiesTag(
        "button",
        {
          type: "button",
          class: "city-fold",
          "data-key": `fold ${key}`,
          "aria-expanded": String(unfolded),
          click: () => {
            citiesUnfolded = unfolded ? null : key;
            citiesRender(room, state);
          },
        },
        citiesTag("span", {}, heading),
      )
    : citiesTag("h3", { class: "city-head" }, heading);
  const tune =
    city &&
    citiesTag(
      "button",
      {
        type: "button",
        class: "tune",
        "data-key": `tune ${key}`,
        "aria-controls": "tuner",
        "aria-expanded": String(tuner?.from() === `tune ${key}`),
        "aria-label": `Put ${name} on a screen`,
        click: ({ currentTarget }) =>
          tuner.openCity(roomCityPlace(city), contest, entry, currentTarget),
      },
      citiesTag("span", {}, "Tune"),
      room.querySelector(".tv-icon").cloneNode(true),
    );
  // Everyone's view of a contest has readings and nobody's picks.
  const whose = picks.some(({ call }) => call);
  const cell = (text, name) => citiesTag("td", { class: name }, text ?? "");
  const rows = picks.map((pick) =>
    citiesTag(
      "tr",
      {},
      citiesTag("th", { scope: "row" }, CITIES_STATS[pick.stat] ?? pick.stat),
      whose && [cell(pick.forecast), cell(citiesCall(pick.call), "pick-call")],
      cell(pick.now, "pick-now"),
      whose &&
        citiesTag(
          "td",
          {},
          judged(pick) &&
            citiesTag(
              "span",
              { class: `pick-standing ${pick.mark}` },
              ["is-right", "is-wrong"].includes(pick.mark) &&
                document.getElementById("watchLock").content.cloneNode(true),
              citiesStanding(pick),
            ),
        ),
    ),
  );
  const titles = ["", ...(whose ? ["Forecast", "Pick"] : []), "So far", ...(whose ? [""] : [])];
  const table = citiesTag(
    "table",
    { class: whose ? "city-picks" : "city-picks is-readings" },
    citiesTag(
      "thead",
      {},
      citiesTag(
        "tr",
        {},
        titles.map((title) => citiesTag(title ? "th" : "td", title ? { scope: "col" } : {}, title)),
      ),
    ),
    citiesTag("tbody", {}, rows),
  );
  const add = citiesTag(
    "button",
    {
      type: "button",
      class: "city-favorite",
      "data-key": `favorite ${key}`,
      "aria-pressed": String(favorite),
      click: () => {
        panel.favorites = favorite
          ? panel.favorites.filter((other) => other !== name)
          : [...panel.favorites, name];
        roomSave(state);
        citiesRender(room, state);
      },
    },
    favorite ? "★ In favorites" : "☆ Add to favorites",
  );
  return citiesTag(
    "article",
    { class: "city-card" },
    citiesTag("div", { class: "city-top" }, head, tune),
    unfolded && rows.length > 0 && table,
    unfolded &&
      citiesTag(
        "div",
        { class: "city-foot" },
        add,
        on.length > 0 &&
          citiesTag("span", {}, `On ${on.length > 1 ? "screens" : "screen"} ${on.join(" and ")}`),
      ),
  );
}
