const assert = require("node:assert/strict");
const test = require("node:test");
const { loadBundle } = require("./bundle.cjs");

const FILES = ["pages/watch/cities.js", "pages/watch/map.js", "pages/watch/watch.js"];
const city = (name, lat, lon) => ({ name, lat, lon });

test("the map puts a place where shared_map.rs does, and leaves out what is off it", () => {
  const { mapPoint } = loadBundle(FILES, {}, ["mapPoint"]);
  // The corners of the part of the country usa-map.svg draws.
  assert.deepEqual({ ...mapPoint({ lat: 49.3931, lon: -124.75 }) }, { x: 0, y: 0 });
  const corner = mapPoint({ lat: 24.545874, lon: -66.95 });
  assert.ok(Math.abs(corner.x - 599.96) < 0.01 && Math.abs(corner.y - 327.28) < 0.01);
  // Denver, between them, a Mercator map's parallels spreading to the north.
  const { x, y } = mapPoint({ lat: 39.8466, lon: -104.6562 });
  assert.ok(Math.abs(x - 208.57) < 0.01 && Math.abs(y - 139.22) < 0.01, `${x}, ${y}`);
  assert.equal(mapPoint({ lat: 61.2, lon: -149.9 }), null);
});

test("each city in the lower 48 is one point, marked when it has a street camera", () => {
  const { mapPoints, roomCams } = loadBundle(FILES, {}, ["mapPoints", "roomCams"]);
  roomCams.set("Buffalo, NY", city("Buffalo, NY", 42.9, -78.9));
  const cities = [
    city("Berlin, NH", 44.6, -71.2),
    city("Buffalo-Niagara, NY", 42.9, -78.7),
    city("Nome, AK", 64.5, -165.4),
    // A contest's city that new contests can be held in too.
    city("Berlin, NH", 44.6, -71.2),
  ];
  const kinds = [...mapPoints(cities)].map(({ city, kind }) => `${city.name} ${kind}`);
  assert.deepEqual(kinds, ["Berlin, NH other", "Buffalo-Niagara, NY cam"]);
});

test("a press is on the nearest city in reach, and names never cover each other", () => {
  const { mapNearest, mapNames } = loadBundle(FILES, {}, ["mapNearest", "mapNames"]);
  const point = (name, x, y, kind = "other") => ({ x, y, kind, city: { name } });
  const points = [point("Near, NY", 10, 10), point("Far, NY", 30, 10)];
  assert.equal(mapNearest(points, 12, 10, 5).city.name, "Near, NY");
  assert.equal(mapNearest(points, 20, 10, 5), null);

  const view = { left: 0, top: 0, right: 200, bottom: 100 };
  const names = (list) => [...mapNames(list, 10, view)].map(({ text, anchor }) => `${text} ${anchor}`);
  assert.deepEqual(names([point("Alone, NY", 50, 50)]), ["Alone start"]);
  // By the edge a name goes on the other side, and one with no room left is not written.
  assert.deepEqual(names([point("Edgeville, NY", 195, 50)]), ["Edgeville end"]);
  const crowd = Array.from({ length: 9 }, (_, i) => point(`City ${i}, NY`, 100, 50));
  assert.equal(names(crowd).length, 4);
});
