import { test, expect, Page } from "@playwright/test";
import { finishUsernameSignup } from "./signup";

function uniqueUsername(): string {
  return `user${Date.now()}${Math.random().toString(36).slice(2, 6)}`;
}

async function registerWithUsername(
  page: Page,
  username: string,
  password: string,
): Promise<string> {
  await page.goto("/");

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

  const nsec = await page.locator("#usernameNsecDisplay").inputValue();

  await page.locator("#copyUsernameNsec").click();
  await page.locator("#usernameNsecSavedCheckbox").check();

  await finishUsernameSignup(page);

  return nsec;
}

async function loginWithUsername(
  page: Page,
  username: string,
  password: string,
): Promise<void> {
  await page.goto("/");

  // The wallet loads on demand (normally when a log-in dialog opens).
  await page.evaluate(() => window.initWasm());

  await page.locator("#loginNavClick").click();
  await expect(page.locator("#loginModal")).toHaveClass(/is-active/);

  await page.locator(".tabs li[data-target='usernameLogin']").click();

  await page.locator("#loginUsername").fill(username);
  await page.locator("#loginPassword").fill(password);

  await page.locator("#usernameLoginButton").click();

  await expect(page.locator("#logoutContainer")).toBeVisible({
    timeout: 10000,
  });
}

async function logout(page: Page): Promise<void> {
  await page.locator("#logoutNavClick").click();
  await expect(page.locator("#authButtons")).toBeVisible();
}

