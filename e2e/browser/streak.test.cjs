const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const { chromium } = require(process.env.PLAYWRIGHT_CORE || "playwright");
const source = file => readFileSync(path.join(__dirname, "../../crates/coordinator-templates/src", file), "utf8");

test("Streak picks from the round's forecast cards at checkout and each week after", async t => {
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
  ];
  const view = {
    event_id: "season", current_round: 1, standings: [], my_entry_ids: [], opening_picks: [],
    station_names: { KORD: "Chicago", KDEN: "Denver" }, streak: { total_rounds: 2, strikes_allowed: 1 },
    rounds: [1, 2].map(n => ({
      round_number: n, open_at: date(1 + (n - 1) * 168), start_observation_date: date(n * 168 - 23),
      status: "upcoming", lines, readings: [], picks: [],
    })),
  };
  const html = `<meta charset="utf-8"><body><style>*, ::before, ::after { box-sizing: border-box }${source("fragments/streak.css")}${source("fragments/entry_form/entry_form.css")}</style>
    <form id="entryForm"><section class="streak-play" data-streak-join="season" data-entry-limit="1" data-weekly="Survivor Pool">
    <h2></h2><p data-streak-intro>Pay once</p><div data-streak-content></div></section>${cards(1)}</form>
    <p data-streak-summary></p><button id="submitEntry">Join</button><p id="errorMessage"></p>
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
  const summary = page.locator("[data-streak-summary]");
  const radio = name => page.getByRole("radio", { name });

  // Checkout: one side of one forecast, worded by the card, checked against the oracle's line.
  await page.goto("https://test.invalid/");
  await page.getByText("Up to 2 weekly rounds. A wrong pick or no pick puts you out.").waitFor();
  await radio(/Chicago High · Warmer/).check({ force: true });
  assert.equal(await summary.locator(".streak-summary-city").textContent(), "Chicago");
  assert.equal(await summary.locator(".streak-summary-what").textContent(), "High · Warmer");
  assert.equal(await summary.locator(".streak-summary-needs").textContent(), "Wins at 69.0°F or more");
  assert.equal(await summary.locator(".streak-summary-needs b").textContent(), "69.0°F");
  assert.deepEqual(await page.evaluate(() => entryForm.streakChoice.line), lines[0]);
  await radio(/Denver Peak wind · Calmer/).check({ force: true });
  assert.equal(await radio(/Chicago High · Warmer/).isChecked(), false, "one pick for the round");
  const pick = await page.evaluate(() => entryForm.streakChoice.pick);
  assert.deepEqual(pick, { target: "KDEN", metric: "wind_speed", prediction: "not_over" });
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  await page.evaluate(() => entryForm.showStreakReceipt(entryForm.streakChoice, true));
  await page.getByText("Your Round 1 pick is in").waitFor();
  assert.equal(await summary.textContent(), "Round 1 savedDenverPeak wind · CalmerWins at 13.0 kt or less");
  assert.equal(await page.locator("[data-streak-intro]").isVisible(), false);
  assert.equal(await page.locator("#entryForecasts").isVisible(), false);
  await page.getByRole("button", { name: /Round 2 deadline/ }).waitFor();

  view.my_entry_ids = ["mine"];
  view.opening_picks = [{ ...pick, entry_id: "mine" }];
  await page.reload();
  await page.getByText(/Already entered/).waitFor();
  assert.equal(await page.locator("#submitEntry").isVisible(), false);
  assert.equal(await page.locator("#entryForecasts").isVisible(), false);

  // The season page: the same cards beside the player's own season.
  view.my_entry_ids = [];
  await page.evaluate(cards => {
    document.body.innerHTML = '<div class="streak-season">' + cards + '<section class="streak-play" data-streak-season="season" data-entry-limit="1" data-weekly="Survivor Pool" data-streak-signup="/competitions/season/entry-form"><div data-streak-content></div></section></div>';
    document.dispatchEvent(new Event("htmx:after:swap"));
  }, cards(1));
  const signup = page.getByRole("link", { name: "Join Survivor Pool" });
  assert.equal(await signup.getAttribute("href"), "/competitions/season/entry-form");
  assert.equal(await radio(/Chicago High · Warmer/).isDisabled(), true, "nothing to pick for");
  view.my_entry_ids = ["mine"];
  const opening = view.opening_picks;
  view.opening_picks = [];
  await page.getByText("Refresh season").click();
  await page.getByText("Pick a forecast and a side above.").waitFor();
  assert.equal(await page.getByText("Save Round 1 pick").isDisabled(), true);
  assert.equal(await page.getByText("Pick for this entry").isVisible(), false);
  assert.equal(await signup.count(), 0);
  view.opening_picks = opening;
  await page.getByText("Refresh season").click();
  await page.getByText(/Your pick · Denver Peak wind · Calmer · wins at 13\.0 kt or less/).waitFor();
  assert.equal(await radio(/Denver Peak wind · Calmer/).isChecked(), true);
  assert.equal(await page.getByText("Update pick").isDisabled(), true);
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  await radio(/Chicago High · Warmer/).check({ force: true });
  await page.getByText(/Not saved yet · Chicago High · Warmer/).waitFor();
  refused = true;
  await page.getByText("Update pick").click();
  await page.getByText(/Couldn’t confirm/).waitFor();
  assert.equal(await radio(/Chicago High · Warmer/).isDisabled(), false);
  assert.match(await page.locator(".streak-saved").textContent(), /Calmer/);
  refused = false;
  await page.getByText("Update pick").click();
  await page.getByText(/Your pick · Chicago High · Warmer/).waitFor();
  assert.deepEqual(saves[0], { entry_id: "mine", target: "KORD", metric: "temp_high", prediction: "not_under" });

  view.standings = [{ entry_id: "mine", alive: true, strikes: 0, best_streak: 1 }];
  view.rounds[0].picks = view.opening_picks;
  view.rounds[0].status = "locked";
  await page.getByText("Refresh season").click();
  await page.getByText(/Picks are locked. Waiting for the result./).waitFor();
  assert.equal(await radio(/Chicago High · Warmer/).isChecked(), true);
  assert.equal(await radio(/Chicago High · Warmer/).isDisabled(), true);

  // Round 2 opens: Round 1's cards wait for the page to load Round 2's.
  view.rounds[0].status = "settled";
  Object.assign(view.rounds[0].picks[0], { outcome: "win", margin_tenths: 30 });
  view.rounds[0].readings = [{ target: "KORD", metric: "temp_high", baseline: 70.029999999999999, observed: 71.000000000000002 }];
  view.rounds[1].status = "open";
  view.current_round = 2;
  await page.getByText("Refresh season").click();
  await page.getByText(/Final forecast 70\.03°F · Observed 71°F · Margin \+3\.0/).waitFor();
  await page.getByText(/forecasts just changed/).waitFor();
  assert.equal(await radio(/Denver Peak wind · Calmer/).isDisabled(), true);
  await page.evaluate(cards => {
    document.getElementById("entryForecasts").outerHTML = cards;
    document.dispatchEvent(new Event("htmx:after:swap"));
  }, cards(2));
  assert.equal(await page.getByText(/forecasts just changed/).isVisible(), false);
  await radio(/Denver Peak wind · Calmer/).check({ force: true });
  await page.getByText("Save Round 2 pick").click();
  await page.getByText(/Your pick · Denver Peak wind · Calmer/).waitFor();
  assert.equal(saves.length, 2);
  assert.doesNotMatch(await page.locator("body").innerText(), /\d+\.\d{3,}/);
  await page.evaluate(() => {
    session.nostrClient = null;
    document.body.dispatchEvent(new Event("fw:logout"));
  });
  await page.getByText("Log in to pick and see your results.").waitFor();
  assert.doesNotMatch(await page.locator("[data-streak-content]").innerText(), /Your pick|Round 1/);
  assert.equal(await radio(/Denver Peak wind · Calmer/).isChecked(), false);
  assert.deepEqual(errors, []);
});

// A round's cards as `forecast_choices` renders them for Streak, with today's forecasts of 70°F
// and 10 kt against `lines`.
function cards(round) {
  const side = (target, metric, prediction, word, label) =>
    `<label class="pick-option"><input type="radio" name="streak-pick" value="${prediction}" data-target="${target}" data-metric="${metric}" data-label="${label}" data-city="${label.split(" ")[0]}" data-needs="${label.split("wins at ")[1]}" aria-label="${label}"><span class="pick-choice">${word}</span></label>`;
  const card = (city, metric, label, cool, warm) =>
    `<fieldset class="station-picks"><legend class="station-head"><span class="station-city">${city}</span></legend>
      <div class="station-rows"><div class="pick-row"><div class="pick-metric"><span class="pick-label">${label}</span></div>
      <div class="pick-line is-streak" data-metric="${metric}"><div class="pick-options">${cool}${warm}</div></div></div></div></fieldset>`;
  return `<div id="entryForecasts" data-streak-round="${round}">
    ${card("Chicago", "temp_high", "High",
      side("KORD", "temp_high", "not_over", "Cooler", "Chicago High · Cooler · wins at 71.0°F or less"),
      side("KORD", "temp_high", "not_under", "Warmer", "Chicago High · Warmer · wins at 69.0°F or more"))}
    ${card("Denver", "wind_speed", "Peak wind",
      side("KDEN", "wind_speed", "not_over", "Calmer", "Denver Peak wind · Calmer · wins at 13.0 kt or less"),
      side("KDEN", "wind_speed", "not_under", "Windier", "Denver Peak wind · Windier · wins at 8.0 kt or more"))}
  </div>`;
}
