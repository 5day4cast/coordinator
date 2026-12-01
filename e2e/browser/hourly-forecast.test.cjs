const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { createServer } = require("node:http");
const path = require("node:path");
const test = require("node:test");
const { chromium } = require(process.env.PLAYWRIGHT_CORE || "playwright");
const script = readFileSync(
  path.join(
    __dirname,
    "../../crates/coordinator/src/templates/fragments/hourly_forecast/hourly_forecast.js",
  ),
  "utf8",
);

const START = Date.UTC(2026, 11, 1, 12) / 1000;
const HOURS = 5;
const [COLS, ROWS] = [4, 2];
const temps = [32, 40, 46, 41, 30];
const winds = [3, 5, 8, 11, 6];

test("the hourly forecast rests on each category's hour and plays through the others", { timeout: 60000 }, async (t) => {
  const server = createServer((req, res) => {
    if (req.url === "/map.svg") {
      res.setHeader("Content-Type", "image/svg+xml");
      // The left half of the map is land.
      return res.end('<svg><path id="A" d="M0,0H64V96H0Z" transform="translate(0 0)"/></svg>');
    }
    // The site's own policy for what the panel uses.
    res.setHeader("Content-Security-Policy", "default-src 'none'; script-src 'unsafe-inline'; connect-src 'self'; img-src 'self'");
    res.setHeader("Content-Type", "text/html; charset=utf-8");
    res.end(`<!doctype html><body>${panel()}<script>${script}; setupHourlyForecasts();</script>`);
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const browser = await chromium.launch();
  t.after(async () => {
    await browser.close();
    server.close();
  });
  const open = async (reducedMotion = "reduce") => {
    const page = await browser.newPage({ reducedMotion, timezoneId: "UTC", locale: "en-US" });
    page.errors = [];
    page.on("pageerror", (error) => page.errors.push(String(error)));
    await page.goto(`http://127.0.0.1:${server.address().port}/`);
    await page.waitForSelector(".hourly[data-ready]");
    return page;
  };
  const state = (page) =>
    page.evaluate(() => ({
      // Chrome versions differ on the comma.
      time: document.querySelector(".hourly-time").textContent.replace(",", ""),
      city: document.querySelector(".station-pin-caption").textContent,
      chart: document.querySelector(".hourly-chart:not([hidden])").dataset.metric,
      tab: document.querySelector('.hourly-tabs [aria-pressed="true"]').dataset.metric,
      slider: Number(document.querySelector(".hourly-bar input").value),
    }));

  await t.test("each tab opens on the hour its picks turn on", async () => {
    const page = await open();
    for (const [metric, hour, time, city] of [
      ["temp_high", 2, "Tue 2 PM", "46°"],
      ["temp_low", 4, "Tue 4 PM", "30°"],
      ["wind_speed", 3, "Tue 3 PM", "11 kt"],
    ]) {
      await page.click(`.hourly-tabs [data-metric="${metric}"]`);
      assert.deepEqual(await state(page), { time, city, chart: metric, tab: metric, slider: hour });
    }
    assert.deepEqual(page.errors, []);
    await page.close();
  });

  await t.test("the land is painted, and the sea is not", async () => {
    const page = await open();
    const alpha = (x, y) =>
      page.evaluate(([px, py]) => document.querySelector("canvas").getContext("2d").getImageData(px, py, 1, 1).data[3], [x, y]);
    await page.waitForFunction(() => document.querySelector("canvas").getContext("2d").getImageData(100, 200, 1, 1).data[3] === 255);
    assert.equal(await alpha(600, 200), 0);
    await page.close();
  });

  await t.test("a reader who asks for less motion gets a still map", async () => {
    const page = await open();
    const before = await state(page);
    await page.waitForTimeout(2500);
    assert.deepEqual(await state(page), before);
    await page.click(".hourly-play");
    await page.waitForFunction((was) => document.querySelector(".hourly-time").textContent.replace(",", "") !== was, before.time);
    await page.close();
  });

  await t.test("it plays by itself otherwise, and stops where a reader puts it", async () => {
    const page = await open("no-preference");
    await page.waitForFunction(() => !/Tue,? 2 PM/.test(document.querySelector(".hourly-time").textContent));
    const chart = await page.locator(".hourly-chart:not([hidden]) svg").boundingBox();
    await page.mouse.click(chart.x + chart.width * 0.02, chart.y + 20);
    assert.equal((await state(page)).time, "Tue 12 PM");
    await page.waitForTimeout(1000);
    assert.equal((await state(page)).time, "Tue 12 PM");
    await page.focus(".hourly-bar input");
    await page.keyboard.press("ArrowRight");
    assert.equal((await state(page)).time, "Tue 1 PM");
    await page.close();
  });
});

function panel() {
  const times = Array.from({ length: HOURS }, (_, i) => START + i * 3600);
  // One cell has no forecast, as outside the country.
  const grid = (values, offset) =>
    Buffer.from(values.flatMap((value) => Array.from({ length: COLS * ROWS }, (_, i) => (i === 0 ? 255 : value + offset)))).toString("base64");
  const chart = (metric, kind, peak, hidden) => `<div class="hourly-chart" data-metric="${metric}" data-kind="${kind}"
    data-peak="${peak}" ${hidden ? "hidden" : ""}><svg viewBox="0 0 100 40" width="400" height="160"
    data-x="${times.map((_, i) => i * 25)}" data-y="${times.map(() => 20)}"><rect width="100" height="40"></rect>
    <text data-time="${START}"></text><g class="hourly-now"><line></line><circle></circle></g></svg></div>`;
  return `<div class="hourly"><div class="hourly-tabs">${["temp_high", "temp_low", "wind_speed"].map((m) => `<button data-metric="${m}">${m}</button>`).join("")}</div>
    <div class="hourly-map" data-cols="${COLS}" data-rows="${ROWS}" data-view="0,0,128,96" data-times="${times}"
      data-temp="${grid(temps, 60)}" data-wind="${grid(winds, 0)}"><canvas width="672" height="504"></canvas>
      <svg width="10" height="10"><use class="fm-land" href="/map.svg#Layer_1"></use>
      <text class="station-pin-caption" data-temp="${temps}" data-wind="${winds}"></text></svg><span class="hourly-time"></span></div>
    <div class="hourly-bar"><button class="hourly-play"></button><input type="range" min="0" max="${HOURS - 1}"></div>
    <div class="hourly-scale"></div>
    ${chart("temp_high", "temp", 2, false)}${chart("temp_low", "temp", 4, true)}${chart("wind_speed", "wind", 3, true)}</div>`;
}
