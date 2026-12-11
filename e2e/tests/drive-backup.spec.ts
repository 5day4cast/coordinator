import { test, expect } from "@playwright/test";
import { finishUsernameSignup } from "./signup";

function uniqueUsername(): string {
  return `drv${Date.now()}${Math.random().toString(36).slice(2, 6)}`;
}

function extractBackupJsonFromMultipart(body: string): Record<string, unknown> {
  const parts = body
    .split(/--fdc-[0-9a-f]+(?:--)?(?:\r?\n|$)/)
    .filter((p) => p.trim().length > 0);
  // Part 0 is Drive file metadata; part 1 is the encrypted backup JSON payload.
  const payloadPart = parts[1] || "";
  const splitIdx = payloadPart.indexOf("\r\n\r\n");
  const rawJson = (splitIdx >= 0 ? payloadPart.slice(splitIdx + 4) : payloadPart).trim();
  return JSON.parse(rawJson);
}

test.describe("Google Drive Encrypted Recovery Key Backup", () => {
  test("seals key with random salt, refuses weak passphrases, never leaks secrets to coordinator, and unseals on /recover", async ({
    context,
    page,
  }) => {
    test.setTimeout(120_000);
    const username = uniqueUsername();
    const accountPassword = "AccountPass123!";
    const backupPassphrase = "cedar-harbor-compass-849";
    const driveToken = "ya29.stub-google-drive-access-token-987654";

    const coordinatorRequests: Array<{ url: string; headers: Record<string, string>; body: string }> = [];
    const uploadedBackups: Array<{ method: string; rawBody: string; parsed: Record<string, unknown> }> = [];

    page.on("request", (req) => {
      const url = req.url();
      if (url.includes("/api/")) {
        coordinatorRequests.push({
          url,
          headers: req.headers(),
          body: req.postData() || "",
        });
      }
    });

    // Stub Google OAuth redirect & Google Drive REST API on same origin (never hits coordinator).
    await context.route("**/__stub_google_oauth*", async (route) => {
      const reqUrl = new URL(route.request().url());
      expect(reqUrl.searchParams.get("scope")).toBe("https://www.googleapis.com/auth/drive.file");
      expect(reqUrl.searchParams.get("response_type")).toBe("token");
      const redirectUri = reqUrl.searchParams.get("redirect_uri") || "";
      const state = reqUrl.searchParams.get("state") || "";
      await route.fulfill({
        status: 302,
        headers: {
          Location: `${redirectUri}#access_token=${driveToken}&state=${encodeURIComponent(state)}`,
        },
        body: "",
      });
    });

    await context.route("**/__stub_google_drive/drive/v3/files*", async (route) => {
      expect(route.request().headers()["authorization"]).toBe(`Bearer ${driveToken}`);
      const files =
        uploadedBackups.length > 0
          ? [{ id: "stub-drive-file-1", name: "5day4cast recovery key (encrypted).json" }]
          : [];
      await route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({ files }),
      });
    });

    await context.route("**/__stub_google_drive/upload/drive/v3/files**", async (route) => {
      const req = route.request();
      expect(req.headers()["authorization"]).toBe(`Bearer ${driveToken}`);
      const rawBody = req.postData() || "";
      const parsed = extractBackupJsonFromMultipart(rawBody);
      uploadedBackups.push({ method: req.method(), rawBody, parsed });
      await route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({ id: "stub-drive-file-1" }),
      });
    });

    await page.goto("/");
    await page.evaluate(() => {
      document.body.dataset.googleDriveClientId = "stub-google-client-id";
      document.body.dataset.googleDriveOauthUrl = `${window.location.origin}/__stub_google_oauth`;
      document.body.dataset.googleDriveApiUrl = `${window.location.origin}/__stub_google_drive`;
    });
    await page.evaluate(() => window.initWasm());

    // Step 1: start signup
    await page.locator("#registerNavClick").click();
    await expect(page.locator("#registerModal")).toHaveClass(/is-active/);
    await page.locator(".tabs li[data-target='registerUsername']").click();
    await page.locator("#registerUsernameInput").fill(username);
    await page.locator("#registerPassword").fill(accountPassword);
    await page.locator("#registerPasswordConfirm").fill(accountPassword);
    await page.locator("#registerLightningAddress").fill(`${username}@mock-wallet.dev`);
    await page.locator("#usernameRegisterStep1Button").click();

    await expect(page.locator("#usernameNsecDisplay")).toHaveValue(/^nsec1/, { timeout: 15000 });
    const nsec = await page.locator("#usernameNsecDisplay").inputValue();

    // Google Drive backup option is visible and ticked by default.
    await expect(page.locator("#usernameDriveBackupOption")).toBeVisible();
    await expect(page.locator("#usernameDriveBackupToggle")).toBeChecked();

    // Weak passphrase is refused before any Drive request.
    await page.locator("#usernameDrivePassphrase").fill("password12345!");
    await page.locator("#usernameDrivePassphraseConfirm").fill("password12345!");
    await page.locator("#usernameDriveBackupButton").click();
    await expect(page.locator("#usernameDriveBackupError")).toContainText(/too common/i);
    expect(uploadedBackups.length).toBe(0);

    // Strong passphrase seals inside WASM (N=2^20, r=2, p=1) and writes to stubbed Drive API.
    await page.locator("#usernameDrivePassphrase").fill(backupPassphrase);
    await page.locator("#usernameDrivePassphraseConfirm").fill(backupPassphrase);
    await page.locator("#usernameDriveBackupButton").click();
    await expect(page.locator("#usernameSaveStatus")).toContainText(
      "5day4cast recovery key (encrypted).json",
      { timeout: 30_000 },
    );
    expect(uploadedBackups.length).toBe(1);
    expect(uploadedBackups[0].method).toBe("POST");

    await page.locator("#usernameNsecSavedCheckbox").check();
    await finishUsernameSignup(page);

    // Open Wallet -> Show my recovery key and write a second backup under the SAME passphrase.
    await page.locator("#payoutsNavClick").click();
    await expect(page.locator("#showRecoveryKeyButton")).toBeVisible({ timeout: 10000 });
    await page.locator("#showRecoveryKeyButton").click();
    await page.locator("#showRecoveryKeyPassword").fill(accountPassword);
    await page.locator("#showRecoveryKeySubmit").click();
    await expect(page.locator("#showRecoveryKeyStep2")).toBeVisible({ timeout: 15000 });

    await page.locator("#revealDrivePassphrase").fill(backupPassphrase);
    await page.locator("#revealDrivePassphraseConfirm").fill(backupPassphrase);
    await page.locator("#revealDriveBackupButton").click();
    await expect(page.locator("#revealSaveStatus")).toContainText(
      "5day4cast recovery key (encrypted).json",
      { timeout: 30_000 },
    );
    expect(uploadedBackups.length).toBe(2);
    expect(uploadedBackups[1].method).toBe("PATCH");

    // Two backups of one key under one passphrase must differ (fresh random salt & nonce).
    const b1 = uploadedBackups[0].parsed;
    const b2 = uploadedBackups[1].parsed;
    expect(b1.v).toBe(1);
    expect(b1.log_n).toBe(20);
    expect(b1.npub).toBe(b2.npub);
    expect(b1.salt).not.toBe(b2.salt);
    expect(b1.nonce).not.toBe(b2.nonce);
    expect(b1.ciphertext).not.toBe(b2.ciphertext);
    expect(uploadedBackups[0].rawBody).not.toContain(username);
    expect(uploadedBackups[0].rawBody).not.toContain(nsec);
    expect(uploadedBackups[0].rawBody).not.toContain(backupPassphrase);
    expect(uploadedBackups[0].rawBody).not.toContain("appDataFolder");

    // Zero coordinator API requests may carry the Drive token, backup passphrase, or nsec.
    expect(coordinatorRequests.length).toBeGreaterThan(0);
    for (const req of coordinatorRequests) {
      const serialized = `${req.url}\n${JSON.stringify(req.headers)}\n${req.body}`;
      expect(serialized).not.toContain(driveToken);
      expect(serialized).not.toContain(backupPassphrase);
      expect(serialized).not.toContain(nsec);
    }

    // Verify /recover unseals the real WASM-sealed N=2^20 Drive backup with the passphrase.
    const recoverPage = await context.newPage();
    await recoverPage.routeWebSocket(/wss?:\/\/.*/, (ws) => {
      ws.onMessage((raw) => {
        try {
          const msg = JSON.parse(String(raw));
          if (Array.isArray(msg) && msg[0] === "REQ") {
            ws.send(JSON.stringify(["EOSE", msg[1]]));
          }
        } catch (_) {}
      });
    });
    await recoverPage.route(/^https:\/\/(mempool\.space|mutinynet\.com)\/api\/.*/, async (route) => {
      const url = route.request().url();
      if (url.endsWith("/blocks/tip/hash")) {
        return route.fulfill({ status: 200, contentType: "text/plain", body: "00".repeat(32) });
      }
      if (url.includes("/block/")) {
        return route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify({ height: 100, mediantime: 1_899_990_000 }),
        });
      }
      if (url.includes("/block-height/")) {
        return route.fulfill({ status: 200, contentType: "text/plain", body: "11".repeat(32) });
      }
      return route.fulfill({ status: 404, body: "not found" });
    });

    await recoverPage.goto("/recover");
    await recoverPage.locator("#recover-drive-file").setInputFiles({
      name: "5day4cast recovery key (encrypted).json",
      mimeType: "application/json",
      buffer: Buffer.from(JSON.stringify(b1), "utf8"),
    });
    await expect(recoverPage.locator("#recover-drive-passphrase-wrap")).toBeVisible();

    // Wrong passphrase fails cleanly inside recovery WASM.
    await recoverPage.locator("#recover-drive-passphrase").fill("wrong-passphrase-1234");
    await recoverPage.locator("#recover-start").click();
    await expect(recoverPage.locator("#recover-status")).toContainText(/wrong backup passphrase/i, {
      timeout: 30_000,
    });

    // Right passphrase unseals cleanly inside recovery WASM (advances past unseal step).
    await recoverPage.locator("#recover-drive-passphrase").fill(backupPassphrase);
    await recoverPage.locator("#recover-start").click();
    await expect(recoverPage.locator("#recover-status")).not.toContainText(/wrong backup passphrase/i);
    await expect(recoverPage.locator("#recover-status")).toContainText(/No entries found|Found/i, {
      timeout: 30_000,
    });
    await recoverPage.close();
  });
});
