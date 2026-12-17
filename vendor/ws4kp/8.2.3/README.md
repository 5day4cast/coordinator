# WeatherStar 4000+ 8.2.3

The static build of WeatherStar 4000+ (<https://github.com/netbymatt/ws4kp>, MIT, see
`LICENSE`), the lobby's regional forecast and the Watch party's monitors. It is served from
`/weatherstar/` with its own CSP (`api/public_headers.rs`) and framed by both.

Built with `npm ci && npm run build` from the `5day4cast` branch of our copy of ws4kp, which is
upstream commit `1af63f9` (2026-11-12) plus these changes:

- a `<display>-pages=N` URL setting that shows only the first N screens of a display, where a
  scrolling display's screens are screenfuls of its list (the Watch party's Nowcast uses it);
- scrolling displays (hourly, travel, hazards) shown as soon as they load no longer hold their
  first page for hours: their timer restarts at the scroll's 40 ms tick;
- a scrolling list scrolls past the column headers above it, so its last row shows in full;
- a Pick Tracker display (`pick-tracker`), the Watch party's Pick tracker channel: the picks of
  the entry named by `entry=<id>`, read each minute from this site's
  `/api/v1/entries/<id>/progress`, and a countdown until its window opens. A pick whose reading
  or standing moves flickers, and its news runs in the crawl, for five minutes. Points read as
  the leaderboard page writes them, here and in Standings;
- a Standings display (`standings`), the Watch party's Standings channel: the leaderboard of
  the contest named by `contest=<id>`, read each minute from this site's
  `/api/v1/competitions/<id>/board`. A row whose place moves flickers for five minutes, and a
  new leader or an entry moving into or out of the money runs in the crawl;
- a City Board display (`city-board`), which the Contest Desk channel shows after Standings:
  how many of the contest's entries took each side of each pick, from the same board, with the
  side the reading so far is on, boxed in green beside a lock once the reading can't leave it.
  A reading that crosses to another side, or locks one in, runs in the crawl;
- a Close Calls display (`close-calls`), which the Contest Desk channel shows after City Board:
  the contest's picks nearest to flipping, from the same board, with how far each reading has
  to move and how many entries would gain or lose. With none, it leaves the rotation;
- Hazards plays third, after Current Conditions and Latest Observations, rather than first;
- a display list with nothing ready yet no longer throws while loading, which stopped a lone
  display's first load;
- an empty station list from the weather service, which its cache can serve for a day, is asked
  for again past that cache, so the city still loads.

`resources/ws.min.js`, `resources/ws.min.css` and the markup of the Pick Tracker, Standings, City
Board and Close Calls in `index.html` differ from the upstream build. `index.html` loads both by
their hash, `?_=` and the first 12 hex digits of the file's SHA-256, which `api/weatherstar.rs`
tests. The site serves the page uncached, so a rebuilt script never meets an older page whose
markup it does not know.

The build was then trimmed:

- left out `music/`, `playlist.json`, `images/maps/radar-conus/`, source maps,
  `scripts/custom.sample.js` and `readme.txt`; the lobby shows no radar and plays no music;
- `index.html`'s inline `<script>const OVERRIDES = {};</script>` moved to
  `scripts/overrides.js`, and `style="display:none"` on `#version` replaced by `hidden`, so the
  page runs without inline script or style;
- added `scripts/custom.js`, which WeatherStar loads itself, to tour the country's regions when
  opened with `tour=true`, an empty `scripts/custom.mjs` and an empty `playlist.json`, so its
  start-up finds every file.

The Star4000 fonts and the icons come with the project, which credits TWCClassics
(<https://twcclassics.com/>) for them.
