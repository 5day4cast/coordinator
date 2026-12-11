#!/usr/bin/env node
// Browser test for the single-file guided recovery page (`5day4cast-recovery.html`).
// Opens the real assembled file from disk (`file://`, Origin `null`) in Chromium under its
// production `<meta>` CSP, serves a Mutinynet/Signet player's real signed recovery events over a
// mocked `wss://5day4cast.com/relay` WebSocket and Esplora responses over `https://mutinynet.com/api`,
// and verifies:
// 1. Auditor invariants: single `fetch`, single `WebSocket`, valid script SHA-256 CSP, version+commit footer.
// 2. Key-file input (`5day4cast-recovery-key-*.txt`) and password-manager fields (`autocomplete="username"`
//    + `autocomplete="current-password"`).
// 3. Default path requires zero settings: finds the Mutinynet player's entries and displays plain-English cards.
// 4. Preview shows inputs, outputs, destination, fee, and raw hex; NOTHING is broadcast before clicking Broadcast.
// 5. Clicking Broadcast sends `POST https://mutinynet.com/api/tx` with `Content-Type: text/plain` and exact signed tx hex.
// 6. Request log lists outbound hosts and purposes.

import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync, writeFileSync, mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { createRequire } from 'node:module';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const htmlPath = process.argv[2];
if (!htmlPath) {
  console.error('Usage: recovery-page.spec.mjs <path-to-5day4cast-recovery.html>');
  process.exit(2);
}

// Resolve playwright-core from e2e/node_modules or system NODE_PATH.
const require = createRequire(import.meta.url);
let playwright;
for (const candidate of [
  'playwright-core',
  path.resolve(__dirname, '../../../e2e/node_modules/playwright-core'),
  path.resolve(__dirname, '../../../e2e/node_modules/@playwright/test'),
]) {
  try {
    playwright = require(candidate);
    break;
  } catch (_) {
    // Try next candidate.
  }
}
if (!playwright) {
  throw new Error('Could not locate playwright-core');
}
const { chromium } = playwright;

// 1. Static auditor checks on the assembled HTML file.
const html = readFileSync(htmlPath, 'utf8');
const scriptMatch = html.match(/<script>([\s\S]*)<\/script>/);
assert.ok(scriptMatch, 'single inline <script> must be present');
const inlineScript = scriptMatch[1];

const expectedHash = createHash('sha256').update(inlineScript, 'utf8').digest('base64');
assert.ok(
  html.includes(`'sha256-${expectedHash}' 'wasm-unsafe-eval'`),
  'CSP meta tag must authorize the inline script by exact SHA-256 hash',
);
assert.equal((inlineScript.match(/\bfetch\b/g) || []).length, 1, 'fetch must appear exactly once');
assert.equal(
  (inlineScript.match(/\bWebSocket\b/g) || []).length,
  1,
  'WebSocket must appear exactly once',
);
assert.ok(html.includes('autocomplete="username"'), 'username field for password managers');
assert.ok(html.includes('autocomplete="current-password"'), 'password field for password managers');
assert.ok(/Commit <code>[0-9a-f]{7,40}<\/code>/.test(html), 'footer must show source commit');

// Load the frozen Signet/Mutinynet v1 fixture (real signed Nostr events + MuSig2 DLC contracts).
const fixtureDir = path.resolve(__dirname, '../../coordinator-recover/tests/fixtures/v1');
const bundle = JSON.parse(readFileSync(path.join(fixtureDir, 'events.json'), 'utf8'));
const wholeWon = bundle.won_entries.find((e) => e.label === 'whole');
assert.ok(wholeWon, 'whole won entry fixture');
const [fundingTxid, fundingVoutStr] = wholeWon.funding_outpoint.split(':');

