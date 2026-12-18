import { test, expect, Browser, Page } from "@playwright/test";

// The Watch party. v2.28.0 shipped this page with /watch missing from the
// signed pages in shared/htmx_auth.js, so htmx sent a player's request
// unsigned, the server answered 401, and HTMX_CONFIG's noSwap for 4xx swapped
// nothing: the page stayed blank and players read it as their log-in not
// having taken. Every unit test and both agent reviews passed. Only a browser
// signed in and opening the tab catches that, which is what this does.

function uniqueUsername(): string {
  return `watch${Date.now()}${Math.random().toString(36).slice(2, 6)}`;
}

async function registerWithUsername(
  page: Page,
  username: string,
  password: string,
): Promise<void> {
  // The wallet loads on demand (normally when a log-in dialog opens).
  await page.evaluate(() => window.initWasm());

  await page.locator("#registerNavClick").click();
  await expect(page.locator("#registerModal")).toHaveClass(/is-active/);
  await page.locator(".tabs li[data-target='registerUsername']").click();

  await page.locator("#registerUsernameInput").fill(username);
  await page.locator("#registerPassword").fill(password);
  await page.locator("#registerPasswordConfirm").fill(password);
  await page.locator("#registerLightningAddress").fill(`${username}@mock-wallet.dev`);
  await page.locator("#usernameRegisterStep1Button").click();

  await expect(page.locator("#usernameNsecDisplay")).toHaveValue(/^nsec1/, {
    timeout: 15000,
  });
  await page.locator("#copyUsernameNsec").click();
  await page.locator("#usernameNsecSavedCheckbox").check();
  await page.locator("#usernameRegisterStep2Button").click();

  await expect(page.locator("#logoutContainer")).toBeVisible({ timeout: 10000 });
}

// What each monitor's plate says: its city, then its channel.
function plate(page: Page, monitor: number) {
  const figure = page.locator("#watchRoom .monitor").nth(monitor);
  return { city: figure.locator(".plate-city"), channel: figure.locator(".plate-channel") };
}

// Opens a monitor's tuner from its own button and presses a channel.
async function tune(page: Page, monitor: number, channel: string): Promise<void> {
  await page.locator("#watchRoom .monitor").nth(monitor).locator(".plate .tune").click();
  await page.locator(`#tuner [data-channel=${channel}]`).click();
  await expect(page.locator("#tuner")).toBeHidden();
}

const hours = (count: number) => new Date(Date.now() + count * 3_600_000).toISOString();

// `station` speaks for the weather now in each of its cities, which otherwise have none.
type Contest = {
  id: string;
  label: string;
  mine: string[];
  cities: string[];
  picked?: number;
  station?: string;
};

// Opens the Watch party with `contests` in place of the seeded one, which has not started and has
// no entries. `boards` and `progress` answer for their leaderboards and entries, by id.
async function openWith(
  page: Page,
  contests: (Contest & { start?: string; end?: string })[],
  boards: Record<string, unknown> = {},
  progress: Record<string, unknown> = {},
): Promise<string[]> {
  const offered = contests.map(({ station, ...contest }) => ({
    queue: null,
    weekly: false,
    start: hours(-1),
    end: hours(23),
    entries: 3,
    picked: 0,
    ...contest,
    cities: contest.cities.map((name) => ({ name, lat: 40, lon: -90, region: "ne", station })),
  }));
  const asked: string[] = [];
  const answer = (pattern: RegExp, known: Record<string, unknown>) =>
    page.route(pattern, (route) => {
      const id = route.request().url().split("/").at(-2)!;
      asked.push(id);
      return route.fulfill({ json: known[id] ?? { rows: [], cities: [], picks: [] } });
    });
  await answer(/\/competitions\/[^/]+\/board$/, boards);
  await answer(/\/entries\/[^/]+\/progress$/, progress);
  await page.route("**/watch/contests", (route) => route.fulfill({ json: offered }));
  await page.route("**/watch", async (route) => {
    const response = await route.fetch();
    const data = JSON.stringify(offered).replaceAll("&", "&amp;").replaceAll('"', "&quot;");
    const body = (await response.text()).replace(/data-contests="[^"]*"/, `data-contests="${data}"`);
    await route.fulfill({ response, body });
  });
  await page.goto("/watch");
  return asked;
}

test("a signed-in player opening Watch gets the page, not a blank one", async ({
  page,
}) => {
  const refused: string[] = [];
  page.on("response", (response) => {
    const url = new URL(response.url());
    if (url.pathname === "/watch" && response.status() === 401) {
      refused.push(`${response.status()} ${url.pathname}`);
    }
  });

  await page.goto("/");
  const username = uniqueUsername();
  await registerWithUsername(page, username, "testPassword123!");

  await page.locator("#watchPartyNavClick").click();

  // The page itself, not the log-in prompt the signed-out answer renders.
  await expect(page.locator("#watch")).toBeVisible({ timeout: 10000 });
  await page.getByRole("button", { name: "Chat", exact: true }).click();
  await expect(page.locator("#watchMessages")).toBeVisible();
  await expect(page.locator("#watchForm")).toBeVisible();
  await expect(page.locator(".sign-in-required")).toHaveCount(0);

  // The exact failure of v2.28.0: an unsigned request htmx refuses to swap.
  expect(refused, "GET /watch answered 401, so htmx swapped nothing").toEqual([]);

  // The room reaches the script, which is what the relay subscription filters on.
  await expect(page.locator("#watch")).toHaveAttribute("data-room", "lobby");
});

