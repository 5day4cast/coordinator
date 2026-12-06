# WeatherStar 4000+ 8.2.3

The static build of WeatherStar 4000+ (<https://github.com/netbymatt/ws4kp>, MIT, see
`LICENSE`), the lobby's regional forecast and the Watch party's monitors. It is served from
`/weatherstar/` with its own CSP (`api/public_headers.rs`) and framed by both.

Built with `npm ci && npm run build` from the `5day4cast` branch of our copy of ws4kp, which is
upstream commit `1af63f9` (2026-11-12) plus two changes:

- a `<display>-pages=N` URL setting that shows only the first N screens of a display, where a
  scrolling display's screens are screenfuls of its list (the Watch party's City tracker uses it);
- scrolling displays (hourly, travel, hazards) shown as soon as they load no longer hold their
  first page for hours: their timer restarts at the scroll's 40 ms tick.

Only `resources/ws.min.js` differs from the upstream build. `index.html` loads it as
`ws.min.js?_=8.2.3-5day4cast.1`, so a browser holding the upstream script fetches this one.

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
