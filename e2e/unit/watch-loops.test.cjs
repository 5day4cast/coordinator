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

test("roomSyncChannels adds newly available channels and falls back emptied monitors to hourly", async () => {
  class FakeOption {
    constructor(text, value) {
      this.text = text;
      this.value = value;
    }
  }
  const select = {
    value: "highlights",
    options: [],
    replaceChildren(...items) {
      this.options = items;
    },
  };
  const fakeMonitor = {
    querySelector: (sel) => (sel === "select[name=channel]" ? select : null),
  };
  const fakeRoom = {
    isConnected: true,
    querySelectorAll: (sel) => (sel === ".monitor" ? [fakeMonitor] : []),
  };
  const state = {
    screens: 1,
    order: [0],
    monitors: [{ channel: "highlights", city: "Chicago, IL", lat: 41.96, lon: -87.93 }],
  };

  let payload = {
    live: [{ url: "/satellite/conus/geocolor", title: "CONUS", about: "Live" }],
    highlights: [{ url: "https://media.example/a.mp4", title: "A", about: "2020" }],
  };
  const bundle = loadBundle(
    ["pages/watch/watch.js"],
    {
      Option: FakeOption,
      fetch: async () => ({ ok: true, json: async () => payload }),
    },
    ["roomRefreshLoops", "roomSyncChannels"],
  );

  // When highlights are present, both loops and highlights appear in the dropdown.
  await bundle.roomRefreshLoops(fakeRoom, { force: true });
  bundle.roomSyncChannels(fakeRoom, state);
  const values = select.options.map((opt) => opt.value);
  assert.equal(values.includes("loops"), true);
  assert.equal(values.includes("highlights"), true);
  assert.equal(state.monitors[0].channel, "highlights");

  // If highlights are cleared, the option disappears and the monitor falls back to hourly
  // instead of sitting on a blank screen.
  payload = { ...payload, highlights: [] };
  await bundle.roomRefreshLoops(fakeRoom, { force: true });
  // Stub roomRender/roomSave inside a fresh load isn't needed if we test the state transition via
  // roomSyncChannels when roomRender is guarded; verify the dropdown & channel fallback directly.
  let rendered = false;
  const bundle2 = loadBundle(
    ["pages/watch/watch.js"],
    {
      Option: FakeOption,
      URLSearchParams,
      localStorage: { setItem() {} },
      fetch: async () => ({ ok: true, json: async () => payload }),
    },
    ["roomRefreshLoops", "roomSyncChannels"],
  );
  // Make fakeRoom support roomRender queries minimally:
  const noopEl = () => ({
    dataset: {},
    classList: { toggle() {} },
    querySelectorAll: () => [],
    querySelector: () => noopEl(),
    style: {},
    options: [{ value: "Chicago, IL" }],
    setAttribute() {},
    removeAttribute() {},
    addEventListener() {},
    removeEventListener() {},
    pause() {},
    load() {},
    append() {},
    replaceChildren() {},
  });
  const renderRoom = {
    isConnected: true,
    classList: { toggle() {} },
    querySelector: (sel) => {
      if (sel === ".wall") return { dataset: {} };
      return noopEl();
    },
    querySelectorAll: (sel) => {
      if (sel === ".master-tile") return [noopEl()];
      if (sel === ".monitor") {
        rendered = true;
        return [
          {
            ...noopEl(),
            querySelector: (s) => (s === "select[name=channel]" ? select : noopEl()),
          },
        ];
      }
      return [];
    },
  };
  await bundle2.roomRefreshLoops(renderRoom, { force: true });
  bundle2.roomSyncChannels(renderRoom, state);
  assert.equal(rendered, true);
  assert.equal(state.monitors[0].channel, "hourly");
  assert.equal(select.options.some((opt) => opt.value === "highlights"), false);
});
