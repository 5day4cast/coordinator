const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const { chromium } = require(process.env.PLAYWRIGHT_CORE || "playwright");
const source = file => readFileSync(path.join(__dirname, "../../crates/coordinator/src/templates", file), "utf8");

test("Streak shows a private choice at checkout, lets its owner edit it and carries play into Round 2", async t => {
  const browser = await chromium.launch(process.env.CHROMIUM_PATH ? { executablePath: process.env.CHROMIUM_PATH } : {});
  t.after(() => browser.close());
  const page = await browser.newPage({ viewport: { width: 360, height: 780 } });
  page.setDefaultTimeout(4500);
  const errors = [];
  page.on("pageerror", error => errors.push(error.message));
  const date = hours => new Date(Date.now() + hours * 3600000).toISOString();
  const lines = [
    { target: "KORD", metric: "temp_high", lower: -1.0300000000000047, upper: 0.9700000000000024 },
    { target: "KDEN", metric: "wind_speed", lower: -2, upper: 3 },
    { target: "KORD", metric: "temp_low", lower: -0.00000000001, upper: 2.5 },
    { target: "KORD", metric: "wind_speed", lower: 2.5, upper: 4.5 },
  ];
  const view = {
    event_id: "season", current_round: 1, standings: [], my_entry_ids: [], opening_picks: [],
    station_names: { KORD: "Chicago", KDEN: "Denver" }, streak: { total_rounds: 2, strikes_allowed: 1 },
    rounds: [1, 2].map(n => ({
      round_number: n, open_at: date(1 + (n - 1) * 168), start_observation_date: date(n * 168 - 23),
      status: "upcoming", lines, readings: [], picks: [],
    })),
  };
  const html = `<meta charset="utf-8"><body><style>${source("fragments/streak.css")}</style>
    <form id="entryForm"><section class="streak-play" data-streak-join="season" data-entry-limit="1">
    <h2></h2><p data-streak-intro>Pay once</p><div data-streak-content></div></section></form><p data-streak-summary></p><button id="submitEntry">Join</button>
    <script>${source("shared/authorized_client.js")}
    const session = {nostrClient:{getAuthHeader:async () => "test-signature"}};
    const isLoggedIn = () => Boolean(session.nostrClient);
    function showLogin() {}
    ${source("fragments/streak.js")}
    setupStreak();</script>`;
  const saves = [];
  let refused = false;
  await page.route("https://test.invalid/**", async route => {
    const req = route.request();
    if (req.resourceType() === "document") return route.fulfill({ contentType: "text/html", body: html });
    assert.equal(req.headers().authorization, "test-signature");
    if (req.method() === "GET") {
      assert.ok(req.url().endsWith("/season/streak/me"));
      return route.fulfill({ json: view });
    }
    const n = view.current_round;
    assert.ok(req.url().endsWith("/season/streak/rounds/" + n + "/pick"));
    if (refused) return route.fulfill({ status: 409 });
    const pick = req.postDataJSON();
    saves.push(pick);
    const saved = { round_number: n, ...pick };
    if (view.rounds[n - 1].status === "upcoming") view.opening_picks = [saved];
    else view.rounds[n - 1].picks = [saved];
    await route.fulfill({ json: saved });
  });
  await page.goto("https://test.invalid/");
  await page.getByRole("radio", {name: /Not Under/}).check();
  const cards = page.locator(".streak-options");
  assert.match(await cards.innerText(), /no more than 1\.03°F below forecast/);
  assert.match(await cards.innerText(), /no more than 0\.97°F above forecast/);
  assert.match(await page.locator("[data-streak-summary]").innerText(), /1\.03°F/);
  assert.deepEqual(await page.evaluate(() => entryForm.streakChoice.line), lines[0]);
  await page.getByRole("combobox").selectOption({ index: 2 });
  assert.match(await cards.innerText(), /at or above forecast/);
  await page.getByRole("combobox").selectOption({ index: 3 });
  assert.match(await cards.innerText(), /at least 2\.5 kt above forecast/);
  assert.match(await cards.innerText(), /no more than 4\.5 kt above forecast/);
  await page.getByRole("combobox").selectOption({ index: 1 });
  assert.equal(await page.evaluate(() => entryForm.streakChoice), null);
  await page.getByRole("radio", {name: /Not Over/}).check();
  const pick = await page.evaluate(() => entryForm.streakChoice.pick);
  assert.deepEqual(pick, {target: "KDEN", metric: "wind_speed", prediction: "not_over"});
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  await page.evaluate(() => entryForm.showStreakReceipt(entryForm.streakChoice, true));
  await page.getByText("Your Round 1 pick is in").waitFor();
  assert.equal(await page.locator("[data-streak-intro]").isVisible(), false);
  await page.getByRole("button", {name: /Round 2 deadline/}).waitFor();
  view.my_entry_ids = ["mine"];
  view.opening_picks = [{...pick, entry_id: "mine"}];
  await page.reload();
  await page.getByText(/Already entered/).waitFor();
  assert.equal(await page.locator("#submitEntry").isVisible(), false);
  assert.equal(await page.locator("[data-streak-intro]").isVisible(), false);
  view.my_entry_ids = [];
  await page.evaluate(() => {
    document.body.innerHTML = '<section class="streak-play" data-streak-season="season" data-entry-limit="1" data-streak-signup="/competitions/season/entry-form"><div data-streak-content></div></section>';
    document.dispatchEvent(new Event("htmx:after:swap"));
  });
  const signup = page.getByRole("link", {name: "Join Streak"});
  assert.equal(await signup.getAttribute("href"), "/competitions/season/entry-form");
  view.my_entry_ids = ["mine"];
  const opening = view.opening_picks;
  view.opening_picks = [];
  await page.getByText("Refresh season").click();
  await page.getByText("Choose a side to save your pick.").waitFor();
  assert.equal(await page.getByText("Save Round 1 pick").isDisabled(), true);
  assert.match(await cards.innerText(), /1\.03°F below forecast/);
  assert.equal(await signup.count(), 0);
  view.opening_picks = opening;
  await page.getByText("Refresh season").click();
  await page.getByText(/Saved · KDEN/).waitFor();
  assert.equal(await signup.count(), 0);
  assert.equal(await page.getByText("Update pick").isDisabled(), true);
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  await page.setViewportSize({ width: 1280, height: 800 });
  const [left, right] = await cards.locator("label").evaluateAll(nodes => nodes.map(n => n.offsetTop));
  assert.equal(left, right);
  await page.getByRole("radio", {name: /Not Under/}).check();
  await page.getByText("Unsaved changes").waitFor();
  refused = true;
  await page.getByText("Update pick").click();
  await page.getByText(/Couldn’t confirm/).waitFor();
  assert.match(await page.locator(".streak-saved").textContent(), /Not Over/);
  refused = false;
  await page.getByText("Update pick").click();
  await page.getByText(/Saved · KDEN.*Not Under/).waitFor();
  assert.equal(saves[0].entry_id, "mine");
  view.standings = [{entry_id:"mine", alive:true, strikes:0, best_streak:1}];
  view.rounds[0].picks = view.opening_picks;
  view.rounds[0].status = "locked";
  await page.getByText("Refresh season").click();
  await page.getByText(/Picks locked/).waitFor();
  assert.equal(await page.getByRole("radio").count(), 0);
  view.rounds[0].status = "settled";
  Object.assign(view.rounds[0].picks[0], { outcome: "win", margin_tenths: 30 });
  view.rounds[0].readings = [{ ...pick, baseline: 10.029999999999999, observed: 11.000000000000002 }];
  view.rounds[1].status = "open";
  view.current_round = 2;
  await page.getByText("Refresh season").click();
  await page.getByText(/Forecast 10\.03 kt · Observed 11 kt · Margin \+3\.0/).waitFor();
  await page.getByRole("radio", {name: /Not Over/}).check();
  await page.getByText("Save Round 2 pick").click();
  await page.getByText(/Saved · KORD/).waitFor();
  assert.equal(saves.length, 2);
  assert.match(await page.locator(".streak-saved").innerText(), /0\.97°F above forecast/);
  assert.doesNotMatch(await page.locator("body").innerText(), /\d+\.\d{3,}/);
  await page.evaluate(() => {
    session.nostrClient = null;
    document.body.dispatchEvent(new Event("fw:logout"));
  });
  assert.doesNotMatch(await page.locator("body").innerText(), /KORD|KDEN/);
  assert.deepEqual(errors, []);
});
