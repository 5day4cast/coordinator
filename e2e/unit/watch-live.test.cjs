const assert = require("node:assert/strict");
const test = require("node:test");
const { loadBundle } = require("./bundle.cjs");

const FILES = ["pages/watch/cities.js", "pages/watch/live.js", "pages/watch/watch.js"];
// A plain copy: the bundle's objects come from another context.
const plain = (value) => JSON.parse(JSON.stringify(value));

test("a reading takes the newest wind when the newest report leaves it out", () => {
  const { liveReading } = loadBundle(FILES, {}, ["liveReading"]);
  const row = (time, temp, wind, more = {}) => ({
    timestamp: `2026-12-17T${time}:00+00:00`,
    temperature: { value: temp },
    windSpeed: { value: wind },
    windDirection: { value: wind === null ? null : 310 },
    windGust: { value: null },
    textDescription: "",
    rawMessage: "",
    ...more,
  });
  // Millinocket, which leaves its wind out of about every other reading.
  const rows = [
    row("06:20", null, null),
    row("06:15", -1, null, { textDescription: "Cloudy", windGust: { value: 51.84 } }),
    row("06:10", -1, 25.92, { windGust: { value: 53.712 } }),
    row("05:50", 0, 31.68, { rawMessage: "KMLT 170550Z AUTO 31017G31KT RMK AO2 P0000" }),
    row("04:53", 0.6, null, { rawMessage: "KMLT 170453Z AUTO 30018G29KT RMK AO2 SLP972" }),
  ];
  assert.deepEqual(plain(liveReading(rows)), {
    at: Date.parse("2026-12-17T06:15:00Z"),
    temp: 30.2,
    sky: "Cloudy",
    wind: "NW 14 kt",
    gust: "gusts 29",
    // The 5:50 report was for a change in the weather, so the hourly one is the 4:53.
    minute: 53,
  });
  // A wind from an hour before is not the wind now.
  assert.equal(liveReading([rows[1], row("05:10", 0, 27)]).wind, null);
  assert.equal(liveReading([row("06:15", 2, 0)]).wind, "Calm");
  // A station that gives no sea level pressure reports on the hour's last quarter too.
  const plainer = ["06:15", "05:55"].map((time) => row(time, 2, 0, { rawMessage: "KIZG AUTO" }));
  assert.equal(liveReading(plainer).minute, 55);
  assert.equal(liveReading([rows[0]]), null);
  assert.equal(liveReading([]), null);
});

test("only warnings in force show, the most severe first and each once", () => {
  const { liveWarnings } = loadBundle(FILES, {}, ["liveWarnings"]);
  const now = Date.parse("2026-12-17T06:00:00Z");
  const alert = (event, severity, ends, expires = "2026-12-17T07:00:00Z") => ({
    event,
    severity,
    ends,
    expires,
  });
  const shown = liveWarnings(
    [
      alert("Winter Weather Advisory", "Moderate", "2026-12-17T12:00:00Z"),
      alert("Flood Warning", "Moderate", null),
      alert("High Wind Warning", "Severe", "2026-12-17T05:00:00Z"),
      alert("Winter Storm Warning", "Severe", "2026-12-17T12:00:00Z"),
      alert("Winter Storm Warning", "Severe", "2026-12-18T12:00:00Z"),
      alert("Tornado Watch", "Extreme", "2026-12-17T12:00:00Z"),
    ],
    now,
  );
  assert.deepEqual(plain(shown), ["Winter Storm Warning", "Flood Warning"]);
});