test("the Watch page's monitors tune, multiply and keep the player's setup", async ({ page }) => {
  await page.goto("/");
  await registerWithUsername(page, uniqueUsername(), "testPassword123!");
  await page.locator("#watchPartyNavClick").click();

  const monitors = page.locator("#watchRoom .monitor");
  const first = monitors.first();
  // Four kinds of channel to start. The first is this site's own WeatherStar, in kiosk mode for a
  // city the tuner offers.
  await expect(monitors.filter({ visible: true })).toHaveCount(4);
  await expect(monitors.locator(".plate-channel")).toHaveText([
    "Nowcast",
    "Satellite",
    "Street Level",
    /^(Contest Desk|Extended forecast)$/,
  ]);
  await expect(first.locator(".plate-city")).toHaveText(/./);
  await expect(first.locator("iframe")).toHaveAttribute("src", /^\/weatherstar\/\?kiosk=true&/);
  await expect(first.locator("iframe")).toHaveAttribute("src", /scanLines=false/);

  await tune(page, 0, "hourly");
  await expect(first.locator(".plate-channel")).toHaveText("Hourly forecast");
  await expect(first.locator("iframe")).toHaveAttribute("src", /hourly-graph=true&travel=false/);

  await page.locator("[data-set-screens='2']").click();
  await expect(monitors.filter({ visible: true })).toHaveCount(2);
  await page.locator("#roomChatHide").click();
  await expect(page.locator("#watchRoom .chat")).toBeHidden();
  await expect(page.locator("#roomChatShow")).toBeVisible();

  // The setup outlasts leaving the room.
  await page.locator("#allCompetitionsNavClick").click();
  await expect(page.locator("#watchRoom")).toHaveCount(0);
  await page.locator("#watchPartyNavClick").click();
  await expect(monitors.filter({ visible: true })).toHaveCount(2, { timeout: 10000 });
  await expect(monitors.locator(".plate-channel").first()).toHaveText("Hourly forecast");
  await expect(monitors.locator(".plate-channel").nth(1)).toHaveText("Satellite");
  await expect(page.locator("#watchRoom .chat")).toBeHidden();
});

test("a phone starts on one screen, and a setup from before four was the default is kept", async ({
  page,
}) => {
  const shown = page.locator("#watchRoom .monitor").filter({ visible: true });
  const visit = async (width: number, channels?: string[]) => {
    await page.setViewportSize({ width, height: 900 });
    await page.goto("/help");
    await page.evaluate((saved) => {
      localStorage.removeItem("watch-room");
      if (!saved) return;
      const monitors = saved.map((channel) => ({ city: "Boston, MA", lat: 42.4, lon: -71, channel }));
      localStorage.setItem("watch-room", JSON.stringify({ screens: 1, monitors }));
    }, channels);
    await page.goto("/watch");
  };

  await visit(412);
  await expect(shown).toHaveCount(1);
  // Until a player picks how many, the window decides on each visit.
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.reload();
  await expect(shown).toHaveCount(4);

  await visit(1440, ["full", "current", "extended", "loops"]);
  await expect(shown).toHaveCount(4);
  await visit(1440, ["hourly", "current", "extended", "loops"]);
  await expect(shown).toHaveCount(1);
  await expect(shown.locator(".plate-channel")).toHaveText("Hourly forecast");
});