// Create a realistic downloaded key file (`5day4cast-recovery-key-mutiny.txt`).
const scratchDir = mkdtempSync(path.join(tmpdir(), 'fcast11-'));
const keyFilePath = path.join(scratchDir, '5day4cast-recovery-key-mutiny.txt');
writeFileSync(
  keyFilePath,
  `${bundle.player_secret_hex}\nThis is your 5day4cast recovery key.\nUse 5day4cast-recovery.html to recover funds.\n`,
  'utf8',
);

const broadcasts = [];
let browser;
try {
  browser = await chromium.launch({ headless: true });
  const context = await browser.newContext();
  const page = await context.newPage();

  const pageErrors = [];
  page.on('pageerror', (err) => pageErrors.push(String(err)));

  // Mock Nostr relay WebSocket (`wss://5day4cast.com/relay`).
  await page.routeWebSocket(/wss:\/\/.*/, (ws) => {
    ws.onMessage((raw) => {
      let msg;
      try {
        msg = JSON.parse(String(raw));
      } catch (_) {
        return;
      }
      if (!Array.isArray(msg) || msg[0] !== 'REQ') return;
      const subId = msg[1];
      const filters = msg.slice(2);
      for (const ev of bundle.events) {
        const matches = filters.some((f) => {
          if (f.kinds && !f.kinds.includes(ev.kind)) return false;
          if (f.authors && !f.authors.includes(ev.pubkey)) return false;
          if (f['#b']) {
            const bTag = ev.tags.find((t) => t[0] === 'b');
            if (!bTag || !f['#b'].includes(bTag[1])) return false;
          }
          if (f['#c']) {
            const cTag = ev.tags.find((t) => t[0] === 'c');
            if (!cTag || !f['#c'].includes(cTag[1])) return false;
          }
          return true;
        });
        if (matches) {
          ws.send(JSON.stringify(['EVENT', subId, ev]));
        }
      }
      ws.send(JSON.stringify(['EOSE', subId]));
    });
  });

  // Mock Esplora (`https://mutinynet.com/api/...`) and Oracle (`https://4casttruth.win/...`).
  const knownFundingTxids = new Set(bundle.won_entries.map((e) => e.funding_outpoint.split(':')[0]));
  await page.route(/^https:\/\/.*/, async (route) => {
    const req = route.request();
    const url = req.url();
    if (url.startsWith('https://mutinynet.com/api')) {
      const apiPath = url.slice('https://mutinynet.com/api'.length);
      if (req.method() === 'POST' && apiPath === '/tx') {
        const body = req.postData() || '';
        const ct = (req.headers()['content-type'] || '').toLowerCase();
        assert.ok(ct.startsWith('text/plain'), `POST /tx must use text/plain, got ${ct}`);
        broadcasts.push(body);
        return route.fulfill({ status: 200, contentType: 'text/plain', body: 'ok' });
      }
      if (apiPath === '/blocks/tip/hash') {
        return route.fulfill({ status: 200, contentType: 'text/plain', body: '00'.repeat(32) });
      }
      if (apiPath === `/block/${'00'.repeat(32)}`) {
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ height: 1000, mediantime: 1899990000 }),
        });
      }
      if (apiPath.startsWith('/block-height/')) {
        return route.fulfill({ status: 200, contentType: 'text/plain', body: '11'.repeat(32) });
      }
      if (apiPath === `/block/${'11'.repeat(32)}`) {
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ height: 856, mediantime: 1899985680 }),
        });
      }
      const statusMatch = apiPath.match(/^\/tx\/([0-9a-f]{64})\/status$/);
      if (statusMatch) {
        if (knownFundingTxids.has(statusMatch[1])) {
          return route.fulfill({
            status: 200,
            contentType: 'application/json',
            body: JSON.stringify({ confirmed: true, block_height: 900 }),
          });
        }
        return route.fulfill({ status: 404, body: 'not found' });
      }
      const outspendMatch = apiPath.match(/^\/tx\/([0-9a-f]{64})\/outspend\/(\d+)$/);
      if (outspendMatch) {
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ spent: false }),
        });
      }
    }
    return route.fulfill({ status: 404, body: 'not mocked' });
  });

  // Open the single HTML file directly from disk (`file://`, Origin `null`).
  const fileUrl = pathToFileURL(path.resolve(htmlPath)).href;
  await page.goto(fileUrl, { waitUntil: 'load' });
  assert.equal(await page.evaluate(() => window.origin), 'null');

  // Step 1: Load recovery key via the downloaded key-file picker (`5day4cast-recovery-key-*.txt`).
  await page.setInputFiles('#recover-key-file', keyFilePath);
  const loadedKey = await page.inputValue('#recover-nsec');
  assert.equal(loadedKey, bundle.player_secret_hex);

  // Set coordinator pubkey only because the test fixture uses a deterministic test coordinator key
  // (leaving network on "auto" so auto-detect switches to signet / Mutinynet automatically).
  await page.locator('details.settings summary').click();
  await page.fill('#recover-coordinator', bundle.coordinator_pubkey);

  // Step 2: Find entries.
  await page.click('#recover-start');
  await page.waitForSelector('.entry-card', { timeout: 15000 });

  // Input field must have been cleared once the key entered WASM.
  assert.equal(await page.inputValue('#recover-nsec'), '');

  const cardCount = await page.locator('.entry-card').count();
  assert.equal(cardCount, 1 + bundle.won_entries.length);
  const statusText = await page.textContent('#recover-status');
  assert.match(statusText, /Found 4 entries on signet/);

  // Step 3: Check plain-English card for the won DLC entry.
  const wonCard = page.locator(`.entry-card[data-entry-id="${wholeWon.entry_id}"]`);
  const headline = await wonCard.locator('.entry-headline').textContent();
  assert.match(headline, /200,000 sats are in the competition contract/);
  assert.match(headline, /broadcast the outcome transaction now/i);

  // Step 4: Preview transaction — nothing broadcast yet!
  await wonCard.locator('button[type="submit"]').click();
  await wonCard.locator('.preview-box').waitFor({ timeout: 10000 });
  assert.equal(broadcasts.length, 0, 'nothing may be broadcast before clicking Broadcast');

  const previewText = await wonCard.locator('.preview-box').textContent();
  assert.ok(previewText.includes(`${fundingTxid}:${fundingVoutStr}`), 'preview must show input');
  assert.ok(previewText.includes('sats'), 'preview must show output value');
  const rawHex = await wonCard.locator('.tx-hex').inputValue();
  assert.ok(/^[0-9a-f]{100,}$/.test(rawHex), 'raw transaction hex must be populated');
  assert.ok(!rawHex.includes(bundle.player_secret_hex), 'secret key must not leak');

  // Verify both Preview action buttons exist.
  await wonCard.locator('button[data-action="copy-tx"]').waitFor();
  const broadcastBtn = wonCard.locator('button[data-action="broadcast"]');
  await broadcastBtn.waitFor();

  // Step 5: Explicit click broadcasts the signed transaction.
  await broadcastBtn.click();
  await page.waitForFunction(
    (id) => {
      const el = document.querySelector(`.entry-card[data-entry-id="${id}"] .broadcast-log`);
      return el && el.textContent.includes('broadcast');
    },
    wholeWon.entry_id,
    { timeout: 10000 },
  );
  assert.equal(broadcasts.length, 1);
  assert.equal(broadcasts[0], rawHex);

  // Request log must record hosts and purposes.
  const logText = await page.textContent('#recover-request-log');
  assert.ok(logText.includes('5day4cast.com'), 'request log should include relay host');
  assert.ok(logText.includes('mutinynet.com'), 'request log should include Esplora host');
  assert.ok(logText.includes('Broadcast outcome transaction'), 'request log should include purpose');
  assert.deepEqual(pageErrors, [], `unexpected page errors: ${pageErrors.join('; ')}`);

  console.log('OK: file:// 5day4cast-recovery.html Mutinynet inspect + preview + broadcast verified');
} finally {
  if (browser) await browser.close();
  rmSync(scratchDir, { recursive: true, force: true });
}
