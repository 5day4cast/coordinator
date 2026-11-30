const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { createServer } = require("node:http");
const path = require("node:path");
const test = require("node:test");
const { chromium } = require(process.env.PLAYWRIGHT_CORE || "playwright");
const script = path.join(
  __dirname,
  "../../crates/coordinator/src/templates/pages/competitions/competitions.js",
);

const button = "button.weatherstar-music";

test("the music button streams another site's songs, skipping any that do not load", { timeout: 60000 }, async (t) => {
  const requested = [];
  const bucket = createServer((req, res) => {
    requested.push(req.url);
    if (!req.url.startsWith("/song")) {
      res.statusCode = 403;
      return res.end();
    }
    const song = silence(req.url.startsWith("/song-long") ? 30 : 0.3);
    res.setHeader("Content-Type", "audio/wav");
    res.end(song);
  });
  const songs = await listen(bucket);
  let playlist = [];
  let media = songs;
  const site = createServer((req, res) => {
    res.setHeader("Content-Security-Policy", `media-src 'self' ${media}`);
    res.setHeader("Content-Type", "text/html; charset=utf-8");
    res.end(`<!doctype html><div><button type="button" class="weatherstar-music" aria-pressed="false">Music</button>
      <audio class="weatherstar-music" preload="none" data-songs='${JSON.stringify(playlist)}'></audio></div>
      <script>${readFileSync(script, "utf8")}; setupMusic();</script>`);
  });
  const home = await listen(site);
  const browser = await chromium.launch();
  t.after(async () => {
    await browser.close();
    bucket.close();
    site.close();
  });
  const open = async (names) => {
    requested.length = 0;
    playlist = names.map((name) => `${songs}/${name}`);
    const page = await browser.newPage();
    await page.goto(home);
    return page;
  };
  const pressed = (page, value) =>
    page.waitForSelector(`${button}[aria-pressed="${value}"]`);
  const playing = (page) =>
    page.waitForFunction(() => {
      const audio = document.querySelector("audio");
      return !audio.paused && audio.currentTime > 0;
    });

  await t.test("nothing downloads until it is turned on, and it turns off", async () => {
    const page = await open(["song-long.wav"]);
    assert.deepEqual(requested, []);
    await page.click(button);
    await playing(page);
    await pressed(page, "true");
    assert.deepEqual([...new Set(requested)], ["/song-long.wav"]);
    await page.click(button);
    await pressed(page, "false");
    assert.equal(await page.$eval("audio", (audio) => audio.paused), true);
    await page.close();
  });

  await t.test("songs follow one another", async () => {
    const page = await open(["song1.wav", "song2.wav", "song3.wav"]);
    await page.click(button);
    await page.waitForTimeout(2500);
    assert.deepEqual([...new Set(requested)].sort(), ["/song1.wav", "/song2.wav", "/song3.wav"]);
    await pressed(page, "true");
    await page.close();
  });

  await t.test("a missing song is skipped", async () => {
    const page = await open(["missing1.wav", "song-long.wav", "missing2.wav"]);
    // The order is shuffled; this one starts on a missing song.
    await page.evaluate(() => { Math.random = () => 0.999; });
    await page.click(button);
    await playing(page);
    await pressed(page, "true");
    assert.equal(requested[0], "/missing1.wav");
    await page.close();
  });

  await t.test("it turns off when no song loads, and can be tried again", async () => {
    const page = await open(["missing1.wav", "missing2.wav"]);
    await page.click(button);
    await page.waitForTimeout(1000);
    await pressed(page, "false");
    const tries = requested.length;
    assert.equal(tries, 2);
    await page.click(button);
    await page.waitForTimeout(1000);
    await pressed(page, "false");
    assert.equal(requested.length, 2 * tries);
    await page.close();
  });

  await t.test("a site the policy leaves out is never asked", async () => {
    media = "https://elsewhere.example";
    const page = await open(["song-long.wav"]);
    await page.click(button);
    await page.waitForTimeout(500);
    await pressed(page, "false");
    assert.deepEqual(requested, []);
    await page.close();
  });
});

function listen(server) {
  return new Promise((resolve) => {
    server.listen(0, "127.0.0.1", () => resolve(`http://127.0.0.1:${server.address().port}`));
  });
}

// An 8 kHz mono WAV of `seconds` of silence.
function silence(seconds) {
  const samples = Math.round(8000 * seconds);
  const wav = Buffer.alloc(44 + samples, 128);
  wav.write("RIFF", 0);
  wav.writeUInt32LE(36 + samples, 4);
  wav.write("WAVEfmt ", 8);
  wav.writeUInt32LE(16, 16);
  wav.writeUInt16LE(1, 20);
  wav.writeUInt16LE(1, 22);
  wav.writeUInt32LE(8000, 24);
  wav.writeUInt32LE(8000, 28);
  wav.writeUInt16LE(1, 32);
  wav.writeUInt16LE(8, 34);
  wav.write("data", 36);
  wav.writeUInt32LE(samples, 40);
  return wav;
}
