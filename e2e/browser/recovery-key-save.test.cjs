const assert = require("node:assert/strict");
const { existsSync, readFileSync } = require("node:fs");
const { createServer } = require("node:http");
const path = require("node:path");
const test = require("node:test");
const playwright = require(process.env.PLAYWRIGHT_CORE || "playwright");

const templates = path.join(__dirname, "../../crates/coordinator/src/templates");
const modalsJs = readFileSync(path.join(templates, "components/modals/modals.js"), "utf8");
const modalsCss = readFileSync(path.join(templates, "components/modals/modals.css"), "utf8");
const satchelJs = readFileSync(path.join(templates, "shared/satchel.js"), "utf8");

const TEST_USERNAME = "alice";
const TEST_NSEC = "nsec1vl029mgpspedva04g90vltkh6fvh240zqtv9k0t9af8935ke9laqsnlfe5";

function fixtureHtml() {
  return `<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <title>Recovery key save test</title>
  <link rel="stylesheet" href="/modals.css">
</head>
<body>
  <div id="registerModal" class="modal is-active">
    <div id="usernameRegisterStep2">
      <div class="recovery-save-group mt-4" data-recovery-save-group="username">
        <div class="recovery-default-slot" data-recovery-default-slot="username"></div>

        <form id="usernamePasswordManagerForm" class="recovery-save-option" data-recovery-save="manager" method="post">
          <p class="recovery-save-heading">1. Save to my password manager</p>
          <div class="recovery-manager-fields">
            <div class="field">
              <label class="label is-small" for="usernameManagerUsername">Password manager entry name</label>
              <div class="control">
                <input class="input is-small" type="text" name="username" id="usernameManagerUsername" autocomplete="username" spellcheck="false">
              </div>
            </div>
            <div class="field">
              <label class="label is-small" for="usernameManagerPassword">Recovery key</label>
              <div class="control">
                <input class="input is-small" type="password" name="password" id="usernameManagerPassword" autocomplete="new-password" spellcheck="false">
              </div>
            </div>
          </div>
          <button type="submit" class="button is-primary is-fullwidth" id="usernameSaveManagerButton">Save to my password manager</button>
        </form>

        <div class="recovery-save-option" data-recovery-save="download">
          <p class="recovery-save-heading">2. Download my recovery key</p>
          <button type="button" class="button is-light is-fullwidth" id="usernameDownloadButton">Download my recovery key</button>
          <p class="help is-warning">Anyone who has this file can take your funds; keep it off shared and synced folders.</p>
        </div>

        <div class="recovery-save-option" data-recovery-save="copy">
          <p class="recovery-save-heading">3. Copy</p>
          <div class="field">
            <label class="label is-small" for="usernameNsecDisplay">Your Recovery Key (nsec)</label>
            <div class="control">
              <input class="input" type="text" id="usernameNsecDisplay" readonly>
            </div>
          </div>
          <button type="button" class="button is-light is-fullwidth mt-2" id="copyUsernameNsec">Copy to clipboard</button>
        </div>

        <p class="help is-success mt-2" id="usernameSaveStatus" aria-live="polite"></p>
      </div>

      <label class="checkbox">
        <input type="checkbox" id="usernameNsecSavedCheckbox">
        I have saved my recovery key
      </label>
      <button type="button" id="usernameRegisterStep2Button" disabled>Complete Registration</button>
    </div>
  </div>
  <script src="/app.js"></script>
</body>
</html>`;
}

function appScript() {
  return `(() => {
    window.__storedCredentials = [];
    if (navigator.credentials && typeof navigator.credentials.store === "function") {
      const origStore = navigator.credentials.store.bind(navigator.credentials);
      navigator.credentials.store = async (cred) => {
        window.__storedCredentials.push({
          type: cred && cred.type,
          id: cred && cred.id,
          password: cred && cred.password,
          name: cred && cred.name,
        });
        return origStore(cred);
      };
    }
    const session = { nostrClient: null, wasm: null };
    ${satchelJs}
    ${modalsJs}
    const manager = new AuthManager(window.location.origin, "signet");
    window.authManager = manager;
    manager.attachEventListeners();
    manager.pendingRegistration = { username: ${JSON.stringify(TEST_USERNAME)} };
    populateRecoveryKeyControls("username", "usernameNsecDisplay", ${JSON.stringify(TEST_USERNAME)}, ${JSON.stringify(TEST_NSEC)});
    manager.updateStep2CompleteButton();
  })();`;
}

