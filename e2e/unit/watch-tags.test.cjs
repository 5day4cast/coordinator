const assert = require("node:assert/strict");
const test = require("node:test");
const { loadBundle } = require("./bundle.cjs");

const FILES = [
  "pages/watch/cities.js",
  "pages/watch/live.js",
  "pages/watch/tags.js",
  "pages/watch/watch.js",
];
const CITIES = [
  { name: "Berlin, NH", tag: "berlin" },
  { name: "Berlin, WI" },
  { name: "Dallas-Ft Worth, TX", tag: "dallas-ft-worth" },
  { name: "Portland, ME", tag: "portland-me" },
  { name: "Portland, OR", tag: "portland-or" },
  { name: "St Louis, MO", tag: "st-louis" },
];

// The tags of a page that knows `CITIES`, where only Portland, OR has a street camera.
async function tags(names) {
  const bundle = loadBundle(FILES, { fetch: async () => ({ ok: true, json: async () => CITIES }) }, [
    "tagLoad",
    "roomCams",
    ...names,
  ]);
  bundle.roomCams.set("Portland, OR", { name: "Portland, OR" });
  await bundle.tagLoad();
  return bundle;
}

test("a tag is a button for its city and channel, and everything else stays text", async () => {
  const { tagSplit } = await tags(["tagSplit"]);
  const said = (text, most = 5) =>
    [...tagSplit(text, most, ({ city, channel }) => [city.name, channel]).parts]
      .filter((part) => part !== "")
      .map((part) => (typeof part === "string" ? part : part.join(" ")));

  assert.deepEqual(said("look at #berlin!"), ["look at ", "Berlin, NH city", "!"]);
  assert.deepEqual(said("#Berlin-Hourly #dallas-ft-worth"), [
    "Berlin, NH hourly",
    " ",
    "Dallas-Ft Worth, TX city",
  ]);
  assert.deepEqual(said("#portland-or-street"), ["Portland, OR cam"]);

  for (const text of [
    // Two cities have the name, no contest is held there, or there is no such city or channel.
    "#portland",
    "#berlin-wi",
    "#atlantis",
    "#berlin-tonight",
    // Berlin has no camera, and contests and satellites have no city.
    "#berlin-street",
    "#berlin-desk",
    "#berlin-constructor",
    "#constructor",
    "#__proto__",
    // Part of something else.
    "https://evil.example/#berlin",
    "a#berlin",
    "##berlin",
    "&#berlin;",
    "#berliner",
    "#berlin_wall",
    "we're #1",
  ]) {
    assert.deepEqual(said(text), [text], text);
  }
  assert.deepEqual(said("#berlin".concat(" #berlin".repeat(2)), 2), [
    "Berlin, NH city",
    " ",
    "Berlin, NH city",
    " #berlin",
  ]);
});

test("a message keeps its markup as text around its tags", async () => {
  const { tagSplit } = await tags(["tagSplit"]);
  const { parts } = tagSplit('<img src=x onerror="alert(1)"> #berlin', 5, () => null);
  assert.deepEqual([...parts], ['<img src=x onerror="alert(1)"> ', null, ""]);
});

test("the list offers cities, then the channels of the one named", async () => {
  const { tagOffer } = await tags(["tagOffer"]);
  const offered = (word) => [...tagOffer(word).offers].map(({ tag }) => tag);

  assert.deepEqual(offered("port"), ["portland-me", "portland-or"]);
  assert.deepEqual(offered("portland-o"), ["portland-or"]);
  // A first word spelled the other way.
  assert.deepEqual(offered("saint-l"), ["st-louis"]);
  assert.deepEqual(offered("atl"), []);

  // Enter sends a whole tag, and completes part of one.
  assert.equal(tagOffer("berl").first, true);
  assert.equal(tagOffer("berlin").first, false);
  const channels = offered("berlin");
  assert.equal(channels[0], "berlin");
  assert.ok(channels.includes("berlin-hourly"));
  assert.ok(!channels.includes("berlin-street"));
  assert.deepEqual(offered("portland-or-st"), ["portland-or-street"]);
  assert.equal(tagOffer("portland-or-st").first, true);
  assert.equal(tagOffer("portland-or-street").first, false);
});
