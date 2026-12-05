// The site's music, off until a button turns it on. One player in the header, which navigations
// leave alone, plays the songs in order from one picked at random. While it is on, a page that
// loads afresh in the same tab takes it up where the last one left it, and a later visit starts
// on the song it was last on.
const MUSIC_KEY = "fw:music";
const SONG_KEY = "fw:song";
// The buttons that play and pause it: the header's, and the Watch party's play button.
const TOGGLES = ".music-toggle, .music-play";

function setupMusic() {
  const audio = document.getElementById("music");
  if (!audio) return;
  // In file name order, so a song keeps its number from one visit to the next.
  const songs = JSON.parse(audio.dataset.songs).sort(
    new Intl.Collator(undefined, { numeric: true }).compare,
  );
  let track = 0;
  // Songs in a row that did not load.
  let failures = 0;
  let on = false;

  const show = () => {
    for (const button of document.querySelectorAll(TOGGLES)) {
      button.setAttribute("aria-pressed", String(on));
    }
    const name = `Song ${track + 1}`;
    for (const label of document.querySelectorAll(".music-song")) label.textContent = name;
  };
  const cue = (index) => {
    track = index;
    try {
      localStorage.setItem(SONG_KEY, songs[track]);
    } catch {}
    show();
  };
  // No session storage (a private window, say): the music stops with the page.
  const keep = () => {
    try {
      sessionStorage.setItem(MUSIC_KEY, JSON.stringify({ song: songs[track], time: audio.currentTime }));
    } catch {}
  };
  const stop = () => {
    on = false;
    show();
    try {
      sessionStorage.removeItem(MUSIC_KEY);
    } catch {}
  };
  const kept = () => {
    try {
      return JSON.parse(sessionStorage.getItem(MUSIC_KEY));
    } catch {
      return null;
    }
  };
  const lastSong = () => {
    try {
      return localStorage.getItem(SONG_KEY);
    } catch {
      return null;
    }
  };
  const play = () => {
    audio.src ||= songs[track];
    audio.volume = 0.5;
    return audio.play();
  };
  const playNext = () => {
    cue((track + 1) % songs.length);
    audio.src = songs[track];
    play().catch(() => {});
  };

  document.addEventListener("click", (event) => {
    if (event.target.closest?.(".music-next")) return playNext();
    if (event.target.closest?.(".music-restart")) {
      audio.currentTime = 0;
      return play().catch(() => {});
    }
    if (!event.target.closest?.(TOGGLES)) return;
    if (audio.paused) play().catch(() => {});
    else audio.pause();
  });
  // Keyboards and headsets play and pause it too.
  audio.addEventListener("play", () => {
    on = true;
    show();
  });
  // A song that ends or does not load pauses too, but the next may be playing by now.
  audio.addEventListener("pause", () => {
    if (audio.paused && !audio.ended) stop();
  });
  audio.addEventListener("playing", () => (failures = 0));
  audio.addEventListener("ended", playNext);
  // A song that is missing or unreachable is skipped, until none of them load.
  audio.addEventListener("error", () => {
    if (on && ++failures < songs.length) return playNext();
    failures = 0;
    audio.removeAttribute("src");
    stop();
  });
  // A swapped-in page's buttons start off.
  document.addEventListener("htmx:after:process", show);
  window.addEventListener("pagehide", () => {
    if (on) keep();
  });

  const last = kept();
  const at = songs.indexOf(last?.song ?? lastSong());
  cue(at >= 0 ? at : Math.floor(Math.random() * songs.length));
  if (!last || at < 0) return;
  audio.src = songs[track];
  audio.currentTime = last.time;
  play().catch((error) => {
    if (error.name !== "NotAllowedError") return;
    // Some browsers want a click on each page before it makes a sound.
    document.addEventListener("click", (event) => {
      if (!event.target.closest?.(TOGGLES)) play().catch(() => {});
    }, { once: true, capture: true });
  });
}
