const assert = require("node:assert/strict");
const test = require("node:test");
const { loadBundle } = require("./bundle.cjs");

// The emoji picker holds these two; any other `:code:` is not an emoji.
const PICKED = ["ef1991-sunny", "rcrf-hot"];

test("a message shows each picked :id: as its picture and keeps the rest as text", () => {
  const document = {
    querySelector(selector) {
      const id = /data-emoji="([^"]+)"/.exec(selector)[1];
      return PICKED.includes(id) ? { cloneNode: () => ({ emoji: id }) } : null;
    },
  };
  const { watchSaid } = loadBundle(["pages/watch/watch.js"], { document }, ["watchSaid"]);
  // Copied into this realm's array, which strict equality compares by prototype.
  const said = (text) => [...watchSaid(text)].filter((part) => part !== "");

  assert.deepEqual(said("Hot one :rcrf-hot: today"), ["Hot one ", { emoji: "rcrf-hot" }, " today"]);
  assert.deepEqual(said(":ef1991-sunny::rcrf-hot:"), [{ emoji: "ef1991-sunny" }, { emoji: "rcrf-hot" }]);
  // A colon before the code, from a time or a code that is not an emoji, does not hide it.
  assert.deepEqual(said("at 10:30:ef1991-sunny:"), ["at 10:30", { emoji: "ef1991-sunny" }]);
  assert.deepEqual(said(":nope:ef1991-sunny:"), [":nope", { emoji: "ef1991-sunny" }]);
  // One colon closes one code, so the next is text.
  assert.deepEqual(said(":ef1991-sunny:rcrf-hot:"), [{ emoji: "ef1991-sunny" }, "rcrf-hot:"]);
  assert.deepEqual(said("<b>:Sunny:</b>"), ["<b>:Sunny:</b>"]);
});