async function startServer() {
  const receivedRequests = [];
  const server = createServer(async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const body = Buffer.concat(chunks).toString("utf8");
    receivedRequests.push({ method: req.method, url: req.url, body });

    if (req.url === "/modals.css") {
      res.setHeader("Content-Type", "text/css");
      return res.end(modalsCss);
    }
    if (req.url === "/app.js") {
      res.setHeader("Content-Type", "text/javascript");
      return res.end(appScript());
    }
    res.setHeader("Content-Type", "text/html");
    res.end(fixtureHtml());
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  return {
    server,
    origin: `http://127.0.0.1:${server.address().port}`,
    receivedRequests,
  };
}

async function runRecoverySaveChecks(browserName, browserType) {
  const { server, origin, receivedRequests } = await startServer();
  const launchOpts = { headless: true };
  if (browserName === "chromium" && process.env.CHROMIUM_EXECUTABLE) {
    launchOpts.executablePath = process.env.CHROMIUM_EXECUTABLE;
  }
  const browser = await browserType.launch(launchOpts);
  try {
    const context = await browser.newContext({ acceptDownloads: true });
    const page = await context.newPage();
    const pageErrors = [];
    const leakedUrls = [];
    page.on("pageerror", (e) => pageErrors.push(String(e)));
    page.on("request", (req) => {
      const postData = req.postData() || "";
      if (req.url().includes(TEST_NSEC) || postData.includes(TEST_NSEC)) {
        leakedUrls.push(req.url());
      }
    });

    await page.goto(origin);

    // Order of the three save methods and extensible default slot.
    const order = await page
      .locator("[data-recovery-save-group='username'] [data-recovery-save]")
      .evaluateAll((els) => els.map((el) => el.getAttribute("data-recovery-save")));
    assert.deepEqual(order, ["manager", "download", "copy"]);
    assert.equal(await page.locator("[data-recovery-default-slot='username']").count(), 1);

    // Password manager form fields and attributes.
    const formCheck = await page.evaluate(() => {
      const form = document.getElementById("usernamePasswordManagerForm");
      const user = document.getElementById("usernameManagerUsername");
      const pass = document.getElementById("usernameManagerPassword");
      return {
        hasActionAttr: form.hasAttribute("action"),
        userType: user.type,
        userAutocomplete: user.getAttribute("autocomplete"),
        userValue: user.value,
        userReadOnly: user.readOnly,
        passType: pass.type,
        passAutocomplete: pass.getAttribute("autocomplete"),
        passValue: pass.value,
        passReadOnly: pass.readOnly,
      };
    });
    assert.equal(formCheck.hasActionAttr, false);
    assert.equal(formCheck.userType, "text");
    assert.equal(formCheck.userAutocomplete, "username");
    assert.equal(formCheck.userValue, `${TEST_USERNAME} recovery key`);
    assert.equal(formCheck.userReadOnly, false);
    assert.equal(formCheck.passType, "password");
    assert.equal(formCheck.passAutocomplete, "new-password");
    assert.equal(formCheck.passValue, TEST_NSEC);
    assert.equal(formCheck.passReadOnly, false);

    // Checkbox alone cannot enable Complete Registration.
    assert.equal(await page.locator("#usernameRegisterStep2Button").isDisabled(), true);
    await page.locator("#usernameNsecSavedCheckbox").check();
    assert.equal(await page.locator("#usernameRegisterStep2Button").isDisabled(), true);
    await page.locator("#usernameNsecSavedCheckbox").uncheck();

    // Submitting password manager form fires no network request, calls PasswordCredential
    // on Chromium, and still keeps Complete Registration disabled until checkbox is ticked.
    await page.locator("#usernameSaveManagerButton").click();
    await page.waitForFunction(() =>
      document.getElementById("usernameSaveStatus").textContent.includes("alice recovery key"),
    );
    assert.equal(await page.locator("#usernameRegisterStep2Button").isDisabled(), true);

    const stored = await page.evaluate(() => window.__storedCredentials);
    if (browserName === "chromium") {
      assert.equal(stored.length, 1);
      assert.equal(stored[0].type, "password");
      assert.equal(stored[0].id, `${TEST_USERNAME} recovery key`);
      assert.equal(stored[0].password, TEST_NSEC);
    }

    // Download creates 5day4cast-recovery-key-alice.txt with nsec on line 1 + 2 lines.
    const [download] = await Promise.all([
      page.waitForEvent("download"),
      page.locator("#usernameDownloadButton").click(),
    ]);
    assert.equal(download.suggestedFilename(), `5day4cast-recovery-key-${TEST_USERNAME}.txt`);
    const dlPath = await download.path();
    assert.ok(dlPath);
    const lines = readFileSync(dlPath, "utf8").trimEnd().split("\n");
    assert.equal(lines.length, 3);
    assert.equal(lines[0], TEST_NSEC);
    assert.match(lines[1], /5day4cast recovery key/i);
    assert.match(lines[2], /5day4cast\.com\/recover/);

    // Now ticking the checkbox enables Complete Registration.
    await page.locator("#usernameNsecSavedCheckbox").check();
    assert.equal(await page.locator("#usernameRegisterStep2Button").isDisabled(), false);

    // Zero outbound requests ever carried the nsec.
    assert.deepEqual(leakedUrls, []);
    for (const req of receivedRequests) {
      assert.equal(req.url.includes(TEST_NSEC), false);
      assert.equal(req.body.includes(TEST_NSEC), false);
    }
    assert.deepEqual(pageErrors, []);
    await context.close();
  } finally {
    await browser.close();
    await new Promise((resolve) => server.close(resolve));
  }
}

test("recovery key save controls work in Chromium", async () => {
  await runRecoverySaveChecks("chromium", playwright.chromium);
});

const hasFirefox =
  Boolean(playwright.firefox) &&
  existsSync(playwright.firefox.executablePath());

test(
  "recovery key save controls work in Firefox",
  { skip: !hasFirefox && !process.env.REQUIRE_FIREFOX },
  async () => {
    await runRecoverySaveChecks("firefox", playwright.firefox);
  },
);
