const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { createServer } = require("node:http");
const path = require("node:path");
const test = require("node:test");
const { chromium } = require(process.env.PLAYWRIGHT_CORE || "playwright");
const script = path.join(
  __dirname,
  "../../crates/coordinator/src/templates/components/music/music.js",
);

const button = "#header button.music-toggle";
const lobby = "#lobby button.music-toggle";
const toggle = '<button type="button" class="music-toggle" aria-pressed="false">Music</button>';
const player = `<div id="player"><button type="button" class="music-play" aria-pressed="false">Play</button>
  <button type="button" class="music-restart">Restart</button><button type="button" class="music-next">Next</button><span class="music-song"></span></div>`;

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
    res.setHeader("Accept-Ranges", "bytes");
    // Seeking needs partial answers.
    const from = Number(/bytes=(\d+)-/.exec(req.headers.range ?? "")?.[1] ?? 0);
    res.statusCode = 206;
    res.setHeader("Content-Range", `bytes ${from}-${song.length - 1}/${song.length}`);
    res.end(song.subarray(from));
  });
  const songs = await listen(bucket);
  let playlist = [];
  let media = songs;
  const site = createServer((req, res) => {
    res.setHeader("Content-Security-Policy", `media-src 'self' ${media}`);
    res.setHeader("Content-Type", "text/html; charset=utf-8");
    res.end(`<!doctype html><div id="header">${toggle}
      <audio id="music" preload="none" data-songs='${JSON.stringify(playlist)}'></audio></div>
      <div id="lobby">${toggle}</div>${player}<a href="/">Elsewhere</a>
      <script>${readFileSync(script, "utf8")}; setupMusic();</script>`);
  });
  const home = await listen(site);
  const browser = await chromium.launch();
  t.after(async () => {
    await browser.close();
    bucket.close();
    site.close();
  });
  const open = async (names, setup = () => {}) => {
    requested.length = 0;
    playlist = names.map((name) => `${songs}/${name}`);
    const page = await browser.newPage();
    await page.addInitScript(setup);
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
    // The first song is random; this one starts on a missing song.
    const page = await open(["missing1.wav", "song-long.wav", "missing2.wav"], () => {
      Math.random = () => 0;
    });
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

  await t.test("every button turns it on and off, and one swapped in shows which", async () => {
    const page = await open(["song-long.wav"]);
    await page.click(lobby);
    await playing(page);
    await pressed(page, "true");
    await page.evaluate((html) => {
      const main = document.getElementById("lobby");
      main.innerHTML = html;
      main.dispatchEvent(new CustomEvent("htmx:after:process", { bubbles: true }));
    }, toggle);
    await page.waitForSelector(`${lobby}[aria-pressed="true"]`);
    await playing(page);
    await page.click(lobby);
    await pressed(page, "false");
    assert.equal(await page.$eval("audio", (audio) => audio.paused), true);
    await page.close();
  });

  await t.test("a pause from the keyboard or a headset turns it off", async () => {
    const page = await open(["song-long.wav"]);
    await page.click(button);
    await playing(page);
    await page.$eval("audio", (audio) => audio.pause());
    await pressed(page, "false");
    await page.close();
  });

  await t.test("a page that loads afresh goes on with the song, until it is turned off", async () => {
    const page = await open(["song-long1.wav", "song-long2.wav", "song-long3.wav"]);
    await page.click(button);
    await playing(page);
    await page.$eval("audio", (audio) => (audio.currentTime = 12));
    const song = await page.$eval("audio", (audio) => audio.src);
    await Promise.all([page.waitForEvent("load"), page.click("a")]);
    await playing(page);
    await pressed(page, "true");
    const now = await page.$eval("audio", (audio) => [audio.src, audio.currentTime]);
    assert.equal(now[0], song);
    assert.ok(now[1] >= 12 && now[1] < 20, `at ${now[1]} s`);
    await page.click(button);
    await pressed(page, "false");
    await Promise.all([page.waitForEvent("load"), page.click("a")]);
    await page.waitForTimeout(300);
    await pressed(page, "false");
    assert.equal(await page.$eval("audio", (audio) => audio.paused), true);
    await page.close();
  });

  await t.test("a browser that wants a click first gets the music back with one", async () => {
    const page = await open(["song-long.wav"]);
    await page.click(button);
    await playing(page);
    await page.addInitScript(() => {
      const play = HTMLMediaElement.prototype.play;
      let clicked = false;
      addEventListener("click", () => (clicked = true), true);
      HTMLMediaElement.prototype.play = function () {
        return clicked ? play.call(this) : Promise.reject(new DOMException("", "NotAllowedError"));
      };
    });
    for (const place of ["body", button]) {
      await page.goto(home);
      await pressed(page, "false");
      await page.click(place);
      await playing(page);
      await pressed(page, "true");
    }
    await page.close();
  });

  await t.test("the player numbers each song, restarts it, plays the next in order, and a later visit starts on the last one", async () => {
    // Listed as the bucket lists them; numbered as the files are.
    const page = await open(["song-long10.wav", "song-long1.wav", "song-long2.wav"]);
    const numbers = { "song-long1.wav": "Song 1", "song-long2.wav": "Song 2", "song-long10.wav": "Song 3" };
    const shown = () => page.$eval("#player .music-song", (song) => song.textContent);
    const song = () => page.$eval("audio", (audio) => audio.src.split("/").pop());
    const cued = await shown();
    await page.click("#player .music-play");
    await playing(page);
    await pressed(page, "true");
    const first = await song();
    assert.equal(cued, numbers[first]);
    await page.$eval("audio", (audio) => (audio.currentTime = 12));
    await page.click("#player .music-restart");
    assert.ok(await page.$eval("audio", (audio) => audio.currentTime < 5 && !audio.paused));
    assert.equal(await song(), first);
    await page.click("#player .music-next");
    await page.waitForFunction((first) => !document.querySelector("audio").src.endsWith(first), first);
    await playing(page);
    const next = await song();
    assert.equal(await shown(), numbers[next]);
    assert.equal(Number(numbers[next].slice(5)), (Number(numbers[first].slice(5)) % 3) + 1);
    await page.click("#player .music-play");
    await pressed(page, "false");
    await page.goto(home);
    assert.equal(await shown(), numbers[next]);
    await page.click("#player .music-play");
    await playing(page);
    assert.equal(await song(), next);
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
