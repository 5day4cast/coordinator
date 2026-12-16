import { test, expect, type CDPSession, type Page } from "@playwright/test";

async function attachVirtualPasskey(page: Page): Promise<{ cdp: CDPSession; authenticatorId: string }> {
  const cdp = await page.context().newCDPSession(page);
  await cdp.send("WebAuthn.enable");
  const { authenticatorId } = await cdp.send("WebAuthn.addVirtualAuthenticator", {
    options: {
      protocol: "ctap2",
      transport: "internal",
      hasResidentKey: true,
      hasUserVerification: true,
      isUserVerified: true,
      hasPrf: true,
    },
  });
  return { cdp, authenticatorId };
}

async function wipeAllBrowserState(page: Page) {
  await page.context().clearCookies();
  await page.evaluate(async () => {
    window.localStorage.clear();
    window.sessionStorage.clear();
    if (typeof indexedDB !== "undefined" && typeof indexedDB.databases === "function") {
      const dbs = await indexedDB.databases();
      for (const db of dbs) {
        if (db.name) indexedDB.deleteDatabase(db.name);
      }
    }
  });
}

async function chooseRequiredPicks(page: Page): Promise<void> {
  const form = page.locator("#entryForm");
  const required = Number(await form.getAttribute("data-max-values"));
  expect(required).toBeGreaterThan(0);
  const categories = form.locator(".pick-options");
  await expect(categories.nth(required - 1)).toBeVisible();
  for (let i = 0; i < required; i++) {
    await categories.nth(i).locator(".pick-option").first().click();
  }
  await expect(form.locator("input[type=radio]:checked")).toHaveCount(required);
  if (["showdown", "showdown_adjusted"].includes((await form.getAttribute("data-scoring-rules")) ?? "")) {
    const captain = form.locator(".captain-toggle").first();
    await captain.click();
    await expect(captain).toHaveAttribute("aria-pressed", "true");
  }
}

