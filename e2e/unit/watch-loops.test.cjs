const assert = require("node:assert/strict");
const test = require("node:test");
const { loadBundle } = require("./bundle.cjs");

test("a satellite loop's caption comes from its file's date and description", () => {
  const { roomLoopCaption } = loadBundle(["pages/watch/watch.js"], {}, ["roomLoopCaption"]);
  // A plain copy: the bundle's objects come from another context.
  const caption = (file) => ({ ...roomLoopCaption(`https://media.example/Satellite%20loops/${file}`) });

  assert.deepEqual(
    caption(
      "2019-06-24%20The%20eruption%20of%20the%20volcano%20Raikoke%20-%20GOES-17%20Band%202%20(0.64%20%C2%B5m).mp4",
    ),
    {
      title: "The eruption of the volcano Raikoke",
      about: "2019-06-24 · GOES-17 Band 2 (0.64 µm) · CSU/CIRA & NOAA",
    },
  );
  // A description that names no imagery, and a file named some other way.
  assert.deepEqual(caption("2017-08-21%20Total%20Solar%20Eclipse.mp4"), {
    title: "Total Solar Eclipse",
    about: "2017-08-21 · CSU/CIRA & NOAA",
  });
  assert.deepEqual(caption("Raikoke%20%2B%20ash.mp4"), {
    title: "Raikoke + ash",
    about: "CSU/CIRA & NOAA",
  });
});

test("roomLoopItem normalizes structured live items and legacy URL strings", () => {
  const { roomLoopItem } = loadBundle(["pages/watch/watch.js"], {}, ["roomLoopItem"]);
  assert.deepEqual(
    {
      ...roomLoopItem({
        url: "https://satellite.5day4cast.com/v/conus-geocolor/abc.mp4",
        title: "Continental US — GeoColor",
        about: "GOES-19 · 15:54 UTC · NOAA · Last 4 hours",
      }),
    },
    {
      url: "https://satellite.5day4cast.com/v/conus-geocolor/abc.mp4",
      title: "Continental US — GeoColor",
      about: "GOES-19 · 15:54 UTC · NOAA · Last 4 hours",
    },
  );
  assert.deepEqual(
    {
      ...roomLoopItem("https://media.example/Satellite%20loops/2017-08-21%20Total%20Solar%20Eclipse.mp4"),
    },
    {
      url: "https://media.example/Satellite%20loops/2017-08-21%20Total%20Solar%20Eclipse.mp4",
      title: "Total Solar Eclipse",
      about: "2017-08-21 · CSU/CIRA & NOAA",
    },
  );
});

test("Orbit Today and Satellite Classics offer independently and refresh live URLs", async () => {
  let fetched = 0;
  const freshLive = [
    {
      url: "https://satellite.5day4cast.com/v/conus-geocolor/v2.mp4",
      title: "Continental US — GeoColor",
      about: "GOES-19 · 16:24 UTC · NOAA · Last 4 hours",
    },
  ];
  const freshHighlights = [
    {
      url: "https://media.example/Satellite%20loops/2019-06-24%20Raikoke.mp4",
      title: "Raikoke",
      about: "2019-06-24 · CSU/CIRA & NOAA",
    },
  ];
  const bundle = loadBundle(
    ["pages/watch/watch.js"],
    {
      fetch: async (url) => {
        assert.equal(url, "/watch/loops");
        fetched += 1;
        return {
          ok: true,
          json: async () => ({ live: freshLive, highlights: freshHighlights }),
        };
      },
    },
    ["roomOffered", "roomPlateText", "roomRefreshLoops"],
  );

  // Neither channel is offered before playlists are loaded.
  assert.equal(bundle.roomOffered("loops"), false);
  assert.equal(bundle.roomOffered("highlights"), false);

  assert.deepEqual([...bundle.roomPlateText({ channel: "loops" })], [
    "Orbit Today",
    "NOAA GOES",
  ]);
  assert.deepEqual([...bundle.roomPlateText({ channel: "highlights" })], [
    "Satellite Classics",
    "CSU/CIRA & NOAA",
  ]);

  const fakeRoom = { isConnected: true, querySelectorAll: () => [] };
  await bundle.roomRefreshLoops(fakeRoom, { force: true });
  assert.equal(fetched, 1);
  assert.equal(bundle.roomOffered("loops"), true);
  assert.equal(bundle.roomOffered("highlights"), true);
});

test("a monitor leaves a loop channel that a refresh empties, rather than sit on a blank screen", async () => {
  const clip = { url: "/satellite/conus/geocolor", title: "CONUS", about: "Live" };
  let payload = { live: [clip], highlights: [clip], regions: { conus: [clip] } };
  const { roomRefreshLoops, roomLeaveEmptied } = loadBundle(
    ["pages/watch/watch.js"],
    { fetch: async () => ({ ok: true, json: async () => payload }) },
    ["roomRefreshLoops", "roomLeaveEmptied"],
  );
  const room = { isConnected: true, querySelectorAll: () => [] };
  const state = { monitors: ["highlights", "loops", "satellite", "city"].map((channel) => ({ channel })) };

  await roomRefreshLoops(room, { force: true });
  assert.equal(roomLeaveEmptied(state), false);

  payload = { ...payload, highlights: [] };
  await roomRefreshLoops(room, { force: true });
  assert.equal(roomLeaveEmptied(state), true);
  assert.deepEqual(
    state.monitors.map(({ channel }) => channel),
    ["hourly", "loops", "satellite", "city"],
  );
});

test("Satellite plays the loops of the region around its city, or of the whole country", async () => {
  const { roomRefreshLoops, roomLoopKind, roomPlateText } = loadBundle(
    ["pages/watch/watch.js"],
    { fetch: async () => ({ ok: true, json: async () => ({ regions: { ne: [{}], conus: [{}] } }) }) },
    ["roomRefreshLoops", "roomLoopKind", "roomPlateText"],
  );
  await roomRefreshLoops({ isConnected: true, querySelectorAll: () => [] }, { force: true });
  const berlin = { city: "Berlin, NH", region: "ne", channel: "satellite" };
  assert.equal(roomLoopKind(berlin), "ne");
  assert.equal(roomLoopKind({ ...berlin, region: null }), "conus");
  assert.equal(roomLoopKind({ ...berlin, channel: "loops" }), "live");
  assert.equal(roomLoopKind({ ...berlin, channel: "city" }), null);
  assert.deepEqual([...roomPlateText(berlin)], ["Berlin, NH", "Satellite"]);
});
