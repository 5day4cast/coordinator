const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const { chromium } = require(process.env.PLAYWRIGHT_CORE || "playwright");
const source = (file) =>
  readFileSync(path.join(__dirname, "../../crates/coordinator-templates/src/fragments/entry_form", file), "utf8");

test("a past day shows its numbers under the pointer and by the arrow keys", { timeout: 60000 }, async (t) => {
  const browser = await chromium.launch();
  t.after(() => browser.close());
  const page = await browser.newPage();
  const errors = [];
  page.on("pageerror", (error) => errors.push(String(error)));
  await page.setContent(`<!doctype html><style>${source("entry_form.css")}</style><body>${panel()}`);
  await page.addScriptTag({ content: `function setupHourlyForecasts() {}\n${source("entry_form.js")}; setupEntryForm();` });
  const shown = () =>
    page.evaluate(() => {
      const days = document.querySelector(".history-days");
      const text = document.querySelector(".history-day").textContent;
      const marked = [...days.querySelectorAll(".is-shown")].map((day) => day.dataset.day);
      return { text, marked, now: days.ariaValueNow, spoken: days.ariaValueText };
    });
  const day = (text, now) => ({ text, marked: [text], now, spoken: text });

  // The bottom of the column: the whole day is the target, not only the side that hit.
  const first = await page.locator('[data-day="one"]').boundingBox();
  await page.mouse.move(first.x + first.width / 2, first.y + first.height - 2);
  assert.deepEqual(await shown(), day("one", "1"));

  await page.focus(".history-days");
  await page.keyboard.press("ArrowLeft");
  assert.deepEqual(await shown(), day("one", "1"), "there is no day before the first");
  await page.keyboard.press("ArrowRight");
  assert.deepEqual(await shown(), day("three", "3"), "a day without a result is stepped over");
  assert.deepEqual(errors, []);
});

// Three days, the second without a result, as `entry_form/history.rs` renders them.
function panel() {
  return `<div class="history"><div class="history-pick">
    <p class="history-label"><b>High</b> <span class="history-day">three</span></p>
    <div class="history-lanes">
      <div class="history-sides"><span>Over <b>50%</b></span><span>In range <b>0%</b></span><span>Under <b>50%</b></span></div>
      <div class="history-days" tabindex="0" role="slider" aria-valuemin="1" aria-valuemax="3" aria-valuenow="3" aria-valuetext="three">
        <span data-day="one"><i class="is-hit"></i><i></i><i></i></span><span></span><span class="is-shown" data-day="three"><i></i><i></i><i class="is-hit"></i></span>
      </div>
    </div>
  </div></div>`;
}