test("the tuner searches every city, and the room swaps monitors and goes theater", async ({
  page,
}) => {
  await page.goto("/");
  await page.locator("#watchPartyNavClick").click();
  const monitors = page.locator("#watchRoom .monitor");
  const first = monitors.first();
  await expect(first).toBeVisible({ timeout: 10000 });
  const tuner = page.locator("#tuner");

  // A click outside the tuner closes it, and so does its own Tune button.
  await first.locator(".tune").click();
  await expect(tuner).toBeVisible();
  await page.locator(".room-bar").click({ position: { x: 5, y: 5 } });
  await expect(tuner).toBeHidden();
  await first.locator(".tune").click();
  await first.locator(".tune").click();
  await expect(tuner).toBeHidden();

  // Change city lists cities across the country, and its search looks through every other one.
  await first.locator(".tune").click();
  await tuner.getByRole("button", { name: "Change city" }).click();
  await expect(tuner.getByRole("heading", { name: "Around the country" })).toBeVisible();
  await expect(tuner.getByRole("button", { name: "Boston, MA" })).toBeVisible();
  const search = tuner.getByRole("searchbox");
  await search.pressSequentially("Los");
  await expect(tuner.getByRole("button", { name: "Boston, MA" })).toHaveCount(0);
  await expect(tuner.locator("#tunerFound button").first()).toHaveText(/^Los Angeles/);

  // Enter picks the first, for a channel to be picked next. Esc goes back a step, then closes.
  await search.press("Enter");
  await expect(tuner.locator("#tunerCity")).toHaveText(/^Los Angeles/);
  await tuner.getByRole("button", { name: "Change city" }).click();
  await page.keyboard.press("Escape");
  await expect(tuner.locator("#tunerChannels")).toBeVisible();
  await tuner.getByRole("button", { name: "Hourly forecast" }).click();
  await expect(first.locator(".plate-city")).toHaveText(/^Los Angeles/);
  await first.locator(".tune").click();
  await page.keyboard.press("Escape");
  await expect(tuner).toBeHidden();
  await expect(first.locator(".tune")).toBeFocused();

  // Dragging a plate onto another monitor swaps the two.
  await page.locator("[data-set-screens='2']").click();
  const second = monitors.nth(1);
  const from = await first.locator(".plate-city").boundingBox();
  const to = await second.locator(".screen").boundingBox();
  await page.mouse.move(from!.x + 5, from!.y + 5);
  await page.mouse.down();
  await page.mouse.move(to!.x + to!.width / 2, to!.y + to!.height / 2, { steps: 10 });
  await page.mouse.up();
  await expect(first).toHaveCSS("order", "1");
  await expect(second).toHaveCSS("order", "0");

  // Theater puts the chat under two monitors, which use the page's width.
  await page.locator("#roomTheater").click();
  await expect(page.locator("#watchRoom")).toHaveClass(/is-theater/);
  const wall = await page.locator("#watchRoom .wall").boundingBox();
  const chat = await page.locator("#watchRoom .chat").boundingBox();
  expect(chat!.y).toBeGreaterThanOrEqual(wall!.y + wall!.height);

  // Four drop their plates and are tuned from a tile for where each sits: the first tile tunes
  // the second monitor, which the drag moved to the front.
  await page.locator("[data-set-screens='4']").click();
  await expect(first.locator(".plate")).toBeHidden();
  const tile = page.locator(".master-tune").first();
  await tile.click();
  await expect(second.locator("#tuner")).toBeVisible();
  await tile.click();
  await expect(tuner).toBeHidden();

  // Dragging a tile onto another swaps their screens.
  const tiles = page.locator(".master-tile");
  const fromTile = await tiles.nth(0).boundingBox();
  const toTile = await tiles.nth(1).boundingBox();
  await page.mouse.move(fromTile!.x + 10, fromTile!.y + 10);
  await page.mouse.down();
  await page.mouse.move(toTile!.x + toTile!.width / 2, toTile!.y + 10, { steps: 10 });
  await page.mouse.up();
  await expect(first).toHaveCSS("order", "0");
  await expect(second).toHaveCSS("order", "1");

  // One monitor fits the window's height first, so the chat stays beside it. Its plate gives way
  // to a single tile, and the bar joins them beside it, so the monitor fills the window's height.
  await page.locator("[data-set-screens='1']").click();
  const one = await page.locator("#watchRoom .wall").boundingBox();
  const beside = await page.locator("#watchRoom .chat").boundingBox();
  const bar = await page.locator("#watchRoom .room-bar").boundingBox();
  expect(beside!.x).toBeGreaterThanOrEqual(one!.x + one!.width);
  expect(bar!.x).toBeGreaterThanOrEqual(one!.x + one!.width);
  expect(one!.y + one!.height).toBeLessThanOrEqual(page.viewportSize()!.height);
  await expect(first.locator(".plate")).toBeHidden();
  await expect(tiles.filter({ visible: true })).toHaveCount(1);

  // Fullscreen has no theater button, and its one way out is in the bar's top right corner.
  await page.locator("#roomFullscreen").click();
  await expect(page.locator("#watchRoom [data-theater]").filter({ visible: true })).toHaveCount(0);
  const exit = page.locator("#watchRoom [data-fullscreen]").filter({ visible: true });
  await expect(exit).toHaveCount(1);
  await expect(exit).toHaveId("roomFullscreen");
  const corner = await page.locator("#watchRoom .room-bar").boundingBox();
  const out = await exit.boundingBox();
  expect(corner!.x + corner!.width - (out!.x + out!.width)).toBeLessThan(24);
});

