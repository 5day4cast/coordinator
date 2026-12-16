const assert = require("node:assert/strict");
const test = require("node:test");
const { loadBundle } = require("./bundle.cjs");

test("a contest tunes the screens in wall order to its Contest Desk, its Standings, then two Nowcasts when none of its cities has a camera", () => {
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
  assert.deepEqual(tuned(one), ["Buffalo standings", "Buffalo city", "Buffalo desk", "Buffalo city"]);
  assert.deepEqual([one.monitors[2].contest, one.monitors[0].contest], ["a", "a"]);

  const many = room(1, ["Buffalo", "Syracuse", "Albany"]);
  roomTuneContest(many, 0);
  assert.deepEqual(tuned(many), ["Home full", "Home current", "Buffalo desk", "Home hourly"]);

  // Going from one screen to four fills only the three that come on.
  many.screens = 4;
  many.monitors[2].city = "Tuned by hand";
  roomTuneContest(many, 1);
  assert.deepEqual(tuned(many), [
    "Buffalo standings",
    "Buffalo city",
    "Tuned by hand desk",
    "Syracuse city",
  ]);
});

test("a contest's fourth screen is Street Level in its first city with its own camera", () => {
  const { roomTuneContest, roomCamOf, roomFollowed } = loadBundle(["pages/watch/watch.js"], {}, [
    "roomTuneContest",
    "roomCamOf",
    "roomFollowed",
  ]);
  for (const cam of ["Albany, NY", "Buffalo, NY", "St. Louis, MO", "Washington, DC"]) {
    roomFollowed.cam.set(cam, {});
  }
  const state = {
    screens: 4,
    order: [0, 1, 2, 3],
    // The player's picks come first. Schenectady is next to Albany but has no camera of its own.
    contest: {
      id: "a",
      cities: ["Schenectady, NY", "Buffalo-Niagara, NY", "Albany, NY"].map((city) => ({ city })),
    },
    monitors: [],
  };
  roomTuneContest(state, 0);
  assert.deepEqual(
    state.monitors.map(({ city, channel, cam }) => [city, channel, cam]),
    [
      ["Schenectady, NY", "desk", undefined],
      ["Schenectady, NY", "standings", undefined],
      ["Schenectady, NY", "city", undefined],
      ["Buffalo-Niagara, NY", "cam", "Buffalo, NY"],
    ],
  );

  assert.equal(roomCamOf("St Louis, MO"), "St. Louis, MO");
  assert.equal(roomCamOf("Washington, VA"), "Washington, DC");
  // The same name in another state, and a name that only starts with the same letters.
  assert.equal(roomCamOf("Albany, GA"), undefined);
  assert.equal(roomCamOf("Buffalora, NY"), undefined);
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

test("the Contest Desk asks WeatherStar for its three screens of the contest it follows", () => {
  const { roomWeatherstarUrl } = loadBundle(["pages/watch/watch.js"], { URLSearchParams }, ["roomWeatherstarUrl"]);
  const query = new URLSearchParams(
    roomWeatherstarUrl({ channel: "desk", contest: "0193f3a0", lat: 1, lon: 2 }, false).split("?")[1],
  );
  assert.equal(query.get("standings"), "true");
  assert.equal(query.get("city-board"), "true");
  assert.equal(query.get("close-calls"), "true");
  assert.equal(query.get("contest"), "0193f3a0");
});
