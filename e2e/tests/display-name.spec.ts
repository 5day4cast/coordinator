import { test, expect, Page } from "@playwright/test";

function uniqueUsername(): string {
  return `user${Date.now()}${Math.random().toString(36).slice(2, 6)}`;
}

async function registerWithUsername(
  page: Page,
  username: string,
  password: string,
  avatar?: string,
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
  if (avatar) {
    await page.locator("#registerUsername .avatar-field summary").click();
    await page.locator(`label:has(input[name="registerUsernameAvatar"][value="${avatar}"])`).click();
  }

  await page.locator("#usernameRegisterStep1Button").click();

  await expect(page.locator("#usernameNsecDisplay")).toHaveValue(/^nsec1/, {
    timeout: 15000,
  });

  await page.locator("#copyUsernameNsec").click();
  await page.locator("#usernameNsecSavedCheckbox").check();

  await page.locator("#usernameRegisterStep2Button").click();

  await expect(page.locator("#logoutContainer")).toBeVisible({
    timeout: 10000,
  });
}

test("the sign-up password's rules turn green as they are met", async ({ page }) => {
  await page.goto("/");
  await page.locator("#registerNavClick").click();
  await page.locator(".tabs li[data-target='registerUsername']").click();
  const met = page.locator("#registerPasswordChecks .is-met");

  await page.locator("#registerPassword").fill("abc");
  await expect(met).toHaveCount(1);
  await page.locator("#registerPassword").fill("testPassword123!");
  await expect(met).toHaveCount(5);
});

test("a player is known by their username until they pick another name", async ({ page }) => {
  await page.goto("/");
  const username = uniqueUsername();
  await registerWithUsername(page, username, "testPassword123!");

  await page.locator("#payoutsNavClick").click();
  // The username is this site's public handle, so a new account is already named.
  await expect(page.locator("#displayName")).toContainText(
    `Your username shows as: ${username}`,
  );

  // Their own username is an allowed leaderboard name: nothing to keep private.
  await page.locator("#displayNameInput").fill(username);
  await page.locator("#saveDisplayName").click();
  await expect(page.locator("#displayName")).toContainText(`Your username shows as: ${username}`);
  await expect(page.locator("#displayNameError")).toBeEmpty();

  const name = `Storm ${username.slice(-6)}`;
  await page.locator("#displayNameInput").fill(name);
  await page.locator("#saveDisplayName").click();
  await expect(page.locator("#displayName")).toContainText(`Your username shows as: ${name}`);
  await expect(page.locator("#accountName")).toHaveText(name);
});

test("a player picks an avatar at sign-up and changes it on the Wallet page", async ({ page }) => {
  await page.goto("/");
  const username = uniqueUsername();
  await registerWithUsername(page, username, "testPassword123!", "rcrf-windy-sunny");

  // The header shows who is logged in: the name others see, then the avatar.
  await expect(page.locator("#accountName")).toHaveText(username);
  await expect(page.locator("#accountAvatar img")).toHaveAttribute(
    "src",
    /\/assets\/avatar-rcrf-windy-sunny\./,
  );

  await page.locator("#payoutsNavClick").click();
  const picked = page.locator('input[name="walletAvatar"]:checked');
  await expect(picked).toHaveValue("rcrf-windy-sunny");

  await page.locator('label:has(input[name="walletAvatar"][value=""])').click();
  const saved = page.waitForResponse((response) => response.url().endsWith("/api/v1/users/avatar"));
  await page.locator("#saveAvatar").click();
  expect((await saved).ok()).toBe(true);
  await expect(page.locator("#avatarError")).toBeEmpty();
  await expect(page.locator("#accountAvatar")).toBeHidden();
  await expect(page.locator("#accountName")).toHaveText(username);

  // Rendered again from the server, so the check shows what was saved.
  await page.locator("#allCompetitionsNavClick").click();
  await page.locator("#payoutsNavClick").click();
  await expect(picked).toHaveValue("");
});
