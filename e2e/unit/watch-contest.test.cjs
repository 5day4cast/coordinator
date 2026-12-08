const assert = require("node:assert/strict");
const test = require("node:test");
const { loadBundle } = require("./bundle.cjs");

test("a contest tunes the screens shown in wall order to the Nowcast, repeating its cities", () => {
  const { roomTuneContest } = loadBundle(["pages/watch/watch.js"], {}, ["roomTuneContest"]);
  const room = (screens, cities) => ({
    screens,
    order: [2, 0, 1, 3],
    contest: { id: "a", cities: cities.map((city) => ({ city, lat: 1, lon: 2 })) },
    monitors: ["full", "current", "extended", "hourly"].map((channel) => ({ city: "Home", channel })),
  });
  const tuned = (state) => state.monitors.map(({ city, channel }) => `${city} ${channel}`);

  const one = room(4, ["Buffalo"]);
  roomTuneContest(one, 0);
  assert.deepEqual(tuned(one), ["Buffalo city", "Buffalo city", "Buffalo city", "Buffalo city"]);

  const many = room(2, ["Buffalo", "Syracuse", "Albany"]);
  roomTuneContest(many, 0);
  assert.deepEqual(tuned(many), ["Syracuse city", "Home current", "Buffalo city", "Home hourly"]);

  // Going from two screens to four fills only the two that come on.
  many.screens = 4;
  many.monitors[2].city = "Tuned by hand";
  roomTuneContest(many, 2);
  assert.deepEqual(tuned(many), [
    "Syracuse city",
    "Albany city",
    "Tuned by hand city",
    "Buffalo city",
  ]);
});

test("the Nowcast asks WeatherStar for only the first pages of four of its screens", () => {
  const { roomWeatherstarUrl } = loadBundle(["pages/watch/watch.js"], { URLSearchParams }, ["roomWeatherstarUrl"]);
  const query = (channel) =>
    new URLSearchParams(roomWeatherstarUrl({ channel, lat: 1, lon: 2 }, false).split("?")[1]);

  const city = query("city");
  assert.equal(city.get("hourly"), "true");
  assert.equal(city.get("local-forecast"), "false");
  assert.deepEqual(
    [...city].filter(([key]) => key.endsWith("-pages")),
    [["hazards-pages", "2"], ["hourly-pages", "3"], ["regional-forecast-pages", "1"], ["extended-forecast-pages", "1"]],
  );
  assert.equal([...query("hourly")].some(([key]) => key.endsWith("-pages")), false);
});

test("the Pick tracker asks WeatherStar for its own screen of the entry it follows, and nothing else does", () => {
  const { roomWeatherstarUrl } = loadBundle(["pages/watch/watch.js"], { URLSearchParams }, ["roomWeatherstarUrl"]);
  const query = (tuned) => new URLSearchParams(roomWeatherstarUrl({ lat: 1, lon: 2, ...tuned }, false).split("?")[1]);

  const entry = query({ channel: "entry", entry: "0193f3a0-0000-7000-8000-000000000007" });
  assert.equal(entry.get("pick-tracker"), "true");
  assert.equal(entry.get("current-weather"), "false");
  assert.equal(entry.get("entry"), "0193f3a0-0000-7000-8000-000000000007");

  const city = query({ channel: "city", entry: "0193f3a0-0000-7000-8000-000000000007" });
  assert.equal(city.get("pick-tracker"), "false");
  assert.equal(city.has("entry"), false);
});

test("Standings asks WeatherStar for its own screen of the contest it follows", () => {
  const { roomWeatherstarUrl } = loadBundle(["pages/watch/watch.js"], { URLSearchParams }, ["roomWeatherstarUrl"]);
  const query = new URLSearchParams(
    roomWeatherstarUrl({ channel: "standings", contest: "0193f3a0", lat: 1, lon: 2 }, false).split("?")[1],
  );
  assert.equal(query.get("standings"), "true");
  assert.equal(query.get("pick-tracker"), "false");
  assert.equal(query.get("contest"), "0193f3a0");
  assert.equal(query.has("entry"), false);
});

test("the Contest Desk shows alone, and becomes Standings when more screens come on", () => {
  const { roomShowAlone, roomLeaveAlone, roomWeatherstarUrl } = loadBundle(
    ["pages/watch/watch.js"],
    { URLSearchParams },
    ["roomShowAlone", "roomLeaveAlone", "roomWeatherstarUrl"],
  );
  const query = new URLSearchParams(
    roomWeatherstarUrl({ channel: "desk", contest: "0193f3a0", lat: 1, lon: 2 }, false).split("?")[1],
  );
  assert.equal(query.get("standings"), "true");
  assert.equal(query.get("city-board"), "true");
  assert.equal(query.get("close-calls"), "true");
  assert.equal(query.get("contest"), "0193f3a0");

  const state = {
    screens: 4,
    order: [0, 1, 2, 3],
    monitors: [
      { channel: "full" },
      { channel: "current" },
      { channel: "desk", contest: "0193f3a0" },
      { channel: "loops" },
    ],
  };
  roomShowAlone(state, 2);
  assert.equal(state.screens, 1);
  assert.deepEqual([...state.order], [2, 0, 1, 3]);
  roomLeaveAlone(state);
  assert.equal(state.monitors[2].channel, "desk");

  state.screens = 2;
  roomLeaveAlone(state);
  assert.deepEqual(
    state.monitors.map(({ channel }) => channel),
    ["full", "current", "standings", "loops"],
  );
  // Only a channel made to show alone makes the wall one screen.
  roomShowAlone(state, 0);
  assert.equal(state.screens, 2);
});
