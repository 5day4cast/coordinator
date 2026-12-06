const assert = require("node:assert/strict");
const test = require("node:test");
const { loadBundle } = require("./bundle.cjs");

test("a contest tunes the screens shown in wall order to the City tracker, repeating its cities", () => {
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

test("the City tracker asks WeatherStar for only the first pages of four of its screens", () => {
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
