const assert = require("node:assert/strict");
const test = require("node:test");
const { loadBundle } = require("./bundle.cjs");

function fakeNode(tag = "div") {
  const listeners = new Map();
  const node = {
    tagName: tag.toUpperCase(),
    dataset: {},
    hidden: false,
    checked: false,
    open: false,
    value: "",
    textContent: "",
    className: "",
    children: [],
    addEventListener(type, fn) {
      listeners.set(type, [...(listeners.get(type) ?? []), fn]);
    },
    dispatch(type, event = {}) {
      for (const fn of listeners.get(type) ?? []) fn({ target: node, ...event });
    },
    replaceChildren(...items) {
      node.children = items;
    },
    querySelectorAll(selector) {
      if (selector === "video") return node.children.filter((c) => c.tagName === "VIDEO");
      return [];
    },
    removeAttribute(name) {
      delete node[name];
    },
    pause() {
      node.paused = true;
    },
    load() {
      node.loaded = true;
    },
    play() {
      node.played = true;
      return Promise.resolve();
    },
  };
  return node;
}

test("admin watch videos script filters rows, toggles visible/default boxes, and lazy-loads previews", () => {
  const countNode = fakeNode("strong");
  const filterInput = fakeNode("input");
  const selectVisibleBtn = fakeNode("button");
  const selectDefaultsBtn = fakeNode("button");
  const clearVisibleBtn = fakeNode("button");

  const makeRow = ({ search, checked, isDefault, src }) => {
    const box = fakeNode("input");
    box.checked = checked;
    box.dataset.default = isDefault ? "true" : "false";
    box.matches = (sel) => sel === 'input[type="checkbox"][name="items"]';

    const slot = fakeNode("div");
    const details = fakeNode("details");
    details.dataset.videoSrc = src;
    details.querySelector = (sel) => (sel === ".video-preview-slot" ? slot : null);

    const row = fakeNode("tr");
    row.dataset.search = search;
    row.querySelector = (sel) => (sel === 'input[type="checkbox"][name="items"]' ? box : null);
    return { row, box, details, slot };
  };

  const r1 = makeRow({
    search: "continental us geocolor goes-19",
    checked: true,
    isDefault: true,
    src: "https://satellite.5day4cast.com/v/conus-geocolor/a.mp4",
  });
  const r2 = makeRow({
    search: "alaska vapor goes-18",
    checked: false,
    isDefault: false,
    src: "https://satellite.5day4cast.com/v/ak-vapor/b.mp4",
  });
  const rows = [r1, r2];

  const form = fakeNode("form");
  form.querySelector = (sel) =>
    ({
      "[data-video-filter]": filterInput,
      "[data-select-visible]": selectVisibleBtn,
      "[data-select-defaults]": selectDefaultsBtn,
      "[data-clear-visible]": clearVisibleBtn,
    })[sel] ?? null;
  form.querySelectorAll = (sel) => {
    if (sel === "tr[data-video-row]") return rows.map((r) => r.row);
    if (sel === 'input[type="checkbox"][name="items"]:checked')
      return rows.map((r) => r.box).filter((b) => b.checked);
    if (sel === 'input[type="checkbox"][name="items"]') return rows.map((r) => r.box);
    if (sel === "[data-selected-count]") return [countNode];
    if (sel === "details.video-preview") return rows.map((r) => r.details);
    return [];
  };

  const document = {
    addEventListener() {},
    createElement: (tag) => fakeNode(tag),
    querySelectorAll: (sel) => (sel === "form[data-video-curation]" ? [form] : []),
  };

  const { wireWatchVideoForms } = loadBundle(
    ["admin/watch_videos.js"],
    { document },
    ["wireWatchVideoForms"],
  );
  wireWatchVideoForms(document);

  // Pressing Enter in the filter box does not submit the curation form.
  let prevented = false;
  filterInput.dispatch("keydown", {
    key: "Enter",
    preventDefault() {
      prevented = true;
    },
  });
  assert.equal(prevented, true);

  // Filter hides non-matching rows and "Select visible" only checks visible rows.
  filterInput.value = "alaska";
  filterInput.dispatch("input");
  assert.equal(r1.row.hidden, true);
  assert.equal(r2.row.hidden, false);

  selectVisibleBtn.dispatch("click");
  assert.equal(r1.box.checked, true);
  assert.equal(r2.box.checked, true);
  assert.equal(countNode.textContent, "2");

  // "Select defaults" restores data-default checkboxes even when filtered.
  selectDefaultsBtn.dispatch("click");
  assert.equal(r1.box.checked, true);
  assert.equal(r2.box.checked, false);
  assert.equal(countNode.textContent, "1");

  // Clear filter and clear visible.
  filterInput.value = "";
  filterInput.dispatch("input");
  assert.equal(r1.row.hidden, false);
  clearVisibleBtn.dispatch("click");
  assert.equal(r1.box.checked, false);
  assert.equal(r2.box.checked, false);
  assert.equal(countNode.textContent, "0");

  // Preview video mounts lazily on toggle open and unloads on toggle close.
  assert.equal(r1.slot.children.length, 0);
  r1.details.open = true;
  r1.details.dispatch("toggle");
  assert.equal(r1.slot.children.length, 1);
  const video = r1.slot.children[0];
  assert.equal(video.tagName, "VIDEO");
  assert.equal(video.src, "https://satellite.5day4cast.com/v/conus-geocolor/a.mp4");
  assert.equal(video.played, true);

  r1.details.open = false;
  r1.details.dispatch("toggle");
  assert.equal(video.paused, true);
  assert.equal(video.loaded, true);
  assert.equal(video.src, undefined);
  assert.equal(r1.slot.children.length, 0);
});
