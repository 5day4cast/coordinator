const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { createServer } = require("node:http");
const path = require("node:path");
const test = require("node:test");
const { chromium } = require(process.env.PLAYWRIGHT_CORE || "playwright");
const script = readFileSync(
  path.join(__dirname, "../../crates/coordinator/src/templates/fragments/entry_form/entry_form.js"),
  "utf8",
);

test("a city's satellite views download one at a time, as their tabs are picked", { timeout: 60000 }, async (t) => {
  const loops = [];
  const server = createServer((req, res) => {
    if (req.url.startsWith("/satellite/")) {
      loops.push(req.url);
      res.statusCode = 404;
      return res.end();
    }
    res.setHeader("Content-Type", "text/html; charset=utf-8");
    // The entry form's other scripts are left out; this one only needs the hourly forecast's setup.
    res.end(`<!doctype html><body>${panel()}<script>function setupHourlyForecasts() {}
${script}; setupEntryForm();</script>`);
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const browser = await chromium.launch();
  t.after(async () => {
    await browser.close();
    server.close();
  });
  const page = await browser.newPage();
  const errors = [];
  page.on("pageerror", (error) => errors.push(String(error)));
  await page.goto(`http://127.0.0.1:${server.address().port}/`);
  const shown = () =>
    page.evaluate(() => ({
      tab: document.querySelector('.satellite-views [aria-pressed="true"]').dataset.view,
      caption: document.querySelector(".satellite-foot [data-view]:not([hidden])").dataset.view,
      about: document.querySelector(".satellite-about [data-view]:not([hidden])").dataset.view,
    }));

  await page.waitForTimeout(300);
  assert.deepEqual(loops, [], "nothing loads with the form");

  await Promise.all([page.waitForRequest(/\/geocolor$/), page.click(".station-loop-toggle")]);
  assert.deepEqual(await shown(), { tab: "geocolor", caption: "geocolor", about: "geocolor" });

  await Promise.all([page.waitForRequest(/\/visible$/), page.click('.satellite-views [data-view="visible"]')]);
  assert.deepEqual(await shown(), { tab: "visible", caption: "visible", about: "visible" });
  assert.deepEqual([...new Set(loops)], ["/satellite/ne/geocolor", "/satellite/ne/visible"]);

  assert.equal(await page.isVisible(".satellite-about"), false);
  await page.click(".satellite-about-toggle");
  assert.equal(await page.isVisible(".satellite-about"), true);
  assert.equal(await page.getAttribute(".satellite-about-toggle", "aria-expanded"), "true");

  // Closing pauses the loop, and opening again keeps the view that was picked.
  await page.click(".station-loop-toggle");
  await page.click(".station-loop-toggle");
  assert.equal(await page.getAttribute("video", "src"), "/satellite/ne/visible");

  // Popped out beside a 500 px city, the panel takes the room to its right, up to the loops'
  // own size, and never less than its 336 px.
  await page.addStyleTag({
    content: ".station-picks { position: relative; width: 500px } .station-loop { position: absolute; left: calc(100% + 24px); width: 336px; margin: 0 }",
  });
  for (const [screen, width] of [[1920, 626], [900, 352], [700, 336]]) {
    await page.setViewportSize({ width: screen, height: 900 });
    await page.waitForFunction((w) => document.querySelector(".station-loop").getBoundingClientRect().width === w, width, { timeout: 2000 });
  }
  assert.deepEqual(errors, []);
});

// Two of the views as `entry_form/satellite.rs` renders them.
function panel() {
  const view = (name, i) => ({ name, hidden: i ? " hidden" : "", pressed: String(!i) });
  const views = ["geocolor", "visible"].map(view);
  return `<button type="button" class="station-loop-toggle" aria-expanded="false" aria-controls="loop-KPWM">Satellite</button>
<div class="station-picks">
<figure class="station-loop" id="loop-KPWM" hidden>
  <div class="satellite-views" role="group" aria-label="Satellite view">
    ${views.map((v) => `<button type="button" data-view="${v.name}" data-src="/satellite/ne/${v.name}" aria-pressed="${v.pressed}">${v.name}</button>`).join("")}
  </div>
  <video data-src="/satellite/ne/geocolor" muted loop playsinline preload="none"></video>
  <figcaption>
    <div class="satellite-foot">
      <p>${views.map((v) => `<span data-view="${v.name}"${v.hidden}>${v.name}</span>`).join("")}</p>
      <button type="button" class="satellite-about-toggle" aria-expanded="false" aria-controls="loop-KPWM-about">About</button>
    </div>
    <div class="satellite-about" id="loop-KPWM-about" hidden>
      ${views.map((v) => `<div data-view="${v.name}"${v.hidden}>${v.name}</div>`).join("")}
    </div>
  </figcaption>
</figure>
</div>`;
}
