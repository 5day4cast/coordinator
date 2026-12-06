const assert = require("node:assert/strict");
const test = require("node:test");
const { loadBundle } = require("./bundle.cjs");

test("a contest tunes the screens shown in wall order to the hourly forecast, repeating its cities", () => {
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
  assert.deepEqual(tuned(one), ["Buffalo hourly", "Buffalo hourly", "Buffalo hourly", "Buffalo hourly"]);

  const many = room(2, ["Buffalo", "Syracuse", "Albany"]);
  roomTuneContest(many, 0);
  assert.deepEqual(tuned(many), ["Syracuse hourly", "Home current", "Buffalo hourly", "Home hourly"]);

  // Going from two screens to four fills only the two that come on.
  many.screens = 4;
  many.monitors[2].city = "Tuned by hand";
  roomTuneContest(many, 2);
  assert.deepEqual(tuned(many), [
    "Syracuse hourly",
    "Albany hourly",
    "Tuned by hand hourly",
    "Buffalo hourly",
  ]);
});