test.describe("Username/Password Authentication", () => {
  test.beforeEach(async ({ page }) => {
    page.on("console", (msg) => {
      if (msg.type() === "error" || msg.text().includes("WASM")) {
        console.log(`Browser ${msg.type()}: ${msg.text()}`);
      }
    });
    page.on("pageerror", (error) => {
      console.log(`Page error: ${error.message}`);
    });
  });

  test("registers new user with username/password and shows nsec backup", async ({
    page,
  }) => {
    const username = uniqueUsername();
    const password = "testPassword123!";

    await page.goto("/");

    // The wallet loads on demand (normally when a log-in dialog opens).
    await page.evaluate(() => window.initWasm());

    await page.locator("#registerNavClick").click();
    await expect(page.locator("#registerModal")).toHaveClass(/is-active/);

    await expect(
      page.locator(".tabs li[data-target='registerUsername']"),
    ).toBeVisible();

    await page.locator("#registerUsernameInput").fill(username);
    await page.locator("#registerPassword").fill(password);
    await page.locator("#registerPasswordConfirm").fill(password);
    await page.locator("#registerLightningAddress").fill(`${username}@mock-wallet.dev`);

    await page.locator("#usernameRegisterStep1Button").click();

    await expect(page.locator("#usernameRegisterStep2")).toBeVisible({
      timeout: 15000,
    });
    await expect(page.locator("#usernameNsecDisplay")).toHaveValue(/^nsec1/, {
      timeout: 15000,
    });

    const nsec = await page.locator("#usernameNsecDisplay").inputValue();

    // Verify all three save methods appear in order.
    const saveOrder = await page
      .locator("[data-recovery-save-group='username'] [data-recovery-save]:not(.is-hidden)")
      .evaluateAll((els) => els.map((el) => el.getAttribute("data-recovery-save")));
    expect(saveOrder).toEqual(["manager", "download", "copy"]);

    // Verify password manager form attributes and entry label.
    await expect(page.locator("#usernameManagerUsername")).toHaveAttribute("autocomplete", "username");
    await expect(page.locator("#usernameManagerUsername")).toHaveValue(`${username} recovery key`);
    await expect(page.locator("#usernameManagerPassword")).toHaveAttribute("autocomplete", "new-password");
    await expect(page.locator("#usernameManagerPassword")).toHaveValue(nsec);

    // Checkbox alone cannot enable completion.
    await expect(page.locator("#usernameRegisterStep2Button")).toBeDisabled();
    await page.locator("#usernameNsecSavedCheckbox").check();
    await expect(page.locator("#usernameRegisterStep2Button")).toBeDisabled();
    await page.locator("#usernameNsecSavedCheckbox").uncheck();

    // Track every outbound request to verify the nsec is never transmitted.
    const leakedRequests: string[] = [];
    page.on("request", (req) => {
      const url = req.url();
      const postData = req.postData() || "";
      if (url.includes(nsec) || postData.includes(nsec)) {
        leakedRequests.push(url);
      }
    });

    // Submitting the password manager form stays in the browser and counts as a save action,
    // but still requires the checkbox before registration can complete.
    await page.locator("#usernameSaveManagerButton").click();
    await expect(page.locator("#usernameSaveStatus")).toContainText(`${username} recovery key`);
    await expect(page.locator("#usernameRegisterStep2Button")).toBeDisabled();

    // Downloading produces 5day4cast-recovery-key-<username>.txt with nsec on line 1 + 2 lines.
    const [download] = await Promise.all([
      page.waitForEvent("download"),
      page.locator("#usernameDownloadButton").click(),
    ]);
    expect(download.suggestedFilename()).toBe(`5day4cast-recovery-key-${username}.txt`);
    const downloadPath = await download.path();
    expect(downloadPath).toBeTruthy();
    const { readFileSync } = await import("node:fs");
    const lines = readFileSync(downloadPath!, "utf8").trimEnd().split("\n");
    expect(lines.length).toBe(3);
    expect(lines[0]).toBe(nsec);
    expect(lines[1]).toContain("recovery key");
    expect(lines[2]).toContain("5day4cast.com/recover");

    expect(leakedRequests).toEqual([]);

    // Now ticking the checkbox enables completion.
    await page.locator("#usernameNsecSavedCheckbox").check();
    await expect(page.locator("#usernameRegisterStep2Button")).toBeEnabled();

    await finishUsernameSignup(page);
    await expect(page.locator("#authButtons")).toHaveClass(/is-hidden/);
  });

  test("logs in with username/password after registration", async ({
    page,
  }) => {
    const username = uniqueUsername();
    const password = "testPassword123!";

    await registerWithUsername(page, username, password);

    await logout(page);

    await loginWithUsername(page, username, password);

    await expect(page.locator("#logoutContainer")).toBeVisible();
  });

  test("a login lasts across reloads and tabs until logout", async ({
    page,
    context,
  }) => {
    const username = uniqueUsername();
    await registerWithUsername(page, username, "testPassword123!");

    await page.reload();
    await expect(page.locator("#logoutContainer")).toBeVisible({ timeout: 10000 });

    const tab = await context.newPage();
    await tab.goto("/entries");
    await expect(tab.locator("#logoutContainer")).toBeVisible({ timeout: 10000 });
    await expect(tab.locator(".sign-in-required")).toHaveCount(0, { timeout: 10000 });
    await expect(tab.locator("#loginModal")).not.toHaveClass(/is-active/);

    // Logging out in one tab logs out the others and is not undone by a reload.
    await logout(page);
    await expect(tab.locator("#authButtons")).toBeVisible({ timeout: 10000 });
    // Logging out leaves the account page, so come back to it after the reload.
    await tab.reload();
    await expect(tab.locator("#authButtons")).toBeVisible();
    await tab.goto("/entries");
    await expect(tab.locator(".sign-in-required")).toBeVisible();
    await expect(tab.locator("#logoutContainer")).toBeHidden();
  });

  test("rejects login with wrong password", async ({ page }) => {
    const username = uniqueUsername();
    const password = "correctPassword123!";
    const wrongPassword = "wrongPassword456!";

    await registerWithUsername(page, username, password);

    await logout(page);

    await page.goto("/");
    // The wallet loads on demand (normally when a log-in dialog opens).
    await page.evaluate(() => window.initWasm());

    await page.locator("#loginNavClick").click();
    await page.locator(".tabs li[data-target='usernameLogin']").click();
    await page.locator("#loginUsername").fill(username);
    await page.locator("#loginPassword").fill(wrongPassword);
    await page.locator("#usernameLoginButton").click();

    await expect(page.locator("#usernameLoginError")).toContainText(
      /invalid|password/i,
      { timeout: 5000 },
    );

    await expect(page.locator("#logoutContainer")).not.toBeVisible();
  });

  test("duplicate username registration is rejected without replacing the account", async ({
    page,
  }) => {
    // Registration and both login attempts each derive a key in the browser.
    test.setTimeout(120_000);
    const username = uniqueUsername();
    const password = "testPassword123!";
    const differentPassword = "DifferentPass456!";

    await registerWithUsername(page, username, password);

    await logout(page);

    await page.locator("#registerNavClick").click();
    await page.locator(".tabs li[data-target='registerUsername']").click();
    await page.locator("#registerUsernameInput").fill(username);
    await page.locator("#registerPassword").fill(differentPassword);
    await page.locator("#registerPasswordConfirm").fill(differentPassword);
    await page.locator("#registerLightningAddress").fill(`${username}@mock-wallet.dev`);
    await page.locator("#usernameRegisterStep1Button").click();

    await expect(page.locator("#usernameNsecDisplay")).toHaveValue(/^nsec1/, {
      timeout: 15000,
    });
    await page.locator("#copyUsernameNsec").click();
    await page.locator("#usernameNsecSavedCheckbox").check();
    await page.locator("#usernameRegisterStep2Button").click();

    await expect(page.locator("#usernameRegisterStep2Error")).toHaveText(
      "Username is already taken",
    );
    await expect(page.locator("#usernameRegisterStep2")).toBeVisible();
    await expect(page.locator("#usernameRegisterStep3")).toBeHidden();
    await expect(page.locator("#logoutContainer")).toBeHidden();

    await page.locator("#closeResisterModal").click();

    await page.locator("#loginNavClick").click();
    await page.locator(".tabs li[data-target='usernameLogin']").click();
    await page.locator("#loginUsername").fill(username);
    await page.locator("#loginPassword").fill(differentPassword);
    await page.locator("#usernameLoginButton").click();

    await expect(page.locator("#usernameLoginError")).toContainText(
      /invalid|failed|password/i,
      { timeout: 10000 },
    );

    await page.locator("#loginPassword").fill(password);
    await page.locator("#usernameLoginButton").click();
    await expect(page.locator("#logoutContainer")).toBeVisible({
      timeout: 10000,
    });
  });

  test("forgot password flow with nsec challenge signing", async ({ page }) => {
    const username = uniqueUsername();
    const password = "oldPassword123!";
    const newPassword = "newPassword456!";

    const nsec = await registerWithUsername(page, username, password);
    expect(nsec).toMatch(/^nsec1/);

    await logout(page);

    await page.locator("#loginNavClick").click();
    await expect(page.locator("#loginModal")).toHaveClass(/is-active/);

    await page.locator("#forgotPasswordLink").click();

    await expect(page.locator("#forgotPasswordModal")).toHaveClass(/is-active/);

    await page.locator("#forgotUsername").fill(username);
    await page.locator("#forgotStep1Button").click();

    await expect(page.locator("#forgotStep2")).toBeVisible({ timeout: 5000 });

    await page.locator("#forgotNsec").fill(nsec);
    await page.locator("#forgotStep2Button").click();

    await expect(page.locator("#forgotStep3")).toBeVisible({ timeout: 5000 });

    await page.locator("#forgotNewPassword").fill(newPassword);
    await page.locator("#forgotNewPasswordConfirm").fill(newPassword);
    await page.locator("#forgotStep3Button").click();

    await expect(page.locator("#forgotPasswordModal")).not.toHaveClass(
      /is-active/,
    );
    await expect(page.locator("#loginModal")).toHaveClass(/is-active/);

    await page.locator("#closeLoginModal").click();
    await loginWithUsername(page, username, newPassword);

    await expect(page.locator("#logoutContainer")).toBeVisible();
  });

  test("username user can access protected routes (entries, payouts)", async ({
    page,
  }) => {
    const username = uniqueUsername();
    const password = "testPassword123!";

    await registerWithUsername(page, username, password);

    await page.locator("#allEntriesNavClick").click();
    await expect(page.locator("#allEntries")).toBeVisible({ timeout: 10000 });

    await page.locator("#payoutsNavClick").click();
    await expect(page.locator("#payouts")).toBeVisible({ timeout: 10000 });

    await page.locator("#allCompetitionsNavClick").click();
    await expect(page.locator("#competitions-page")).toBeVisible({
      timeout: 10000,
    });
  });

  test("extension login still works", async ({ page }) => {
    await page.goto("/");

    // The wallet loads on demand (normally when a log-in dialog opens).
    await page.evaluate(() => window.initWasm());

    await page.locator("#loginNavClick").click();
    await expect(page.locator("#loginModal")).toHaveClass(/is-active/);

    await expect(
      page.locator(".tabs li[data-target='extensionLogin']"),
    ).toBeVisible();

    await page.locator(".tabs li[data-target='extensionLogin']").click();

    await expect(page.locator("#extensionLogin")).toBeVisible();

    await expect(page.locator("#extensionLoginButton")).toBeVisible();
  });

  test("username-registered user can login with same nsec (extension upgrade)", async ({
    page,
  }) => {
    const username = uniqueUsername();
    const password = "testPassword123!";

    const nsec = await registerWithUsername(page, username, password);
    expect(nsec).toMatch(/^nsec1/);

    await logout(page);

    await page.goto("/");

    // The page keeps its signer out of reach of other scripts, so this test
    // loads the WASM package itself and signs with the recovered nsec.
    const loginSuccess = await page.evaluate(async (nsec) => {
      try {
        const version = document.body.dataset.wasmVersion;
        const wasm = await import(`/ui/pkg/coordinator_wasm.js?v=${version}`);
        await wasm.default({ module_or_path: `/ui/pkg/coordinator_wasm_bg.wasm?v=${version}` });
        const client = new wasm.NostrClientWrapper();
        await client.initialize(wasm.SignerType.PrivateKey, nsec);

        const apiBase = document.body.dataset.apiBase;
        const url = `${apiBase}/api/v1/users/login`;
        const response = await fetch(url, {
          method: "POST",
          headers: { Authorization: await client.getAuthHeader(url, "POST", null) },
        });

        if (!response.ok) {
          return { success: false, status: response.status };
        }

        const data = await response.json();
        return {
          success: true,
          hasEncryptedKey: !!data.encrypted_bitcoin_private_key,
          hasNetwork: !!data.network,
        };
      } catch (error) {
        return { success: false, error: error.message };
      }
    }, nsec);

    expect(loginSuccess.success).toBe(true);
    expect(loginSuccess.hasEncryptedKey).toBe(true);
    expect(loginSuccess.hasNetwork).toBe(true);
  });

  test("password validation rejects weak passwords", async ({ page }) => {
    const username = uniqueUsername();
    const weakPassword = "short";

    await page.goto("/");
    // The wallet loads on demand (normally when a log-in dialog opens).
    await page.evaluate(() => window.initWasm());

    await page.locator("#registerNavClick").click();
    await page.locator(".tabs li[data-target='registerUsername']").click();

    await page.locator("#registerUsernameInput").fill(username);
    await page.locator("#registerPassword").fill(weakPassword);
    await page.locator("#registerPasswordConfirm").fill(weakPassword);
    await page.locator("#registerLightningAddress").fill(`${username}@mock-wallet.dev`);
    await page.locator("#usernameRegisterStep1Button").click();

    await expect(page.locator("#usernameRegisterError")).toContainText(
      /10 characters/i,
      { timeout: 5000 },
    );

    await expect(page.locator("#usernameRegisterStep2")).not.toBeVisible();
  });

  test("password validation rejects mismatched passwords", async ({ page }) => {
    const username = uniqueUsername();
    const password1 = "testPassword123!";
    const password2 = "differentPassword456!";

    await page.goto("/");
    // The wallet loads on demand (normally when a log-in dialog opens).
    await page.evaluate(() => window.initWasm());

    await page.locator("#registerNavClick").click();
    await page.locator(".tabs li[data-target='registerUsername']").click();

    await page.locator("#registerUsernameInput").fill(username);
    await page.locator("#registerPassword").fill(password1);
    await page.locator("#registerPasswordConfirm").fill(password2);
    await page.locator("#registerLightningAddress").fill(`${username}@mock-wallet.dev`);
    await page.locator("#usernameRegisterStep1Button").click();

    await expect(page.locator("#usernameRegisterError")).toContainText(
      /do not match/i,
      { timeout: 5000 },
    );

    await expect(page.locator("#usernameRegisterStep2")).not.toBeVisible();
  });

  // The server asks the address's provider for an invoice before saving it; the mock's
  // `wrong-network` user answers with an invoice for another network.
  test("an address that cannot be paid on this network is refused at sign-up", async ({ page }) => {
    const username = uniqueUsername();
    const password = "testPassword123!";

    await page.goto("/");
    // The wallet loads on demand (normally when a log-in dialog opens).
    await page.evaluate(() => window.initWasm());

    await page.locator("#registerNavClick").click();
    await page.locator(".tabs li[data-target='registerUsername']").click();

    await page.locator("#registerUsernameInput").fill(username);
    await page.locator("#registerPassword").fill(password);
    await page.locator("#registerPasswordConfirm").fill(password);
    await page.locator("#registerLightningAddress").fill("wrong-network@mock-wallet.dev");
    await page.locator("#usernameRegisterStep1Button").click();

    await expect(page.locator("#usernameNsecDisplay")).toHaveValue(/^nsec1/, {
      timeout: 15000,
    });
    await page.locator("#copyUsernameNsec").click();
    await page.locator("#usernameNsecSavedCheckbox").check();
    await page.locator("#usernameRegisterStep2Button").click();

    await expect(page.locator("#usernameRegisterStep2Error")).toContainText(
      /different Bitcoin network/i,
      { timeout: 15000 },
    );
    await expect(page.locator("#logoutContainer")).not.toBeVisible();
  });

  test("username validation rejects invalid usernames", async ({ page }) => {
    const password = "testPassword123!";

    await page.goto("/");
    // The wallet loads on demand (normally when a log-in dialog opens).
    await page.evaluate(() => window.initWasm());

    await page.locator("#registerNavClick").click();
    await page.locator(".tabs li[data-target='registerUsername']").click();

    // Test too short
    await page.locator("#registerUsernameInput").fill("ab");
    await page.locator("#registerPassword").fill(password);
    await page.locator("#registerPasswordConfirm").fill(password);
    await page.locator("#registerLightningAddress").fill("ab@mock-wallet.dev");
    await page.locator("#usernameRegisterStep1Button").click();

    await expect(page.locator("#usernameRegisterError")).toContainText(
      /at least 3 characters/i,
      { timeout: 5000 },
    );

    // Test starts with number
    await page.locator("#registerUsernameInput").fill("123user");
    await page.locator("#usernameRegisterStep1Button").click();

    await expect(page.locator("#usernameRegisterError")).toContainText(
      /start with a letter/i,
      { timeout: 5000 },
    );
  });

  test("tab switching works correctly in login modal", async ({ page }) => {
    await page.goto("/");
    // The wallet loads on demand (normally when a log-in dialog opens).
    await page.evaluate(() => window.initWasm());

    await page.locator("#loginNavClick").click();

    await expect(page.locator("#usernameLogin")).toBeVisible();
    await expect(page.locator("#extensionLogin")).not.toBeVisible();

    await page.locator(".tabs li[data-target='extensionLogin']").click();
    await expect(page.locator("#usernameLogin")).not.toBeVisible();
    await expect(page.locator("#extensionLogin")).toBeVisible();

    await page.locator(".tabs li[data-target='usernameLogin']").click();
    await expect(page.locator("#usernameLogin")).toBeVisible();
    await expect(page.locator("#extensionLogin")).not.toBeVisible();
  });

  test("tab switching works correctly in register modal", async ({ page }) => {
    await page.goto("/");
    // The wallet loads on demand (normally when a log-in dialog opens).
    await page.evaluate(() => window.initWasm());

    await page.locator("#registerNavClick").click();

    await expect(page.locator("#registerUsername")).toBeVisible();
    await expect(page.locator("#registerExtension")).not.toBeVisible();

    await page.locator(".tabs li[data-target='registerExtension']").click();
    await expect(page.locator("#registerUsername")).not.toBeVisible();
    await expect(page.locator("#registerExtension")).toBeVisible();

    await page.locator(".tabs li[data-target='registerUsername']").click();
    await expect(page.locator("#registerUsername")).toBeVisible();
    await expect(page.locator("#registerExtension")).not.toBeVisible();
  });

  test("logged-in password account can show its recovery key after re-entering password; wrong password shows nothing and closing clears it", async ({
    page,
  }) => {
    const username = uniqueUsername();
    const password = "testPassword123!";
    const nsec = await registerWithUsername(page, username, password);
    expect(nsec).toMatch(/^nsec1/);

    await page.locator("#payoutsNavClick").click();
    await expect(page.locator("#payouts")).toBeVisible({ timeout: 10000 });
    await expect(page.locator("#showRecoveryKeyButton")).toBeVisible();

    const leakedRequests: string[] = [];
    page.on("request", (req) => {
      const body = req.postData() || "";
      if (body.includes(password) || body.includes(nsec) || req.url().includes(nsec)) {
        leakedRequests.push(req.url());
      }
    });

    await page.locator("#showRecoveryKeyButton").click();
    await expect(page.locator("#showRecoveryKeyModal")).toHaveClass(/is-active/);

    // Wrong password reveals nothing.
    await page.locator("#showRecoveryKeyPassword").fill("WrongPassword99!");
    await page.locator("#showRecoveryKeySubmit").click();
    await expect(page.locator("#showRecoveryKeyError")).toContainText(/invalid password/i, {
      timeout: 10000,
    });
    await expect(page.locator("#showRecoveryKeyStep2")).toBeHidden();
    await expect(page.locator("#revealNsecDisplay")).toHaveValue("");

    // Correct password unseals the exact nsec and populates all three save controls.
    await page.locator("#showRecoveryKeyPassword").fill(password);
    await page.locator("#showRecoveryKeySubmit").click();
    await expect(page.locator("#showRecoveryKeyStep2")).toBeVisible({ timeout: 10000 });
    await expect(page.locator("#revealNsecDisplay")).toHaveValue(nsec);
    await expect(page.locator("#revealManagerUsername")).toHaveValue(`${username} recovery key`);
    await expect(page.locator("#revealManagerPassword")).toHaveValue(nsec);
    await expect(page.locator("#showRecoveryKeyPassword")).toHaveValue("");

    // Closing clears every field.
    await page.locator("#doneShowRecoveryKey").click();
    await expect(page.locator("#showRecoveryKeyModal")).not.toHaveClass(/is-active/);
    await expect(page.locator("#revealNsecDisplay")).toHaveValue("");
    await expect(page.locator("#revealManagerPassword")).toHaveValue("");
    await expect(page.locator("#showRecoveryKeyPassword")).toHaveValue("");
    expect(leakedRequests).toEqual([]);
  });
});
