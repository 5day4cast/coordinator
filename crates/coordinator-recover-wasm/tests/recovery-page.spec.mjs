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
import {
  createCipheriv,
  createDecipheriv,
  createECDH,
  createHash,
  createHmac,
  randomBytes,
  scryptSync,
  timingSafeEqual,
} from 'node:crypto';
import { readFileSync, writeFileSync, mkdtempSync, rmSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { createRequire } from 'node:module';

function hkdfExpandSha256(prk, info, length) {
  const blocks = [];
  let prev = Buffer.alloc(0);
  let counter = 1;
  while (Buffer.concat(blocks).length < length) {
    prev = createHmac('sha256', prk).update(prev).update(info).update(Buffer.from([counter])).digest();
    blocks.push(prev);
    counter += 1;
  }
  return Buffer.concat(blocks).subarray(0, length);
}

function nip44DecryptV2(secretHex, peerXOnlyHex, payloadB64) {
  const raw = Buffer.from(payloadB64, 'base64');
  assert.equal(raw[0], 2, 'expected NIP-44 v2');
  const nonce = raw.subarray(1, 33);
  const ciphertext = raw.subarray(33, raw.length - 32);
  const mac = raw.subarray(raw.length - 32);
  const ecdh = createECDH('secp256k1');
  ecdh.setPrivateKey(Buffer.from(secretHex, 'hex'));
  const sharedX = ecdh.computeSecret(Buffer.concat([Buffer.from([0x02]), Buffer.from(peerXOnlyHex, 'hex')]));
  const convKey = createHmac('sha256', Buffer.from('nip44-v2', 'utf8')).update(sharedX).digest();
  const keys = hkdfExpandSha256(convKey, nonce, 76);
  const chachaKey = keys.subarray(0, 32);
  const chachaNonce = keys.subarray(32, 44);
  const hmacKey = keys.subarray(44, 76);
  const expectedMac = createHmac('sha256', hmacKey).update(nonce).update(ciphertext).digest();
  assert.ok(timingSafeEqual(mac, expectedMac), 'invalid NIP-44 MAC');
  // Node OpenSSL chacha20 IV is 16 bytes: 4-byte little-endian counter (0) || 12-byte nonce.
  const iv = Buffer.concat([Buffer.alloc(4), chachaNonce]);
  const decipher = createDecipheriv('chacha20', chachaKey, iv);
  const padded = Buffer.concat([decipher.update(ciphertext), decipher.final()]);
  const unpaddedLen = padded.readUInt16BE(0);
  return padded.subarray(2, 2 + unpaddedLen).toString('utf8');
}

function xOnlyPubkeyFromSecret(secretHex) {
  const ecdh = createECDH('secp256k1');
  ecdh.setPrivateKey(Buffer.from(secretHex, 'hex'));
  return ecdh.getPublicKey('hex', 'compressed').slice(2);
}

const BECH32_CHARSET = 'qpzry9x8gf2tvdw0s3jn54khce6mua7l';
function bech32Polymod(values) {
  let chk = 1;
  const gen = [0x3b6a57b2, 0x26508e6d, 0x1ea119fa, 0x3d4233dd, 0x2a1462b3];
  for (const v of values) {
    const top = chk >> 25;
    chk = ((chk & 0x1ffffff) << 5) ^ v;
    for (let i = 0; i < 5; i += 1) {
      if ((top >> i) & 1) chk ^= gen[i];
    }
  }
  return chk;
}
function bech32Encode(hrp, bytes) {
  const data = [];
  let acc = 0;
  let bits = 0;
  for (const b of bytes) {
    acc = (acc << 8) | b;
    bits += 8;
    while (bits >= 5) {
      bits -= 5;
      data.push((acc >> bits) & 31);
    }
  }
  if (bits > 0) data.push((acc << (5 - bits)) & 31);
  const hrpExp = [...hrp].map((c) => c.charCodeAt(0) >> 5).concat([0], [...hrp].map((c) => c.charCodeAt(0) & 31));
  const polymod = bech32Polymod(hrpExp.concat(data, [0, 0, 0, 0, 0, 0])) ^ 1;
  const checksum = Array.from({ length: 6 }, (_, i) => (polymod >> (5 * (5 - i))) & 31);
  return `${hrp}1${data.concat(checksum).map((d) => BECH32_CHARSET[d]).join('')}`;
}

function rotl32(v, c) {
  return ((v << c) | (v >>> (32 - c))) >>> 0;
}
function quarterRound(s, a, b, c, d) {
  s[a] = (s[a] + s[b]) >>> 0; s[d] = rotl32(s[d] ^ s[a], 16);
  s[c] = (s[c] + s[d]) >>> 0; s[b] = rotl32(s[b] ^ s[c], 12);
  s[a] = (s[a] + s[b]) >>> 0; s[d] = rotl32(s[d] ^ s[a], 8);
  s[c] = (s[c] + s[d]) >>> 0; s[b] = rotl32(s[b] ^ s[c], 7);
}
function hchacha20(key, nonce16) {
  const s = new Uint32Array(16);
  s[0] = 0x61707865; s[1] = 0x3320646e; s[2] = 0x79622d32; s[3] = 0x6b206574;
  for (let i = 0; i < 8; i += 1) s[4 + i] = key.readUInt32LE(i * 4);
  for (let i = 0; i < 4; i += 1) s[12 + i] = nonce16.readUInt32LE(i * 4);
  for (let i = 0; i < 10; i += 1) {
    quarterRound(s, 0, 4, 8, 12); quarterRound(s, 1, 5, 9, 13);
    quarterRound(s, 2, 6, 10, 14); quarterRound(s, 3, 7, 11, 15);
    quarterRound(s, 0, 5, 10, 15); quarterRound(s, 1, 6, 11, 12);
    quarterRound(s, 2, 7, 8, 13); quarterRound(s, 3, 4, 9, 14);
  }
  const out = Buffer.alloc(32);
  for (let i = 0; i < 4; i += 1) out.writeUInt32LE(s[i], i * 4);
  for (let i = 0; i < 4; i += 1) out.writeUInt32LE(s[12 + i], (4 + i) * 4);
  return out;
}

function sealDriveBackupForTest(secretHex, passphrase, { logN = 12, r = 1, p = 1 } = {}) {
  const sk = Buffer.from(secretHex, 'hex');
  const pkHex = xOnlyPubkeyFromSecret(secretHex);
  const npub = bech32Encode('npub', Buffer.from(pkHex, 'hex'));
  const salt = randomBytes(32);
  const nonce = randomBytes(24);
  const key = scryptSync(Buffer.from(passphrase, 'utf8'), salt, 32, {
    N: 1 << logN,
    r,
    p,
    maxmem: 256 * 1024 * 1024,
  });
  const subkey = hchacha20(key, nonce.subarray(0, 16));
  const chachaNonce = Buffer.concat([Buffer.alloc(4), nonce.subarray(16, 24)]);
  const aad = Buffer.from(`5day4cast/drive-backup/v1|${npub}|scrypt:${logN}:${r}:${p}`, 'utf8');
  const cipher = createCipheriv('chacha20-poly1305', subkey, chachaNonce, { authTagLength: 16 });
  cipher.setAAD(aad);
  const ct = Buffer.concat([cipher.update(sk), cipher.final(), cipher.getAuthTag()]);
  return JSON.stringify({
    v: 1,
    kdf: 'scrypt',
    log_n: logN,
    r,
    p,
    salt: salt.toString('base64'),
    cipher: 'xchacha20poly1305',
    nonce: nonce.toString('base64'),
    ciphertext: ct.toString('base64'),
    npub,
    note: 'Encrypted 5day4cast recovery key (nsec). Open with your backup passphrase at https://5day4cast.com/recover or with 5day4cast-recovery.html.',
  });
}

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
const arkSubmits = [];
const arkFinalizes = [];
const TEST_ARK_SERVER_PK = '02505f234a81fe3af88625ebda259dbaec44c72b181e2f64735f8b8ec8d7cf7377';
const TEST_ARK_DEST =
  'tark1qqellv77udfmr20tun8dvju5vgudpf9vxe8jwhthrkn26fz96pawqfdy8nk05rsmrf8h94j26905e7n6sng8y059z8ykn2j5xcuw4xt846qj6x';
const [escrowTxid, escrowVoutStr] = bundle.escrow_outpoint.split(':');
let arkDigestVersion = 1;
let forceOneDigestMismatch = true;
let browser;
try {
  browser = await chromium.launch({ headless: true });
  const context = await browser.newContext();
  const page = await context.newPage();
  await page.addInitScript((fixedNowMs) => {
    Date.now = () => fixedNowMs;
  }, (bundle.refund_locktime + 60) * 1000);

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
    if (url.startsWith('https://arkd.example')) {
      const apiPath = url.slice('https://arkd.example'.length);
      if (req.method() === 'GET' && apiPath === '/v1/info') {
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({
            signerPubkey: TEST_ARK_SERVER_PK,
            forfeitPubkey: TEST_ARK_SERVER_PK,
            checkpointTapscript: '51',
            dust: '330',
            vtxoMinAmount: '330',
            digest: `digest-v${arkDigestVersion}`,
          }),
        });
      }
      if (req.method() === 'GET' && apiPath.startsWith('/v1/indexer/vtxos')) {
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({
            vtxos: [
              {
                outpoint: { txid: escrowTxid, vout: Number(escrowVoutStr) },
                amount: '50000',
                isSpent: false,
                isUnrolled: false,
                isSwept: false,
                expiresAt: String(bundle.refund_locktime + 86400),
              },
            ],
          }),
        });
      }
      if (req.method() === 'POST' && apiPath === '/v1/tx/submit') {
        const digestHeader = req.headers()['x-digest'] || '';
        if (forceOneDigestMismatch) {
          forceOneDigestMismatch = false;
          arkDigestVersion += 1;
          return route.fulfill({
            status: 400,
            contentType: 'application/json',
            body: JSON.stringify({ code: 9, message: 'DIGEST_MISMATCH (49): invalid digest header' }),
          });
        }
        assert.equal(digestHeader, `digest-v${arkDigestVersion}`, 'retry must send refreshed x-digest');
        const body = JSON.parse(req.postData() || '{}');
        assert.ok(body.signedArkTx && Array.isArray(body.checkpointTxs) && body.checkpointTxs.length === 1);
        arkSubmits.push(body);
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({
            arkTxid: 'aa'.repeat(32),
            finalArkTx: body.signedArkTx,
            signedCheckpointTxs: body.checkpointTxs,
          }),
        });
      }
      if (req.method() === 'POST' && apiPath === '/v1/tx/finalize') {
        assert.equal(req.headers()['x-digest'], `digest-v${arkDigestVersion}`);
        const body = JSON.parse(req.postData() || '{}');
        assert.equal(body.arkTxid, 'aa'.repeat(32));
        assert.ok(Array.isArray(body.finalCheckpointTxs) && body.finalCheckpointTxs.length === 1);
        arkFinalizes.push(body);
        return route.fulfill({ status: 200, contentType: 'application/json', body: '{}' });
      }
    }
    return route.fulfill({ status: 404, body: 'not mocked' });
  });

  // Open the single HTML file directly from disk (`file://`, Origin `null`).
  const fileUrl = pathToFileURL(path.resolve(htmlPath)).href;
  await page.goto(fileUrl, { waitUntil: 'load' });
  assert.equal(await page.evaluate(() => window.origin), 'null');

  // On file://, the page must explain that Nostr extensions do not inject into file:// pages.
  const fileExtNotice = await page.textContent('#recover-extension-status');
  assert.match(fileExtNotice, /file:\/\//i);
  assert.match(fileExtNotice, /hosted/i);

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

  // Step 6: Arkade escrow live refund preview + DIGEST_MISMATCH retry + finalize.
  const escrowCard = page.locator(`.entry-card[data-entry-id="${bundle.escrowed_entry_id}"]`);
  await escrowCard.locator('input[name="ark_destination"]').fill(TEST_ARK_DEST);
  await escrowCard.locator('.ark-refund-form button[type="submit"]').click();
  await escrowCard.locator('.tx-preview').waitFor({ timeout: 10000 });
  assert.equal(arkSubmits.length, 0, 'Arkade refund must not submit before explicit user click');
  assert.equal(arkFinalizes.length, 0);

  await escrowCard.locator('.tx-preview button', { hasText: 'Submit refund to Arkade' }).click();
  await page.waitForFunction(
    (id) => {
      const el = document.querySelector(`.entry-card[data-entry-id="${id}"] .tx-preview .status`);
      return el && el.textContent.includes('Refunded 50,000 sats');
    },
    bundle.escrowed_entry_id,
    { timeout: 10000 },
  );
  assert.equal(arkSubmits.length, 1);
  assert.equal(arkFinalizes.length, 1);

  // Request log must record hosts and purposes.
  const logText = await page.textContent('#recover-request-log');
  assert.ok(logText.includes('5day4cast.com'), 'request log should include relay host');
  assert.ok(logText.includes('mutinynet.com'), 'request log should include Esplora host');
  assert.ok(logText.includes('arkd.example'), 'request log should include Arkade host');
  assert.ok(logText.includes('Broadcast outcome transaction'), 'request log should include purpose');

  // Step 6b: Mirror loaded signed records to two new relays (one accepts all, one refuses with reason).
  const mirroredEvents = [];
  await page.routeWebSocket(/wss:\/\/mirror-(good|picky)\.example\/?/, (ws) => {
    const picky = ws.url().includes('mirror-picky');
    ws.onMessage((raw) => {
      let msg;
      try {
        msg = JSON.parse(String(raw));
      } catch (_) {
        return;
      }
      if (!Array.isArray(msg) || msg[0] !== 'EVENT' || !msg[1]) return;
      const ev = msg[1];
      const dTag = (ev.tags || []).find((t) => t[0] === 'd')?.[1] || '';
      if (picky && dTag.startsWith('competition:')) {
        ws.send(JSON.stringify(['OK', ev.id, false, 'blocked: payload too large']));
      } else {
        if (!picky) mirroredEvents.push(ev);
        ws.send(JSON.stringify(['OK', ev.id, true, '']));
      }
    });
  });

  await page.locator('#recover-mirror-details summary').click();
  await page.fill(
    '#recover-mirror-relays',
    'wss://mirror-good.example\nwss://mirror-picky.example',
  );
  await page.click('#recover-mirror-btn');
  await page.waitForFunction(
    () => {
      const el = document.getElementById('recover-mirror-report');
      return el && el.textContent.includes('mirror-good.example') && el.textContent.includes('blocked: payload too large');
    },
    { timeout: 10000 },
  );
  assert.ok(mirroredEvents.length >= 2, 'mirror-good.example must receive signed recovery events');
  const mirrorReport = await page.textContent('#recover-mirror-report');
  assert.match(mirrorReport, /mirror-good\.example: accepted \d+\/\d+, refused 0/);
  assert.match(mirrorReport, /blocked: payload too large/);

  assert.deepEqual(pageErrors, [], `unexpected page errors: ${pageErrors.join('; ')}`);

  console.log('OK: file:// 5day4cast-recovery.html Mutinynet inspect + preview + broadcast + Arkade refund verified');

  // Step 7: Hosted-origin sign-in with a NIP-07 Nostr extension (`window.nostr.nip44.decrypt`)
  // and hosted Google Drive backup fetch (`Load backup from Google Drive`).
  let hostedPort = 0;
  const httpServer = createServer((req, res) => {
    const reqUrl = new URL(req.url || '/', `http://127.0.0.1:${hostedPort || 80}`);
    if (reqUrl.pathname === '/oauth') {
      const redirectUri = reqUrl.searchParams.get('redirect_uri') || '';
      const state = reqUrl.searchParams.get('state') || '';
      res.writeHead(302, {
        Location: `${redirectUri}#access_token=ya29.stub-recover-token&state=${encodeURIComponent(state)}`,
      });
      res.end();
      return;
    }
    res.setHeader('Content-Type', 'text/html; charset=utf-8');
    if (reqUrl.pathname === '/drive-recover') {
      const configuredHtml = html.replace(
        '<body ',
        `<body data-google-drive-client-id="stub-client-id" data-google-drive-oauth-url="http://127.0.0.1:${hostedPort}/oauth" data-google-drive-api-url="https://drive.stub.example" `,
      );
      res.end(configuredHtml);
      return;
    }
    res.end(html);
  });
  await new Promise((resolve) => httpServer.listen(0, '127.0.0.1', resolve));
  hostedPort = httpServer.address().port;
  const hostedUrl = `http://127.0.0.1:${hostedPort}/`;
  try {
    const extPage = await context.newPage();
    const extErrors = [];
    const extBroadcasts = [];
    let nip44DecryptCalls = 0;
    extPage.on('pageerror', (err) => extErrors.push(String(err)));
    await extPage.exposeFunction('__mockNip44Decrypt', (peerPubkey, ct) => {
      nip44DecryptCalls += 1;
      return nip44DecryptV2(bundle.player_secret_hex, peerPubkey, ct);
    });
    const playerPubkeyHex = xOnlyPubkeyFromSecret(bundle.player_secret_hex);
    await extPage.addInitScript((pk) => {
      window.nostr = {
        getPublicKey: async () => pk,
        nip44: {
          decrypt: (peerPubkey, ct) => window.__mockNip44Decrypt(peerPubkey, ct),
        },
      };
    }, playerPubkeyHex);

    await extPage.routeWebSocket(/wss:\/\/.*/, (ws) => {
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
          if (matches) ws.send(JSON.stringify(['EVENT', subId, ev]));
        }
        ws.send(JSON.stringify(['EOSE', subId]));
      });
    });

    await extPage.route(/^https:\/\/.*/, async (route) => {
      const req = route.request();
      const url = req.url();
      if (url.startsWith('https://mutinynet.com/api')) {
        const apiPath = url.slice('https://mutinynet.com/api'.length);
        if (req.method() === 'POST' && apiPath === '/tx') {
          extBroadcasts.push(req.postData() || '');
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
            body: JSON.stringify({ height: 856, mediantime: 1899990000 - 144 * 30 }),
          });
        }
        const statusMatch = apiPath.match(/^\/tx\/([0-9a-f]{64})\/status$/);
        if (statusMatch && knownFundingTxids.has(statusMatch[1])) {
          return route.fulfill({
            status: 200,
            contentType: 'application/json',
            body: JSON.stringify({ confirmed: true, block_height: 900 }),
          });
        }
        if (/^\/tx\/([0-9a-f]{64})\/outspend\/(\d+)$/.test(apiPath)) {
          return route.fulfill({
            status: 200,
            contentType: 'application/json',
            body: JSON.stringify({ spent: false }),
          });
        }
      }
      return route.fulfill({ status: 404, body: 'not mocked' });
    });

    await extPage.goto(hostedUrl, { waitUntil: 'load' });
    await extPage.locator('details.settings summary').click();
    await extPage.fill('#recover-coordinator', bundle.coordinator_pubkey);
    assert.equal(await extPage.inputValue('#recover-nsec'), '');

    await extPage.click('#recover-extension-btn');
    await extPage.waitForSelector('.entry-card', { timeout: 15000 });

    assert.ok(nip44DecryptCalls >= 2, 'extension must decrypt records and wallet_blob via nip44');
    assert.equal(await extPage.locator('.entry-card').count(), 1 + bundle.won_entries.length);

    const extWonCard = extPage.locator(`.entry-card[data-entry-id="${wholeWon.entry_id}"]`);
    await extWonCard.locator('button[type="submit"]').click();
    await extWonCard.locator('.preview-box').waitFor({ timeout: 10000 });
    assert.equal(extBroadcasts.length, 0);
    await extWonCard.locator('button[data-action="broadcast"]').click();
    await extPage.waitForFunction(
      (id) => {
        const el = document.querySelector(`.entry-card[data-entry-id="${id}"] .broadcast-log`);
        return el && el.textContent.includes('broadcast');
      },
      wholeWon.entry_id,
      { timeout: 10000 },
    );
    assert.equal(extBroadcasts.length, 1);
    assert.deepEqual(extErrors, [], `unexpected extension page errors: ${extErrors.join('; ')}`);
    await extPage.close();
    console.log('OK: NIP-07 window.nostr.nip44.decrypt extension recovery verified');

    // 7. Encrypted Google Drive backup recovery (file:// downloaded file + passphrase, and hosted OAuth fetch).
    const drivePassphrase = 'cedar-harbor-compass-849';
    const driveBackupJson1 = sealDriveBackupForTest(bundle.player_secret_hex, drivePassphrase, { logN: 12, r: 1, p: 1 });
    const driveBackupJson2 = sealDriveBackupForTest(bundle.player_secret_hex, drivePassphrase, { logN: 12, r: 1, p: 1 });
    assert.notEqual(driveBackupJson1, driveBackupJson2, 'two backups of one key under one passphrase must differ (random salt)');
    assert.ok(!driveBackupJson1.includes('username'), 'Drive backup file must not contain username');
    assert.ok(!driveBackupJson1.includes(bundle.player_nsec), 'Drive backup file must not contain plaintext nsec');
    const driveBackupPath = path.join(scratchDir, '5day4cast recovery key (encrypted).json');
    writeFileSync(driveBackupPath, driveBackupJson1);

    // 7a. file:// hides Google sign-in button with manual-download guidance, and unseals local JSON backup inside WASM.
    const driveFilePage = await browser.newPage();
    const driveFileErrors = [];
    driveFilePage.on('pageerror', (err) => driveFileErrors.push(String(err)));
    await driveFilePage.routeWebSocket(/wss:\/\/.*/, (ws) => {
      ws.onMessage((raw) => {
        let msg;
        try { msg = JSON.parse(String(raw)); } catch (_) { return; }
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
          if (matches) ws.send(JSON.stringify(['EVENT', subId, ev]));
        }
        ws.send(JSON.stringify(['EOSE', subId]));
      });
    });
    await driveFilePage.route(/^https:\/\/.*/, async (route) => {
      const url = route.request().url();
      if (url.startsWith('https://mutinynet.com/api')) {
        const apiPath = url.slice('https://mutinynet.com/api'.length);
        if (apiPath === '/blocks/tip/hash') return route.fulfill({ status: 200, contentType: 'text/plain', body: '00'.repeat(32) });
        if (apiPath === `/block/${'00'.repeat(32)}`) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ height: 1000, mediantime: 1899990000 }) });
        if (apiPath.startsWith('/block-height/')) return route.fulfill({ status: 200, contentType: 'text/plain', body: '11'.repeat(32) });
        if (apiPath === `/block/${'11'.repeat(32)}`) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ height: 856, mediantime: 1899990000 - 144 * 30 }) });
        const statusMatch = apiPath.match(/^\/tx\/([0-9a-f]{64})\/status$/);
        if (statusMatch && knownFundingTxids.has(statusMatch[1])) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ confirmed: true, block_height: 900 }) });
        if (/^\/tx\/([0-9a-f]{64})\/outspend\/(\d+)$/.test(apiPath)) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ spent: false }) });
      }
      return route.fulfill({ status: 404, body: 'not mocked' });
    });

    await driveFilePage.goto(pathToFileURL(htmlPath).href, { waitUntil: 'load' });
    assert.equal(await driveFilePage.locator('#recover-drive-load-btn').isVisible(), false, 'file:// must hide Google Drive OAuth button');
    const fileGuidance = await driveFilePage.locator('#recover-drive-load-status').textContent();
    assert.match(fileGuidance, /Download 5day4cast recovery key \(encrypted\)\.json/);

    await driveFilePage.setInputFiles('#recover-drive-file', driveBackupPath);
    await driveFilePage.locator('#recover-drive-passphrase-wrap').waitFor({ state: 'visible' });
    await driveFilePage.locator('details.settings summary').click();
    await driveFilePage.fill('#recover-coordinator', bundle.coordinator_pubkey);

    // Wrong passphrase fails cleanly and clears input.
    await driveFilePage.fill('#recover-drive-passphrase', 'wrong-backup-passphrase-999');
    await driveFilePage.click('#recover-start');
    await driveFilePage.waitForFunction(() => {
      const s = document.getElementById('recover-status')?.textContent || '';
      return s.includes('wrong backup passphrase');
    }, { timeout: 10000 });
    assert.equal(await driveFilePage.inputValue('#recover-drive-passphrase'), '');

    // Right passphrase unseals inside WASM and recovers entries.
    await driveFilePage.fill('#recover-drive-passphrase', drivePassphrase);
    await driveFilePage.click('#recover-start');
    await driveFilePage.waitForSelector('.entry-card', { timeout: 15000 });
    assert.equal(await driveFilePage.inputValue('#recover-drive-passphrase'), '');
    assert.equal(await driveFilePage.locator('.entry-card').count(), 1 + bundle.won_entries.length);
    assert.deepEqual(driveFileErrors, [], `unexpected file:// drive backup page errors: ${driveFileErrors.join('; ')}`);
    await driveFilePage.close();
    console.log('OK: file:// encrypted Google Drive backup + passphrase recovery verified');

    // 7b. Hosted origin fetches 5day4cast recovery key (encrypted).json from Google Drive via
    // hand-written OAuth redirect popup + Drive REST API (zero third-party scripts) and recovers.
    const driveHostedPage = await browser.newPage();
    const driveHostedErrors = [];
    const driveApiCalls = [];
    driveHostedPage.on('pageerror', (err) => driveHostedErrors.push(String(err)));
    await driveHostedPage.routeWebSocket(/wss:\/\/.*/, (ws) => {
      ws.onMessage((raw) => {
        let msg;
        try { msg = JSON.parse(String(raw)); } catch (_) { return; }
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
          if (matches) ws.send(JSON.stringify(['EVENT', subId, ev]));
        }
        ws.send(JSON.stringify(['EOSE', subId]));
      });
    });
    await driveHostedPage.route(/^https:\/\/.*/, async (route) => {
      const req = route.request();
      const url = req.url();
      if (url.startsWith('https://drive.stub.example/')) {
        driveApiCalls.push({ url, auth: req.headers()['authorization'] || '' });
        if (url.includes('/drive/v3/files?')) {
          return route.fulfill({
            status: 200,
            contentType: 'application/json',
            body: JSON.stringify({ files: [{ id: 'drive-file-42', name: '5day4cast recovery key (encrypted).json' }] }),
          });
        }
        if (url.includes('/drive/v3/files/drive-file-42?alt=media')) {
          return route.fulfill({
            status: 200,
            contentType: 'application/json',
            body: driveBackupJson2,
          });
        }
      }
      if (url.startsWith('https://mutinynet.com/api')) {
        const apiPath = url.slice('https://mutinynet.com/api'.length);
        if (apiPath === '/blocks/tip/hash') return route.fulfill({ status: 200, contentType: 'text/plain', body: '00'.repeat(32) });
        if (apiPath === `/block/${'00'.repeat(32)}`) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ height: 1000, mediantime: 1899990000 }) });
        if (apiPath.startsWith('/block-height/')) return route.fulfill({ status: 200, contentType: 'text/plain', body: '11'.repeat(32) });
        if (apiPath === `/block/${'11'.repeat(32)}`) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ height: 856, mediantime: 1899990000 - 144 * 30 }) });
        const statusMatch = apiPath.match(/^\/tx\/([0-9a-f]{64})\/status$/);
        if (statusMatch && knownFundingTxids.has(statusMatch[1])) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ confirmed: true, block_height: 900 }) });
        if (/^\/tx\/([0-9a-f]{64})\/outspend\/(\d+)$/.test(apiPath)) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ spent: false }) });
      }
      return route.fulfill({ status: 404, body: 'not mocked' });
    });

    await driveHostedPage.goto(`http://127.0.0.1:${hostedPort}/drive-recover`, { waitUntil: 'load' });
    assert.equal(await driveHostedPage.locator('#recover-drive-load-btn').isVisible(), true);
    await driveHostedPage.click('#recover-drive-load-btn');
    await driveHostedPage.locator('#recover-drive-passphrase-wrap').waitFor({ state: 'visible', timeout: 10000 });
    assert.equal(driveApiCalls.length, 2);
    assert.equal(driveApiCalls[0].auth, 'Bearer ya29.stub-recover-token');
    assert.equal(driveApiCalls[1].auth, 'Bearer ya29.stub-recover-token');

    await driveHostedPage.locator('details.settings summary').click();
    await driveHostedPage.fill('#recover-coordinator', bundle.coordinator_pubkey);
    await driveHostedPage.fill('#recover-drive-passphrase', drivePassphrase);
    await driveHostedPage.click('#recover-start');
    await driveHostedPage.waitForSelector('.entry-card', { timeout: 15000 });
    assert.equal(await driveHostedPage.locator('.entry-card').count(), 1 + bundle.won_entries.length);
    const hostedLog = await driveHostedPage.textContent('#recover-request-log');
    assert.ok(hostedLog.includes('drive.stub.example'), 'request log should list Drive API host');
    assert.deepEqual(driveHostedErrors, [], `unexpected hosted drive recovery errors: ${driveHostedErrors.join('; ')}`);
    await driveHostedPage.close();
    console.log('OK: hosted Google Drive OAuth + Drive API backup recovery verified');
  } finally {
    await new Promise((resolve) => httpServer.close(resolve));
  }
} finally {
  if (browser) await browser.close();
  rmSync(scratchDir, { recursive: true, force: true });
}