test("Street Level opens a list of the cities with cameras, and plays the one picked", async ({
  page,
}) => {
  // Held back, so the cameras stay black until the test says a picture has come.
  await page.route(/\.m3u8/, () => {});
  await page.goto("/");
  await page.locator("#watchPartyNavClick").click();
  const first = page.locator("#watchRoom .monitor").first();
  await expect(first).toBeVisible({ timeout: 10000 });

  // A city without its own camera shows Street Level, but it can't be picked.
  const tuner = page.locator("#tuner");
  const streetLevel = tuner.locator("[data-channel=cam]");
  const pick = async (city: string) => {
    await first.locator(".tune").click();
    await tuner.getByRole("button", { name: "Change city" }).click();
    await tuner.getByRole("searchbox").fill(city);
    await tuner.getByRole("button", { name: city }).click();
  };
  await pick("Kansas City, MO");
  await expect(tuner.locator("[data-channel=city]")).toBeVisible();
  await expect(streetLevel).toBeDisabled();
  await expect(streetLevel).toContainText("No camera here");

  // Change city lists every city that has one, and picking it there plays it.
  await tuner.getByRole("button", { name: "Change city" }).click();
  await tuner.getByRole("button", { name: /^Only the \d+ cities with Street Level$/ }).click();
  await expect(tuner.getByRole("heading", { name: "Cities with Street Level" })).toBeVisible();
  expect(await tuner.locator("#tunerFound button").count()).toBeGreaterThan(100);
  await tuner.getByRole("button", { name: "Savannah, GA" }).click();
  await expect(first.locator(".plate-city")).toHaveText("Savannah, GA");

  // From the city itself it plays at once.
  await pick("Seattle, WA");
  await expect(streetLevel).toContainText("Live camera");
  await streetLevel.click();

  await expect(first.locator(".plate-city")).toHaveText("Seattle, WA");
  await expect(first.locator(".plate-channel")).toHaveText("Street Level");
  await expect(first.locator("iframe")).toHaveAttribute("src", "about:blank");
  await expect(first.locator(".cam")).toBeVisible();
  await expect(first.locator(".cam .loop-title")).toHaveText("3rd Ave & Columbia St");
  await expect(first.locator(".cam .loop-about")).toHaveText("Live · Seattle DOT");

  // It says it is loading until the first picture.
  const loading = first.locator(".cam .screen-loading");
  await expect(loading).toHaveText("Tuning in to the camera…");
  await first.locator(".cam video").dispatchEvent("loadeddata");
  await expect(loading).toBeHidden();

  // A satellite loop that takes a while says so too.
  await page.route(/\/satellite\//, () => {});
  await tune(page, 0, "satellite");
  const satellite = first.locator(".loop .screen-loading");
  await expect(satellite).toHaveText("Loading the satellite…");
  await expect(satellite).toBeVisible();
  await first.locator(".loop video").dispatchEvent("loadeddata");
  await expect(satellite).toBeHidden();

  // Tuning back to WeatherStar stops the camera.
  await tune(page, 0, "current");
  await expect(first.locator(".cam")).toBeHidden();
  await expect(first.locator(".cam video")).not.toHaveAttribute("src", /./);
  await expect(first.locator("iframe")).toHaveAttribute("src", /^\/weatherstar\//);
});

test("the Watch tab appears only when a chat relay is configured", async ({ page }) => {
  await page.goto("/");
  const configured = await page.evaluate(() => Boolean(document.body.dataset.chatRelay));
  const tab = page.locator("#watchPartyNavClick");
  if (configured) {
    await expect(tab).toHaveCount(1);
    await expect(page.locator(".site-nav")).toHaveAttribute("data-tabs", "5");
  } else {
    await expect(tab).toHaveCount(0);
    await expect(page.locator(".site-nav")).toHaveAttribute("data-tabs", "4");
  }
});

test("a signed-out visitor watches and is asked to log in to chat", async ({ page }) => {
  await page.goto("/");
  await page.locator("#watchPartyNavClick").click();
  await expect(page.locator("#watchRoom .monitor").first()).toBeVisible({ timeout: 10000 });
  await page.getByRole("button", { name: "Chat", exact: true }).click();
  await expect(page.locator("#watchMessages")).toBeVisible();
  await expect(page.locator("#watchForm")).toBeHidden();
  await expect(page.locator("#loginModal")).not.toHaveClass(/is-active/);

  await page.locator("#watchSignIn [data-open-modal='registerModal']").click();
  await expect(page.locator("#registerModal")).toHaveClass(/is-active/);
});

test("a page opened from far down another starts at its top", async ({ page }) => {
  await page.goto("/help");
  await page.evaluate(() => window.scrollTo(0, document.body.scrollHeight));
  await expect.poll(() => page.evaluate(() => window.scrollY)).toBeGreaterThan(0);

  // Dispatched, since a click would first scroll the tab into view.
  await page.locator("#watchPartyNavClick").dispatchEvent("click");
  await expect(page.locator("#watchRoom")).toBeVisible({ timeout: 10000 });
  await expect.poll(() => page.evaluate(() => window.scrollY)).toBe(0);
});

test("the tuner stays whole in the window, whatever monitor it opens on", async ({ page }) => {
  const label = "A contest with a name too long for any tuner to show on one line";
  const cities = ["A contest city with a name too long for any tuner, TX"];
  await openWith(page, [{ id: "long", label, mine: [], cities }]);
  const tuner = page.locator("#tuner");
  for (const [width, height, screens] of [
    [412, 800, 1],
    [360, 640, 1],
    [1440, 900, 4],
    [1024, 768, 4],
  ]) {
    await page.setViewportSize({ width, height });
    await page.locator(`[data-set-screens="${screens}"]`).click();
    for (let monitor = 0; monitor < screens; monitor++) {
      await page.locator("#watchRoom .monitor").nth(monitor).locator(".plate .tune").click();
      for (const view of ["channels", "cities"]) {
        if (view === "cities") await tuner.getByRole("button", { name: "Change city" }).click();
        const past = await tuner.evaluate((element) => {
          const box = element.getBoundingClientRect();
          const fields = [...element.querySelectorAll("button, select, input")];
          return [
            box.left < 0 || box.top < 0,
            box.right > window.innerWidth || box.bottom > window.innerHeight,
            fields.some((field) => field.getBoundingClientRect().right > box.right),
          ];
        });
        expect(past, `${width}x${height}, screen ${monitor + 1}, ${view}`).toEqual([false, false, false]);
      }
      await tuner.getByRole("button", { name: "Close" }).click();
    }
  }
});

test("the Cities panel shows any entry's cities, and puts one on the screen the player picks", async ({
  page,
}) => {
  const pick = (city: string, mark: string, standing: string) => ({
    city,
    stat: "temp_high",
    call: "Over 42.0°F",
    forecast: "40°",
    now: "41°",
    mark,
    standing,
  });
  const row = (entry: string, player: string, place: string, lines: unknown[] = []) => ({
    entry,
    player,
    place,
    score: "48.2 pts",
    sats: place === "1st" ? 35000 : null,
    picks: ["is-right"],
    lines,
  });
  const board = {
    rows: [
      row("theirs", "NorEasterNed", "1st", [pick("Elmira, NY", "is-leaning-right", "Right so far")]),
      row("m1", "Me", "2nd", [pick("Berlin, NH", "is-wrong", "Out")]),
      row("m2", "Me", "3rd"),
    ],
    cities: [{ city: "Berlin, NH", stat: "temp_high", now: "41°" }],
  };
  const entry = (place: string, ...picks: unknown[]) => ({ place, score: "48.2 pts", picks });
  const open = { mine: ["m1", "m2"], cities: ["Berlin, NH", "Elmira, NY"] };
  const asked = await openWith(
    page,
    [
      { id: "live", label: "Chowda Fest", ...open },
      { id: "other", label: "Thin Air", mine: [], cities: ["Elmira, NY", "Albany, NY"] },
      { id: "soon", label: "Lake Effect", mine: ["m3"], cities: ["Elmira, NY"], start: hours(5) },
    ],
    {
      live: board,
      other: { rows: [row("their-other", "DewPointDot", "1st")], cities: [] },
      soon: { rows: [row("m3", "Me", ""), row("hidden", "GustyGus", "")], cities: [] },
    },
    {
      m1: entry("2nd of 3", pick("Berlin, NH", "is-leaning-wrong", "Wrong so far")),
      m2: entry("3rd of 3", pick("Elmira, NY", "is-right", "Locked in")),
      theirs: entry("1st of 3", pick("Elmira, NY", "is-leaning-right", "Right so far")),
    },
  );
  const panel = page.locator("#watchCities");
  const choose = async (menu: string, choice: string | RegExp) => {
    await panel.getByRole("button", { name: new RegExp(`^${menu}:`) }).click();
    await panel.getByRole("button", { name: choice }).click();
  };
  const card = (city: string) => panel.locator(".city-card", { hasText: city });

  // The panel opens on the chat, and the cities on the player's first entry. Each number says what
  // it is, and a pick is only won or lost once its reading cannot turn it.
  await expect(page.locator("#watchChat")).toBeVisible();
  await page.getByRole("button", { name: "Cities", exact: true }).click();
  await expect(panel.locator(".cities-rank")).toHaveText("2nd of 3");
  await expect(card("Berlin, NH").locator("thead")).toHaveText("ForecastPickSo far");
  await expect(card("Berlin, NH").locator("tbody :is(th, td)")).toHaveText([
    "High",
    "40°",
    "Over 42°",
    "41°",
    "Losing",
  ]);

  // A city already on a screen opens the tuner there. It goes on the screen picked, and the
  // others stay as they were.
  await page.locator("[data-set-screens='4']").click();
  const before = await plate(page, 3).channel.textContent();
  await card("Berlin, NH").getByRole("button", { name: "Put Berlin, NH on a screen" }).click();
  await expect(page.locator("#watchRoom .monitor").first().locator("#tuner")).toBeVisible();
  await page.getByRole("button", { name: "Screen 2", exact: true }).click();
  await expect(page.locator("#watchRoom .monitor").nth(1).locator("#tuner")).toBeVisible();
  await page.locator("#tuner [data-channel=city]").click();
  await expect(plate(page, 1).city).toHaveText("Berlin, NH");
  await expect(plate(page, 1).channel).toHaveText("Nowcast");
  await expect(plate(page, 3).channel).toHaveText(before!);
  await expect(card("Berlin, NH")).toContainText("On screens 1 and 2");

  // The player's other entry, then another player's, which the Pick tracker follows too.
  await choose("Entry", /Your entry 2/);
  await expect(card("Elmira, NY").locator(".pick-standing")).toHaveText("Won");
  await card("Elmira, NY").getByRole("button", { name: "Add to favorites" }).click();
  await choose("Entry", /NorEasterNed/);
  await expect(card("Elmira, NY").locator(".pick-standing")).toHaveText("Winning");
  await expect(card("Elmira, NY").getByRole("button", { name: "In favorites" })).toBeVisible();
  await card("Elmira, NY").getByRole("button", { name: /^Put/ }).click();
  await page.getByRole("button", { name: "Screen 2", exact: true }).click();
  await page.locator("#tuner [data-channel=entry]").click();
  await expect(plate(page, 1).city).toHaveText("NorEasterNed");
  await expect(plate(page, 1).channel).toHaveText("Pick tracker");

  // A contest the player is not in shows every city, and one that has not started keeps the
  // others' entries shut.
  await choose("Contest", /Thin Air/);
  await expect(panel.locator("h2")).toHaveText("Every city");
  await expect(panel.locator(".city-card")).toHaveCount(2);
  await choose("Contest", /Lake Effect/);
  await panel.getByRole("button", { name: /^Entry:/ }).click();
  await expect(panel).toContainText("1 other entry. You can open it when the contest starts");
  await expect(panel).not.toContainText("GustyGus");
  expect(asked).not.toContain("hidden");

  // The contest's leaderboard marks the entry shown, says what each prize is worth and what is
  // behind each pick's box, and opens the entry pressed.
  await choose("Contest", /Chowda Fest/);
  await panel.getByRole("button", { name: "Leaderboard" }).click();
  const leaderboard = page.getByRole("dialog", { name: "Chowda Fest leaderboard" });
  await expect(leaderboard.locator("tr[aria-current]")).toContainText("Your entry 1");
  await expect(leaderboard.locator("tbody tr").first()).toContainText("35,000 sats");
  await expect(leaderboard.locator("tbody tr").first()).toContainText("48.2 pts");
  await leaderboard.locator("tr[aria-current] .board-box").hover();
  await expect(leaderboard.locator(".room-note span")).toHaveText([
    "Berlin, NH high",
    "Forecast 40° · Pick Over 42° · So far 41°",
    "Lost, and it can't change",
  ]);
  await page.keyboard.press("Escape");
  await expect(leaderboard).toBeHidden();
  await panel.getByRole("button", { name: "Leaderboard" }).click();
  await leaderboard.getByRole("button", { name: "NorEasterNed" }).click();
  await expect(leaderboard).toBeHidden();
  await expect(panel.locator(".cities-rank")).toHaveText("1st of 3");
  await expect(panel.locator("h2")).toHaveText("NorEasterNed");

  // Only favorites hides the entry's other cities, through a reload, and a favorite city is one
  // in every entry.
  await panel.getByRole("button", { name: "★ Only favorites (1)" }).click();
  await page.reload();
  await expect(panel.locator(".city-card .city-name")).toHaveText(["Elmira, NY"]);
  await choose("Entry", /Your entry 1/);
  await expect(panel.locator(".city-card")).toHaveCount(0);
  await expect(panel).toContainText("None of these cities is a favorite.");
  await panel.getByRole("button", { name: "★ Only favorites (0)" }).click();
  await expect(panel.locator(".city-card .city-name")).toHaveText(["Berlin, NH"]);

  // The bar's contest turns the panel to it.
  await page.locator("#roomContest").selectOption("Chowda Fest");
  await expect(panel.locator(".cities-rank")).toHaveText("2nd of 3");
});

test("the map opens the tuner for the city pressed, from one screen's plate or the bar", async ({
  page,
}) => {
  const at = { "Denver, CO": [39.8466, -104.6562], "Miami, FL": [25.7881, -80.3169] };
  await page.route("**/watch/map", (route) =>
    route.fulfill({
      json: Object.entries(at).map(([name, [lat, lon]]) => ({ name, lat, lon, region: "sr" })),
    }),
  );
  await openWith(page, [{ id: "live", label: "Chowda Fest", mine: [], cities: ["Elmira, NY"] }]);
  const map = page.getByRole("dialog", { name: "Pick a city" });
  // Where the nth point of a kind is in the window. Elmira has a street camera.
  const point = (kind: string, nth = 0) =>
    map.locator(`.map-${kind}`).evaluate((path: SVGPathElement, nth) => {
      const [, x, y] = [...path.getAttribute("d")!.matchAll(/M([\d.]+) ([\d.]+)/g)][nth];
      const { x: left, y: top } = new DOMPoint(+x, +y).matrixTransform(path.getScreenCTM()!);
      return [left, top] as const;
    }, nth);

  // One screen has the button beside its Tune, and more have it in the bar.
  const plateButton = page.locator("#watchRoom .monitor").first().locator(".plate-map");
  await page.locator("[data-set-screens='1']").click();
  await expect(page.locator("#roomMap")).toBeHidden();
  await plateButton.click();
  await expect(map).toBeVisible();
  await page.mouse.click(5, 5);
  await expect(map).toBeHidden();
  await page.locator("[data-set-screens='2']").click();
  await expect(plateButton).toBeHidden();
  await page.locator("#roomMap").click();

  // Nothing inside it closes it: its own edge, a press that goes from one part to another, or the
  // click that ends an open list, which names the dialog itself.
  const box = (await map.boundingBox())!;
  const middle = box.x + box.width / 2;
  await page.mouse.click(box.x + 8, box.y + box.height / 2);
  await page.mouse.move(box.x + 60, box.y + 40);
  await page.mouse.down();
  await page.mouse.move(middle, box.y + box.height - 12, { steps: 3 });
  await page.mouse.up();
  await map.dispatchEvent("click", { clientX: middle, clientY: box.y + box.height / 2 });
  await expect(map).toBeVisible();

  // Every city is on it, the contest's like the rest, and the list leaves only a contest's.
  const points = async () =>
    (await map.locator(".map-other, .map-cam").evaluateAll((paths) =>
      paths.map((path) => path.getAttribute("d")).join(""),
    )).match(/M/g)?.length;
  await expect.poll(points).toBe(3);
  await map.getByRole("combobox", { name: "Show" }).selectOption("live");
  expect(await points()).toBe(1);
  await expect(map.locator(".map-names")).toHaveText("Elmira");
  await page.mouse.move(...(await point("cam")));
  await expect(map.locator(".room-note")).toContainText("Elmira, NY");

  // The map drags and zooms without opening a city.
  await map.getByRole("button", { name: "Zoom in" }).click();
  const before = await point("cam");
  await page.mouse.move(...before);
  await page.mouse.down();
  await page.mouse.move(before[0] - 60, before[1] + 20, { steps: 4 });
  await page.mouse.up();
  await expect(map).toBeVisible();
  expect((await point("cam"))[0]).toBeLessThan(before[0] - 40);

  await page.mouse.click(...(await point("cam")));
  await expect(map).toBeHidden();
  await expect(page.locator("#tunerCity")).toHaveText("Elmira, NY");
  await page.locator("#tuner [data-channel=hourly]").click();
  await expect(page.locator("#watchRoom .plate-city", { hasText: "Elmira, NY" }).first()).toBeVisible();
});

test("each city's monitor has its live weather, until the player hides it", async ({ page }) => {
  // Pin a 2-digit-hour EST time (10:25 AM EST) so the live clock stays at its widest width.
  const fixedNow = Date.UTC(2026, 11, 18, 15, 25, 0);
  await page.clock.install({ time: fixedNow });
  await page.clock.resume();
  const ago = (minutes: number) => new Date(fixedNow - minutes * 60_000).toISOString();
  const ahead = (count: number) => new Date(fixedNow + count * 3_600_000).toISOString();
  const reading = (minutes: number, speed: number | null) => ({
    properties: {
      timestamp: ago(minutes),
      temperature: { value: -1 },
      windSpeed: { value: speed },
      windDirection: { value: speed === null ? null : 310 },
      windGust: { value: null },
      textDescription: "Cloudy",
      rawMessage: "KBML AO2 SLP352",
    },
  });
  let down = false;
  await page.route("https://api.weather.gov/**", (route) => {
    const { pathname } = new URL(route.request().url());
    if (down) return route.abort();
    if (pathname === "/alerts/active") {
      const warning = { event: "Winter Storm Warning", severity: "Severe", ends: ahead(5) };
      return route.fulfill({ json: { features: [{ properties: warning }] } });
    }
    if (pathname.endsWith("/observations")) {
      // The newest leaves out its wind, as about half of them do.
      return route.fulfill({ json: { features: [reading(2, null), reading(7, 25.92)] } });
    }
    return route.fulfill({ json: { properties: { timeZone: "America/New_York" } } });
  });
  await page.route("**/stations/observations?station_ids=*", (route) =>
    route.fulfill({ json: [{ latest_temp: 41, latest_temp_time: ago(20) }] }),
  );
  const cities = ["Berlin, NH"];
  await openWith(page, [
    {
      id: "live",
      label: "Lake Effect",
      mine: [],
      cities,
      station: "KBML",
      start: ahead(-1),
      end: ahead(23),
    },
  ]);
  const monitors = page.locator("#watchRoom .monitor");
  const line = monitors.first().locator(".live");
  await expect(line).toContainText(/Winter Storm Warning/);
  await expect(line).toContainText(/30°NW 14 kt2 min ago/);
  await expect(line).toContainText("Cloudy");
  await expect(line).toContainText(/10:2\d AM EST/);

  // A contest's own screens have none, and its city's do.
  await page.locator("[data-set-screens='4']").click();
  await page.locator("#roomContest").selectOption({ label: "Lake Effect" });
  for (const [monitor, shown] of [false, false, true, true].entries()) {
    await expect(monitors.nth(monitor).locator(".live")).toBeVisible({ visible: shown });
  }
  // Theater hides the plates with four screens, and keeps the lines under them. Whatever the
  // window, none of these parts wraps out of sight.
  await page.locator("#roomTheater").click();
  await expect(monitors.nth(2).locator(".plate")).toBeHidden();
  for (const [width, height] of [
    [1440, 900],
    [1024, 700],
  ]) {
    await page.setViewportSize({ width, height });
    for (const part of ["warning", "temp", "wind", "age", "next", "clock"]) {
      const shown = monitors.nth(2).locator(`.live-${part}`);
      await expect(shown).toBeVisible();
      const [box, within] = [await shown.boundingBox(), await monitors.nth(2).boundingBox()];
      expect(box!.y + box!.height, part).toBeLessThanOrEqual(within!.y + within!.height);
    }
  }
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.locator("#roomTheater").click();

  // Hiding it outlasts the visit, and gives its room back to the monitors.
  const tall = async () => (await monitors.nth(2).locator(".screen").boundingBox())!.height;
  const before = await tall();
  await page.getByLabel("Live weather").uncheck();
  await expect(page.locator(".live").filter({ visible: true })).toHaveCount(0);
  expect(await tall()).toBeGreaterThan(before);
  await page.reload();
  await expect(page.getByLabel("Live weather")).not.toBeChecked();
  await expect(page.locator(".live").filter({ visible: true })).toHaveCount(0);

  // With the weather service down, the oracle's last temperature stands in.
  down = true;
  await page.reload();
  await page.getByLabel("Live weather").check();
  await expect(monitors.nth(2).locator(".live")).toContainText(/41°20 min ago/);
});

// The cities the chat's players know. Only Denver has a street camera.
const CHAT_CITIES = [
  { name: "Berlin, NH", lat: 44.576, lon: -71.1782, region: "ne", tag: "berlin" },
  { name: "Denver, CO", lat: 39.8466, lon: -104.6562, region: "nr", tag: "denver" },
  { name: "Portland, ME", lat: 43.6422, lon: -70.3044, region: "ne", tag: "portland-me" },
  { name: "Portland, OR", lat: 45.5958, lon: -122.6093, region: "pnw", tag: "portland-or" },
];

// A chat relay, and what joins another signed-up player to it, with the chat open.
function chatRoom(browser: Browser): () => Promise<Page> {
  const events: unknown[] = [];
  const open = new Map<(message: string) => void, string>();
  return async () => {
    const context = await browser.newContext();
    await context.route("**/watch/cities", (route) => route.fulfill({ json: CHAT_CITIES }));
    await context.routeWebSocket(/^ws:\/\/127\.0\.0\.1:7448/, (socket) => {
      const send = (message: string) => socket.send(message);
      socket.onClose(() => open.delete(send));
      socket.onMessage((raw) => {
        const [verb, body] = JSON.parse(String(raw));
        if (verb === "REQ") {
          open.set(send, body);
          for (const event of events) send(JSON.stringify(["EVENT", body, event]));
          send(JSON.stringify(["EOSE", body]));
        } else if (verb === "EVENT") {
          events.push(body);
          for (const [to, id] of open) to(JSON.stringify(["EVENT", id, body]));
        }
      });
    });
    const page = await context.newPage();
    await page.goto("/");
    await registerWithUsername(page, uniqueUsername(), "testPassword123!");
    await page.locator("#watchPartyNavClick").click();
    await page.locator('[data-side-tab="chat"]').click();
    await expect(page.locator("#watchSend")).toBeEnabled({ timeout: 10000 });
    return page;
  };
}

test("the chat's tab counts the messages missed while the cities are open", async ({ browser }) => {
  const join = chatRoom(browser);
  const [reader, writer] = [await join(), await join()];
  const say = async (text: string) => {
    await writer.locator("#watchMessage").fill(text);
    await writer.locator("#watchSend").click();
    await expect(writer.locator("#watchMessages")).toContainText(text);
  };
  const tab = reader.locator('[data-side-tab="chat"]');
  const badge = tab.locator(".chat-unread");

  await say("Berlin is getting buried");
  await expect(reader.locator("#watchMessages")).toContainText("Berlin is getting buried");
  await reader.locator('[data-side-tab="cities"]').click();
  await expect(badge).toBeHidden();

  // Messages are timed to the second.
  await reader.waitForTimeout(1_100);
  await say("That wind better hold");
  await say("Put it on screen 4");
  await expect(badge).toHaveText("2");
  await expect(tab).toHaveAccessibleName("Chat, 2 new");

  await tab.click();
  await expect(badge).toBeHidden();
  await expect(reader.locator("#watchMessages li")).toHaveText([
    /Berlin is getting buried/,
    "New since you left",
    /That wind better hold/,
    /Put it on screen 4/,
  ]);
});

test("a city tag in the chat puts its channel on the screen of whoever presses it", async ({
  browser,
}) => {
  const join = chatRoom(browser);
  const [reader, writer] = [await join(), await join()];
  const input = writer.locator("#watchMessage");
  const list = writer.locator("#watchTags");
  const option = (name: string) => list.getByRole("option", { name });
  const own = await plate(writer, 0).city.textContent();

  // The list completes the city, then offers its channels.
  await input.pressSequentially("look #por");
  await expect(list.getByRole("option")).toHaveText([/^Portland, ME/, /^Portland, OR/]);
  await input.fill("look ");
  await input.pressSequentially("#berl");
  await expect(option("Berlin, NH")).toHaveAttribute("aria-selected", "true");
  await input.press("Enter");
  await expect(input).toHaveValue("look #berlin");
  await expect(option("Street Level")).toHaveCount(0);
  await option("Hourly forecast").click();
  await expect(input).toHaveValue("look #berlin-hourly ");
  await expect(list).toBeHidden();
  await input.press("Enter");

  // With one screen it goes there, and only for who pressed it.
  await reader.locator("[data-set-screens='1']").click();
  await reader.getByRole("button", { name: "Berlin, NH · Hourly forecast" }).click();
  await expect(plate(reader, 0).city).toHaveText("Berlin, NH");
  await expect(plate(reader, 0).channel).toHaveText("Hourly forecast");
  await expect(plate(writer, 0).city).toHaveText(own!);

  // With more, the chat asks which, and no screen is covered. Enter sends a tag typed whole.
  await reader.locator("[data-set-screens='4']").click();
  await input.pressSequentially("#denver-street");
  await input.press("Enter");
  const tag = reader.getByRole("button", { name: "Denver, CO · Street Level" });
  const ask = reader.locator("#watchMessages .watch-ask");
  await tag.click();
  await expect(ask.getByRole("button")).toHaveCount(4);
  await expect(ask).toBeInViewport({ ratio: 1 });
  await expect(reader.locator("#tuner")).toBeHidden();
  await tag.click();
  await expect(ask).toHaveCount(0);
  await tag.click();
  await reader.keyboard.press("Escape");
  await expect(ask).toHaveCount(0);
  await tag.click();
  await ask.getByRole("button", { name: "Screen 3" }).click();
  await expect(ask).toHaveCount(0);
  await expect(plate(reader, 2).city).toHaveText("Denver, CO");
  await expect(plate(reader, 2).channel).toHaveText("Street Level");
  await expect(plate(reader, 0).channel).toHaveText("Hourly forecast");

  // Nothing else is more than text.
  const text = "#atlantis #portland #berlin-street https://evil.example/#berlin <b>#berliner</b>";
  await input.fill(text);
  await input.press("Escape");
  await input.press("Enter");
  const said = reader.locator("#watchMessages li").last().locator(".watch-said");
  await expect(said).toHaveText(text);
  await expect(said.locator("*")).toHaveCount(0);
});

test("a contest's fourth screen skips cameras that do not start, and leaves the player's own alone", async ({
  page,
}) => {
  await page.clock.install();
  await page.route(/\.m3u8/, (route) => route.abort());
  const cities = ["Boise, ID", "Seattle-Tacoma, WA", "Savannah, GA"];
  await openWith(page, [{ id: "live", label: "Lake Effect", mine: ["m1"], cities, picked: 1 }]);
  const room = page.locator("#watchRoom");
  const fourth = room.locator(".monitor").nth(3);
  const plate = async () => [
    await fourth.locator(".plate-city").textContent(),
    await fourth.locator(".plate-channel").textContent(),
  ];
  await room.locator('[data-set-screens="4"]').click();
  await room.locator("#roomContest").selectOption("Lake Effect");
  const [first, firstChannel] = await plate();
  expect(["Seattle, WA", "Savannah, GA"]).toContain(first);
  expect(firstChannel).toBe("Street Level");

  // Another screen's tuner, open meanwhile, stays where the player has got to in it.
  const third = room.locator(".monitor").nth(2);
  await third.locator(".tune").click();
  await page.getByRole("button", { name: "Change city" }).click();
  await page.getByRole("searchbox").fill("den");
  await page.clock.runFor(10_500);
  const [second, secondChannel] = await plate();
  expect([first, second].sort()).toEqual(["Savannah, GA", "Seattle, WA"]);
  expect(secondChannel).toBe("Street Level");
  await expect(page.getByRole("searchbox")).toHaveValue("den");
  await page.clock.runFor(10_500);
  expect((await plate())[1]).toBe("Nowcast");
  await page.getByRole("button", { name: "Close" }).click();

  // A camera the player tunes to stays, started or not.
  await fourth.locator(".tune").click();
  await page.locator("#tuner [data-channel=cam]").click();
  const tuned = await plate();
  expect(tuned[1]).toBe("Street Level");
  await page.clock.runFor(31_000);
  expect(await plate()).toEqual(tuned);

  // A contest's camera that started stays too.
  await page.evaluate(() =>
    Object.defineProperty(HTMLMediaElement.prototype, "readyState", { get: () => 4 }),
  );
  await room.locator("#roomContest").selectOption("");
  await room.locator("#roomContest").selectOption("Lake Effect");
  const started = await plate();
  expect(started[1]).toBe("Street Level");
  await page.clock.runFor(31_000);
  expect(await plate()).toEqual(started);
});