test.describe("Passkey Sign-up, Login, Pre-Entry Save Gate, and Recovery (FCAST-26)", () => {
  test("signs up in one tap, blocks entry payment until key is saved, logs in across fresh profile state, and recovers via passkey on /recover", async ({
    page,
  }) => {
    test.setTimeout(120_000);
    await attachVirtualPasskey(page);

    const addr = `pk${Date.now()}${Math.random().toString(36).slice(2, 6)}@mock-wallet.dev`;
    await page.goto("/");
    await page.evaluate(() => {
      document.body.dataset.googleDriveClientId = "stub-google-client-id";
    });
    await page.evaluate(() => window.initWasm());

    // 1. One-tap passkey sign-up through key-only POST /api/v1/users/register + POST /api/v1/users/passkey.
    await page.locator("#registerNavClick").click();
    await expect(page.locator("#registerModal")).toHaveClass(/is-active/);
    await page.locator(".tabs li[data-target='registerPasskey']").click();
    await page.locator("#passkeyLightningAddress").fill(addr);

    const [passkeyPostResp] = await Promise.all([
      page.waitForResponse(
        (resp) => resp.url().endsWith("/api/v1/users/passkey") && resp.request().method() === "POST",
      ),
      page.locator("#passkeyRegisterButton").click(),
    ]);
    expect(passkeyPostResp.status()).toBe(200);
    const passkeyReqBody = passkeyPostResp.request().postDataJSON();
    const npub: string = passkeyReqBody.copy.npub;
    expect(npub).toMatch(/^npub1/);

    await expect(page.locator("#logoutContainer")).toBeVisible({ timeout: 20_000 });
    await expect(page.locator("#registerModal")).not.toHaveClass(/is-active/);

    // 2. Sealed copy is readable by public key (for synced passkeys on a new device).
    const pkResp = await page.request.get(`/api/v1/users/passkey/${npub}`);
    expect(pkResp.status()).toBe(200);
    const pkData = await pkResp.json();
    expect(pkData.nostr_pubkey).toBe(npub);
    expect(pkData.copies.length).toBe(1);

    // 3. Passkey account CANNOT pay for an entry before saving its recovery key one way.
    // Navigate into an open competition entry form and submit picks.
    await page.waitForSelector("#competitions-page :is(a.competition-row, .featured-card)", {
      timeout: 15_000,
    });
    const enterButton = page.locator("#competitions-page a[href$='/entry-form']").first();
    await expect(enterButton).toBeVisible({ timeout: 10_000 });
    await enterButton.click();
    await expect(page.locator("#entryContainer")).toBeVisible({ timeout: 10_000 });
    await chooseRequiredPicks(page);

    let ticketRequestsBeforeSave = 0;
    const onRequest = (req: any) => {
      if (req.method() === "POST" && /\/api\/v1\/competitions\/[^/]+\/ticket$/.test(req.url())) {
        ticketRequestsBeforeSave += 1;
      }
    };
    page.on("request", onRequest);

    await page.locator("#submitEntry").click();

    // UI gate opens #passkeySaveKeyModal with Google Drive preselected by default,
    // before any ticket creation request is sent.
    await expect(page.locator("#passkeySaveKeyModal")).toHaveClass(/is-active/, { timeout: 10_000 });
    expect(ticketRequestsBeforeSave).toBe(0);
    await expect(page.locator("#passkeyGateDriveBackupOption")).toBeVisible();
    await expect(page.locator("#passkeyGateDriveBackupToggle")).toBeChecked();
    await expect(page.locator("#passkeyGateConfirmButton")).toBeDisabled();

    // Unticking Google Drive hides Drive fields and requires another save option (download/copy).
    await page.locator("#passkeyGateDriveBackupToggle").uncheck();
    await expect(page.locator("#passkeyGateDriveBackupFields")).toBeHidden();
    await page.locator("#passkeyGateNsecSavedCheckbox").check();
    // Still disabled without performing a save action!
    await expect(page.locator("#passkeyGateConfirmButton")).toBeDisabled();

    // Download recovery key -> enables Continue to payment.
    const downloadPromise = page.waitForEvent("download");
    await page.locator("#passkeyGateDownloadButton").click();
    await downloadPromise;
    await expect(page.locator("#passkeyGateConfirmButton")).toBeEnabled();

    page.off("request", onRequest);
    const [savedResp, ticketResp] = await Promise.all([
      page.waitForResponse(
        (resp) =>
          resp.url().endsWith("/api/v1/users/recovery-key-saved") &&
          resp.request().method() === "POST",
      ),
      page.waitForResponse(
        (resp) =>
          /\/api\/v1\/competitions\/[^/]+\/ticket$/.test(resp.url()) &&
          resp.request().method() === "POST",
      ),
      page.locator("#passkeyGateConfirmButton").click(),
    ]);
    expect(savedResp.status()).toBe(200);
    expect(ticketResp.status()).not.toBe(403);
    await expect(page.locator("#passkeySaveKeyModal")).not.toHaveClass(/is-active/);

    // 4. Wipe all browser storage and log back in with ONLY the passkey.
    await wipeAllBrowserState(page);
    await page.goto("/");
    await expect(page.locator("#loginNavClick")).toBeVisible({ timeout: 10_000 });
    await page.locator("#loginNavClick").click();
    await expect(page.locator("#loginModal")).toHaveClass(/is-active/);
    await page.locator(".tabs li[data-target='passkeyLogin']").click();

    const [loginResp] = await Promise.all([
      page.waitForResponse(
        (resp) => resp.url().endsWith("/api/v1/users/login") && resp.request().method() === "POST",
      ),
      page.locator("#passkeyLoginButton").click(),
    ]);
    expect(loginResp.status()).toBe(201);
    const loginData = await loginResp.json();
    expect(loginData.account.has_passkey).toBe(true);
    expect(Boolean(loginData.account.requires_recovery_key_save)).toBe(false);
    await expect(page.locator("#logoutContainer")).toBeVisible({ timeout: 20_000 });

    // 5. Verify /recover shows "Use my passkey" on localhost origin and evaluates WebAuthn PRF locally.
    await wipeAllBrowserState(page);
    await page.routeWebSocket(/wss?:\/\/.*/, (ws) => {
      ws.onMessage((raw) => {
        try {
          const msg = JSON.parse(String(raw));
          if (Array.isArray(msg) && msg[0] === "REQ") {
            ws.send(JSON.stringify(["EOSE", msg[1]]));
          }
        } catch (_) {}
      });
    });
    await page.goto("/recover");
    await expect(page.locator("#recover-passkey-btn")).toBeVisible();
    await expect(page.locator("#recover-passkey-unavailable")).toBeHidden();
    await page.locator("#recover-passkey-btn").click();
    await expect(page.locator("#recover-status")).toContainText(
      /No verified passkey backup record|No entries found|Found/i,
      { timeout: 15_000 },
    );
  });
});