test("the sun rises and sets when the Naval Observatory says, to a few minutes", () => {
  const { liveSun } = loadBundle(FILES, {}, ["liveSun"]);
  const chicago = { lat: 41.9602, lon: -87.9316 };
  const near = (next, expected) =>
    assert.ok(Math.abs(next - Date.parse(expected)) < 4 * 60_000, new Date(next).toISOString());
  const at = (place, time) => liveSun(place, Date.parse(time));

  // Solstices, in Chicago: up 5:16 AM to 8:29 PM CDT, and 7:15 AM to 4:23 PM CST.
  const summer = at(chicago, "2026-06-21T18:00:00Z");
  assert.equal(summer.up, true);
  near(summer.next, "2026-06-22T01:29:00Z");
  const before = at(chicago, "2026-12-21T09:00:00Z");
  assert.equal(before.up, false);
  near(before.next, "2026-12-21T13:15:00Z");
  // After sunset the next one is tomorrow's.
  const after = at(chicago, "2026-12-21T23:30:00Z");
  assert.equal(after.up, false);
  near(after.next, "2026-12-22T13:15:00Z");

  // Utqiaġvik has no sunrise in December and no sunset in June.
  const north = { lat: 71.285, lon: -156.766 };
  assert.deepEqual(plain(at(north, "2026-12-21T22:00:00Z")), { up: false, next: null });
  assert.deepEqual(plain(at(north, "2026-06-21T10:00:00Z")), { up: true, next: null });
});

test("a city goes by its own station, else the nearest one", () => {
  const { liveStation } = loadBundle(FILES, {}, ["liveStation"]);
  const cities = [
    { name: "Colorado Spring, CO", lat: 38.81, lon: -104.69, station: "KCOS" },
    { name: "Denver, CO", lat: 39.57, lon: -104.85, station: "KAPA" },
    { name: "Denver, CO", lat: 39.85, lon: -104.66, station: "KDEN" },
    { name: "Aurora, CO", lat: 39.84, lon: -104.65 },
  ];
  const station = (city, lat, lon) => liveStation({ city, lat, lon }, cities);
  // Denver has two, and each place in it goes by its own.
  assert.equal(station("Denver, CO", 39.8466, -104.6562), "KDEN");
  assert.equal(station("Denver, CO", 39.5701, -104.8493), "KAPA");
  // A camera's city can be spelled another way than its station's.
  assert.equal(station("Colorado Springs, CO", 38.83, -104.82), "KCOS");
  assert.equal(station("Grand Junction, CO", 39.12, -108.53), null);
});

test("the next hourly report is at most an hour away", () => {
  const { liveMinutesTo, liveAgo } = loadBundle(FILES, {}, ["liveMinutesTo", "liveAgo"]);
  const at = (time) => Date.parse(`2026-12-17T${time}:00Z`);
  assert.equal(liveMinutesTo(53, at("06:41")), 12);
  assert.equal(liveMinutesTo(53, at("06:53")), 60);
  assert.equal(liveMinutesTo(53, at("06:58")), 55);
  assert.equal(liveAgo(at("06:40"), at("06:41")), "1 min ago");
  assert.equal(liveAgo(at("04:30"), at("06:41")), "2 hr ago");
  // A clock a little behind the station's.
  assert.equal(liveAgo(at("06:42"), at("06:41")), "just now");
});

test("the line follows the plate, and a contest or a satellite has none", () => {
  const { livePlace, roomCams } = loadBundle(FILES, {}, ["livePlace", "roomCams"]);
  roomCams.set("Elmira, NY", { name: "Elmira, NY", lat: 42.1, lon: -76.9 });
  const berlin = { city: "Berlin, NH", lat: 44.6, lon: -71.2 };
  const shown = (tuned) => livePlace({ ...berlin, ...tuned })?.city ?? null;
  assert.equal(shown({ channel: "city" }), "Berlin, NH");
  assert.equal(shown({ channel: "satellite" }), "Berlin, NH");
  // A camera saved beside another city names its own on the plate.
  assert.equal(shown({ channel: "cam", cam: "Elmira, NY" }), "Elmira, NY");
  for (const channel of ["desk", "standings", "entry", "loops", "highlights"]) {
    assert.equal(shown({ channel }), null, channel);
  }
});
