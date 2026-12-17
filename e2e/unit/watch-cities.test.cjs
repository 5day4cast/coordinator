const assert = require("node:assert/strict");
const test = require("node:test");
const { loadBundle } = require("./bundle.cjs");

const FILES = ["pages/watch/cities.js", "pages/watch/live.js", "pages/watch/watch.js"];
const hours = (count) => new Date(Date.now() + count * 3_600_000).toISOString();

// A page that offers `contests`, as the room's setup reads them from `/watch/contests`.
async function watching(contests, names) {
  const bundle = loadBundle(
    FILES,
    {
      location: { origin: "" },
      session: {},
      fetch: async () => ({ ok: true, json: async () => contests }),
    },
    ["roomReadContests", ...names],
  );
  await bundle.roomReadContests({ isConnected: true });
  return bundle;
}

test("a pick says whether it is won or lost for good, or only so far", () => {
  const { citiesStanding, citiesTally, citiesCall } = loadBundle(FILES, {}, [
    "citiesStanding",
    "citiesTally",
    "citiesCall",
  ]);
  const picks = ["is-leaning-wrong", "is-wrong", "is-leaning-right", "is-right", "is-right"].map(
    (mark) => ({ mark, standing: "" }),
  );
  assert.deepEqual(picks.map(citiesStanding), ["Losing", "Lost", "Winning", "Won", "Won"]);
  assert.equal(citiesStanding({ mark: "is-open", standing: "No reading yet" }), "No reading yet");
  assert.deepEqual(
    [...citiesTally(picks)].map(([, text]) => text),
    ["2 won", "1 lost", "1 winning", "1 losing"],
  );

  assert.equal(citiesCall("Warmer than forecast"), "Warmer");
  assert.equal(citiesCall("Over 42.0°F"), "Over 42°");
  assert.equal(citiesCall("In range 49.5–52.0°F"), "49.5–52°");
});

test("entries go by their player, and are numbered when a player has several", () => {
  const { citiesEntries } = loadBundle(FILES, {}, ["citiesEntries"]);
  const named = (mine, rows) =>
    [...citiesEntries({ mine }, rows && { rows })].map(({ entry, name }) => `${entry} ${name}`);
  const rows = [
    { entry: "d", player: "Ned" },
    { entry: "b", player: "Ned" },
    { entry: "c", player: "Dot" },
    { entry: "a", player: "Me" },
  ];
  assert.deepEqual(named(["a"], rows), ["d Ned · 2", "b Ned · 1", "c Dot", "a Your entry"]);
  assert.deepEqual(named(["a", "c"], rows).slice(2), ["c Your entry 2", "a Your entry 1"]);
  // Until the leaderboard is read, a player's own are known.
  assert.deepEqual(named(["a"]), ["a Your entry"]);
});

test("another player's entry opens once its contest starts, and until then the player's own does", async () => {
  const contests = [
    { id: "soon", mine: ["m3"], start: hours(1), end: hours(2), cities: [] },
    { id: "live", mine: ["m1", "m2"], start: hours(-1), end: hours(1), cities: [] },
    { id: "other", mine: [], start: hours(-1), end: hours(1), cities: [] },
  ];
  const { citiesContest, citiesEntry, roomBarContests } = await watching(contests, [
    "citiesContest",
    "citiesEntry",
    "roomBarContests",
  ]);
  const shown = (panel) => {
    const state = { panel };
    const contest = citiesContest(state);
    return [contest.id, citiesEntry(state, contest)];
  };
  assert.deepEqual(shown({ contest: null, entry: null }), ["live", "m1"]);
  assert.deepEqual(shown({ contest: "live", entry: "m2" }), ["live", "m2"]);
  assert.deepEqual(shown({ contest: "live", entry: "theirs" }), ["live", "theirs"]);
  assert.deepEqual(shown({ contest: "soon", entry: "theirs" }), ["soon", "m3"]);
  assert.deepEqual(shown({ contest: "soon", entry: "all" }), ["soon", null]);
  // The player's live contests come before their upcoming ones.
  assert.deepEqual([...roomBarContests()].map(({ id }) => id), ["live", "soon"]);
  // A contest the player is not in starts on every city.
  assert.deepEqual(shown({ contest: "other", entry: null }), ["other", null]);
});

test("what was saved under a queue finds its pool, and what is over goes back to a default", async () => {
  const pool = (id, mine) => ({
    id,
    queue: "queue",
    label: "Chowda Fest",
    mine,
    start: hours(-1),
    end: hours(1),
    cities: [],
  });
  const { roomContest, roomTuned } = await watching(
    [pool("one", []), pool("two", ["m1"])],
    ["roomContest", "roomTuned"],
  );
  assert.equal(roomContest("one").id, "one");
  assert.equal(roomContest("queue").id, "two");

  const saved = { city: "Berlin, NH", lat: 44.6, lon: -71.2, region: "ne" };
  const tuned = (rest) => roomTuned({ ...saved, ...rest }, new Map());
  assert.equal(tuned({ channel: "desk", contest: "queue" }).contest, "two");
  // Saved before a tuning kept its contest.
  assert.equal(tuned({ channel: "entry", entry: "m1" }).contest, "two");
  assert.equal(tuned({ channel: "standings", contest: "gone", end: hours(-1) }), null);
  // An unlisted contest is known only once its player is logged in.
  assert.equal(tuned({ channel: "standings", contest: "gone", end: hours(1) }).contest, "gone");
  assert.equal(tuned({ channel: "nope" }), null);
});

test("a city's temperature is missing only once its station has answered without one", async () => {
  const reports = { KAAA: 0, KBBB: null, KOLD: 5 };
  const cities = Object.keys(reports).map((station) => ({ name: station, station }));
  const contests = [{ id: "live", mine: [], start: hours(-1), end: hours(1), cities }];
  const bundle = loadBundle(
    FILES,
    {
      document: { body: { dataset: { oracleBase: "" } } },
      location: { origin: "" },
      session: {},
      setTimeout,
      fetch: async (url) => {
        const station = url.match(/stations\/(K\w+)/)?.[1];
        const timestamp = hours(station === "KOLD" ? -8 : 0);
        const properties = { timestamp, temperature: { value: reports[station] } };
        // The oracle, asked when the weather service has no reading, has none either.
        const others = url.includes("station_ids") ? [] : contests;
        return { ok: true, json: async () => (station ? { features: [{ properties }] } : others) };
      },
    },
    ["roomReadContests", "citiesNow"],
  );
  await bundle.roomReadContests({ isConnected: true });
  const now = () => [...Object.keys(reports), "Elsewhere, NY"].map((name) => bundle.citiesNow(name));
  const answered = () => new Promise((done) => setTimeout(done, 10));
  assert.deepEqual(now(), [undefined, undefined, undefined, undefined]);
  await answered();
  assert.deepEqual(now(), ["32°", undefined, undefined, undefined]);
  await answered();
  // 0°C, a station with no reading, one that stopped hours ago, and a city in no contest.
  assert.deepEqual(now(), ["32°", null, null, undefined]);
});
