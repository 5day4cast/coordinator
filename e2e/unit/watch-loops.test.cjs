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
