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
