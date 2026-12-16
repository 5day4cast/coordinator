import { test, expect, Page } from "@playwright/test";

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

test("a signed-in player opening the Watch party gets the page, not a blank one", async ({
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
  await expect(page.locator("#watchMessages")).toBeVisible();
  await expect(page.locator("#watchForm")).toBeVisible();
  await expect(page.locator(".sign-in-required")).toHaveCount(0);

  // The exact failure of v2.28.0: an unsigned request htmx refuses to swap.
  expect(refused, "GET /watch answered 401, so htmx swapped nothing").toEqual([]);

  // The room reaches the script, which is what the relay subscription filters on.
  await expect(page.locator("#watch")).toHaveAttribute("data-room", "lobby");
});

test("the Watch party's monitors tune, multiply and keep the player's setup", async ({ page }) => {
  await page.goto("/");
  await registerWithUsername(page, uniqueUsername(), "testPassword123!");
  await page.locator("#watchPartyNavClick").click();

  const monitors = page.locator("#watchRoom .monitor");
  const first = monitors.first();
  // One WeatherStar to start, this site's own, in kiosk mode for a city the tuner offers.
  await expect(monitors.filter({ visible: true })).toHaveCount(1);
  const city = await first.locator("select[name=city]").inputValue();
  await expect(first.locator(".plate-city")).toHaveText(city);
  await expect(first.locator("iframe")).toHaveAttribute("src", /^\/weatherstar\/\?kiosk=true&/);
  await expect(first.locator("iframe")).toHaveAttribute("src", /scanLines=false/);

  await first.locator(".tune").click();
  await first.locator("select[name=channel]").selectOption("hourly");
  await first.getByRole("button", { name: "Tune in" }).click();
  await expect(first.locator(".plate-channel")).toHaveText("Hourly forecast");
  await expect(first.locator("iframe")).toHaveAttribute("src", /hourly-graph=true&travel=false/);

  await page.locator("[data-set-screens='4']").click();
  await expect(monitors.filter({ visible: true })).toHaveCount(4);
  await page.locator("#roomChatHide").click();
  await expect(page.locator("#watchRoom .chat")).toBeHidden();
  await expect(page.locator("#roomChatShow")).toBeVisible();

  // The setup outlasts leaving the room.
  await page.locator("#allCompetitionsNavClick").click();
  await expect(page.locator("#watchRoom")).toHaveCount(0);
  await page.locator("#watchPartyNavClick").click();
  await expect(monitors.filter({ visible: true })).toHaveCount(4, { timeout: 10000 });
  await expect(first.locator(".plate-channel")).toHaveText("Hourly forecast");
  await expect(page.locator("#watchRoom .chat")).toBeHidden();
});

test("the tuner searches every city, and the room swaps monitors and goes theater", async ({
  page,
}) => {
  await page.goto("/");
  await page.locator("#watchPartyNavClick").click();
  const monitors = page.locator("#watchRoom .monitor");
  const first = monitors.first();
  await expect(first).toBeVisible({ timeout: 10000 });
  await expect(
    first.locator('select[name=city] optgroup[label="Around the country"] option'),
  ).toHaveCount(15);

  // A click outside the tuner closes it.
  await first.locator(".tune").click();
  await expect(first.locator(".tuner")).toBeVisible();
  await page.locator(".room-bar").click({ position: { x: 5, y: 5 } });
  await expect(first.locator(".tuner")).toBeHidden();

  // Typing blanks the City list, suggestions start at three letters, and Enter tunes in to one.
  await first.locator(".tune").click();
  const search = first.locator("input[name=search]");
  await search.pressSequentially("Lo");
  await expect(first.locator("select[name=city]")).toHaveValue("");
  await expect(first.locator(".tuner-suggestions")).toBeHidden();
  await search.pressSequentially("s");
  await expect(first.locator(".tuner-suggestions li").first()).toHaveText(/^Los Angeles/);
  await search.press("Enter");
  await expect(first.locator(".tuner")).toBeHidden();
  await expect(first.locator(".plate-city")).toHaveText(/^Los Angeles/);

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
  await expect(second.locator(".tuner")).toBeVisible();
  await tile.click();
  await expect(second.locator(".tuner")).toBeHidden();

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

  // Fullscreen has no theater button.
  await page.locator("#roomFullscreen").click();
  await expect(page.locator("#watchRoom [data-theater]").filter({ visible: true })).toHaveCount(0);
});

test("Street Level opens a list of the cities with cameras, and plays the one picked", async ({
  page,
}) => {
  await page.goto("/");
  await page.locator("#watchPartyNavClick").click();
  const first = page.locator("#watchRoom .monitor").first();
  await expect(first).toBeVisible({ timeout: 10000 });

  // The Showing list says there are cameras to browse, whichever city the tuner shows.
  await first.locator(".tune").click();
  const showing = first.locator("select[name=channel]");
  const city = first.locator("select[name=city]");
  const camera = first.locator("select[name=cam]");
  await city.selectOption("San Francisco, CA");
  await expect(showing.locator("option[value=cam]")).toHaveText(/^Street Level · \d+ cams$/);

  // Picking it swaps the city search for the list of cities, which waits for a pick.
  await showing.selectOption("cam");
  await expect(first.locator(".tuner-city")).toBeHidden();
  await expect(first.locator(".tuner-cam")).toBeVisible();
  await expect(camera.locator("option:checked")).toHaveText("Pick a city");
  await first.getByRole("button", { name: "Tune in" }).click();
  await expect(first.locator(".tuner")).toBeVisible();

  // Picking a city there leaves no trace of the first one in the tuner.
  await camera.selectOption("Savannah, GA");
  await expect(showing.locator("option:checked")).toHaveText(/^Street Level · \d+ cams$/);
  await showing.selectOption("current");
  await expect(city).toHaveValue("Savannah, GA");

  await showing.selectOption("cam");
  await expect(camera).toHaveValue("");
  await camera.selectOption("Seattle, WA");
  await first.getByRole("button", { name: "Tune in" }).click();

  await expect(first.locator(".plate-city")).toHaveText("Seattle, WA");
  await expect(first.locator(".plate-channel")).toHaveText("Street Level");
  await expect(first.locator("iframe")).toHaveAttribute("src", "about:blank");
  await expect(first.locator(".cam")).toBeVisible();
  await expect(first.locator(".cam .loop-title")).toHaveText("3rd Ave & Columbia St");
  await expect(first.locator(".cam .loop-about")).toHaveText("Live · Seattle DOT");

  // Tuning back to WeatherStar stops the camera.
  await first.locator(".tune").click();
  await first.locator("select[name=channel]").selectOption("current");
  await first.getByRole("button", { name: "Tune in" }).click();
  await expect(first.locator(".cam")).toBeHidden();
  await expect(first.locator(".cam video")).not.toHaveAttribute("src", /./);
  await expect(first.locator("iframe")).toHaveAttribute("src", /^\/weatherstar\//);
});

test("the Watch party tab appears only when a chat relay is configured", async ({ page }) => {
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

test("a tuner keeps a long choice inside its edges", async ({ page }) => {
  await page.setViewportSize({ width: 412, height: 800 });
  await page.goto("/watch");
  const first = page.locator("#watchRoom .monitor").first();
  await first.locator(".tune").click();
  // Every channel's name fits, arrow and padding included.
  const cut = await first.locator("select[name=channel]").evaluate((select: HTMLSelectElement) => {
    const natural = select.cloneNode(true) as HTMLSelectElement;
    natural.style.cssText = "position: absolute; width: auto";
    select.after(natural);
    const over = natural.offsetWidth - select.offsetWidth;
    natural.remove();
    return over;
  });
  expect(cut).toBeLessThanOrEqual(0);
  await first.locator("select[name=city] option").first().evaluate((option) => {
    option.textContent = "A contest city with a name too long for any tuner, TX";
  });
  const past = await first.locator(".tuner").evaluate((tuner) => {
    const edge = tuner.getBoundingClientRect().right;
    return [...tuner.querySelectorAll("input, select, button")]
      .filter((field) => field.getBoundingClientRect().right > edge)
      .map((field) => field.textContent);
  });
  expect(past).toEqual([]);
});

test("a contest's fourth screen skips cameras that do not start, and leaves the player's own alone", async ({
  page,
}) => {
  await page.clock.install();
  await page.route(/\.m3u8/, (route) => route.abort());
  // The seeded contest is not live, so the page gets the list it has once one is.
  await page.route("**/watch", async (route) => {
    const response = await route.fetch();
    const html = await response.text();
    const id = html.match(/data-contest="([^"]+)"/)![1];
    const cities = ["Boise, ID", "Seattle-Tacoma, WA", "Savannah, GA"].map((name) => ({ name, lat: 40, lon: -90 }));
    const list = `<select id="roomContest"><option value="">Pick a contest</option><option value="${id}"
      data-picked="1" data-cities='${JSON.stringify(cities)}'>Lake Effect</option></select>`;
    await route.fulfill({ response, body: html.replace('<label class="switch">', `${list}$&`) });
  });
  await page.goto("/watch");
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

  // Another screen's tuner, open meanwhile, keeps what the player picked in it.
  const third = room.locator(".monitor").nth(2);
  await third.locator(".tune").click();
  await third.locator("select[name=channel]").selectOption("regional");
  await page.clock.runFor(10_500);
  const [second, secondChannel] = await plate();
  expect([first, second].sort()).toEqual(["Savannah, GA", "Seattle, WA"]);
  expect(secondChannel).toBe("Street Level");
  await expect(third.locator("select[name=channel]")).toHaveValue("regional");
  await page.clock.runFor(10_500);
  expect((await plate())[1]).toBe("Nowcast");

  // A camera the player tunes to stays, started or not.
  await fourth.locator(".tune").click();
  await fourth.locator("select[name=channel]").selectOption("cam");
  await fourth.locator("select[name=cam]").selectOption("Denver, CO");
  await fourth.getByRole("button", { name: "Tune in" }).click();
  await page.clock.runFor(31_000);
  expect(await plate()).toEqual(["Denver, CO", "Street Level"]);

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
