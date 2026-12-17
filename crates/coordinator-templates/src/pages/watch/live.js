// The Watch party's live line under each monitor that shows a city: its station's newest reading,
// any NWS warning there, the time of day there and when its next hourly report is due. The bar's
// switch hides it. The National Weather Service answers for all of it, and the oracle for the
// temperature when the NWS has none.

// How often the line is drawn again, and how old what it read may be by then, in milliseconds.
const LIVE_EVERY_MS = 10_000;
const LIVE_READING_MS = 4 * 60_000;
const LIVE_WARNING_MS = 2 * 60_000;
// How long what could not be read waits to be asked for again, in milliseconds.
const LIVE_RETRY_MS = 60_000;
// Between hourly reports some readings leave out the wind, so it may come from one this much
// older than the newest, in milliseconds.
const LIVE_WIND_MS = 45 * 60_000;
// Of a station's full reports, the hourly one gives the sea level pressure, and those sent for a
// change in the weather do not. At a station that never gives it, the hourly one comes this late in
// the hour.
const LIVE_HOURLY = / SLP/;
const LIVE_HOURLY_MINUTE = 45;
// How far a city may be from the station that speaks for it, in degrees.
const LIVE_NEAR = 0.5;
const LIVE_DAY_MS = 24 * 60 * 60_000;

const LIVE_NWS = "https://api.weather.gov";
const LIVE_COMPASS = ["N", "NE", "E", "SE", "S", "SW", "W", "NW"];
const LIVE_SEVERITIES = ["Extreme", "Severe", "Moderate", "Minor"];

let liveTimer = 0;

// The city a monitor's plate names, or null when it names a contest or a satellite.
function livePlace(tuned) {
  const { credit, follows } = ROOM_CHANNELS[tuned.channel];
  if (credit || (follows && follows !== "cam")) return null;
  if (follows === "cam" && roomCamOf(tuned.city) !== tuned.cam) {
    return roomCityPlace(roomCams.get(tuned.cam));
  }
  return tuned;
}

// What is held from `url`, read again once it is `fresh` milliseconds old, or never by default.
function liveRead(url, fresh = Infinity) {
  return citiesRead(url, citiesHeld.get(url)?.data ? fresh : LIVE_RETRY_MS);
}

// The station that speaks for a city: of those known by its name the closest, as a city can have
// several, else the nearest one. Without every city the oracle knows, only the contests' and the
// country's are looked through, by name.
function liveStation({ city, lat, lon }, cities) {
  const across = Math.cos((lat * Math.PI) / 180);
  const away = (other) => Math.hypot(other.lat - lat, (other.lon - lon) * across);
  const listed = cities ?? [...roomContests.flatMap((contest) => contest.cities), ...roomCountry];
  const known = listed
    .filter(({ station }) => station)
    .sort((a, b) => away(a) - away(b));
  const named = known.find(({ name }) => name === city);
  return (named ?? (cities && known.find((other) => away(other) < LIVE_NEAR)))?.station ?? null;
}

// What a station's `rows`, newest first, say now: when the newest temperature was read, that and
// the sky in it, the newest wind, and the minute of the hour its hourly report comes at.
function liveReading(rows) {
  const value = (row, field) => row[field]?.value ?? null;
  const newest = rows.find((row) => value(row, "temperature") !== null);
  if (!newest) return null;
  const at = Date.parse(newest.timestamp);
  const windy = rows.find(
    (row) => value(row, "windSpeed") !== null && at - Date.parse(row.timestamp) < LIVE_WIND_MS,
  );
  const wind = ["windSpeed", "windDirection", "windGust"].map((field) => value(windy ?? {}, field));
  const minute = (row) => new Date(row.timestamp).getUTCMinutes();
  const reports = rows.filter((row) => row.rawMessage);
  const hourly =
    reports.find((row) => LIVE_HOURLY.test(row.rawMessage)) ??
    reports.find((row) => minute(row) >= LIVE_HOURLY_MINUTE);
  return {
    at,
    temp: value(newest, "temperature") * 1.8 + 32,
    // The wind is beside it.
    sky: newest.textDescription?.replace(/ and (Windy|Breezy)$/, "") || null,
    ...(windy ? liveWind(...wind) : { wind: null, gust: null }),
    minute: hourly ? minute(hourly) : null,
  };
}

// `NW 14 kt` and `gusts 28`, in the knots contests are scored in, from kilometers an hour.
function liveWind(speed, direction, gust) {
  const knots = (kilometers) => Math.round(kilometers / 1.852);
  if (knots(speed) === 0) return { wind: "Calm", gust: null };
  const from = direction === null ? "" : `${LIVE_COMPASS[Math.round(direction / 45) % 8]} `;
  return {
    wind: `${from}${knots(speed)} kt`,
    gust: gust !== null && knots(gust) > knots(speed) ? `gusts ${knots(gust)}` : null,
  };
}

// The newest reading at `station`: undefined until one is asked for, null when there is none.
function liveNow(station) {
  const url = `${LIVE_NWS}/stations/${station}/observations?limit=24`;
  const answer = liveRead(url, LIVE_READING_MS);
  const reading = liveReading((answer?.features ?? []).map(({ properties }) => properties));
  if (reading && Date.now() - reading.at < CITIES_OLD_MS) return reading;
  if (citiesHeld.get(url).at < 0) return undefined;
  const { oracleBase } = document.body.dataset;
  const asked = `${oracleBase}/stations/observations?station_ids=${station}`;
  const [own] = liveRead(asked, LIVE_READING_MS) ?? [];
  const at = Date.parse(own?.latest_temp_time);
  if (Number.isFinite(own?.latest_temp) && at > (reading?.at ?? 0)) {
    const { minute = null } = reading ?? {};
    return { at, temp: own.latest_temp, sky: null, wind: null, gust: null, minute };
  }
  return citiesHeld.get(asked).at < 0 ? undefined : reading;
}

// The events of the warnings in force, the most severe first. Watches and advisories are left out.
function liveWarnings(alerts, now) {
  const rank = ({ severity }) => {
    const at = LIVE_SEVERITIES.indexOf(severity);
    return at < 0 ? LIVE_SEVERITIES.length : at;
  };
  const inForce = alerts
    .filter(({ event, ends, expires }) => event.endsWith(" Warning") && Date.parse(ends ?? expires) > now)
    .sort((a, b) => rank(a) - rank(b));
  return [...new Set(inForce.map(({ event }) => event))];
}

// Whether the sun is up at a place, and when it next rises or sets, by the sunrise equation, which
// is right to within a few minutes. `next` is null where it does neither that day.
function liveSun({ lat, lon }, now) {
  const radians = Math.PI / 180;
  const epoch = Date.UTC(2000, 0, 1, 12);
  const day = Math.round((now - epoch) / LIVE_DAY_MS + lon / 360);
  const around = (count) => {
    const noon = count - lon / 360;
    const anomaly = (357.5291 + 0.98560028 * noon) * radians;
    const center =
      1.9148 * Math.sin(anomaly) + 0.02 * Math.sin(2 * anomaly) + 0.0003 * Math.sin(3 * anomaly);
    const longitude = anomaly + (center + 180 + 102.9372) * radians;
    const transit = noon + 0.0053 * Math.sin(anomaly) - 0.0069 * Math.sin(2 * longitude);
    const tilt = Math.asin(Math.sin(longitude) * Math.sin(23.4397 * radians));
    const cosine =
      (Math.sin(-0.833 * radians) - Math.sin(lat * radians) * Math.sin(tilt)) /
      (Math.cos(lat * radians) * Math.cos(tilt));
    if (Math.abs(cosine) > 1) return { always: cosine < -1 };
    const half = Math.acos(cosine) / (2 * Math.PI);
    return {
      rise: epoch + (transit - half) * LIVE_DAY_MS,
      set: epoch + (transit + half) * LIVE_DAY_MS,
    };
  };
  const { always, rise, set } = around(day);
  if (always !== undefined) return { up: always, next: null };
  if (now < rise) return { up: false, next: rise };
  if (now < set) return { up: true, next: set };
  return { up: false, next: around(day + 1).rise ?? null };
}

// The minutes until the clock next shows `minute` past the hour.
function liveMinutesTo(minute, now) {
  return (minute - new Date(now).getUTCMinutes() + 60) % 60 || 60;
}

function liveAgo(at, now) {
  const minutes = Math.max(0, Math.floor((now - at) / 60_000));
  if (minutes < 1) return "just now";
  return minutes < 60 ? `${minutes} min ago` : `${Math.floor(minutes / 60)} hr ago`;
}

// What the line says of `place`, and asks for what it needs as it goes.
function liveParts(place) {
  const now = Date.now();
  const part = (name, ...children) => citiesTag("span", { class: `live-${name}` }, ...children);
  const point = `${place.lat.toFixed(4)},${place.lon.toFixed(4)}`;
  const alerts = liveRead(`${LIVE_NWS}/alerts/active?status=actual&point=${point}`, LIVE_WARNING_MS);
  const [warning, ...more] = liveWarnings(
    (alerts?.features ?? []).map(({ properties }) => properties),
    now,
  );
  const own = liveStation(place);
  const cities = own ? null : liveRead("/watch/cities");
  const station = own ?? (cities && liveStation(place, cities));
  const reading = station ? liveNow(station) : cities ? null : undefined;
  const fresh = reading && now - reading.at < CITIES_OLD_MS;
  const timeZone = station && liveRead(`${LIVE_NWS}/stations/${station}`)?.properties?.timeZone;
  const clock = (at, zone) =>
    new Date(at).toLocaleTimeString("en-US", {
      hour: "numeric",
      minute: "2-digit",
      timeZone,
      timeZoneName: zone,
    });
  const sun = liveSun(place, now);

  const weather = fresh
    ? [
        part("temp", `${Math.round(reading.temp)}°`),
        reading.wind && part("wind", reading.wind),
        reading.gust && part("gust", reading.gust),
        part("age", liveAgo(reading.at, now)),
        reading.minute !== null &&
          part("next", `Report in ${liveMinutesTo(reading.minute, now)} min`),
      ]
    : part(
        "none",
        reading === undefined
          ? "Reading the weather…"
          : reading
            ? `No reading for ${Math.floor((now - reading.at) / 3_600_000)} hours`
            : "No reading from this city's station",
      );
  return [
    warning &&
      citiesTag(
        "strong",
        { class: "live-warning", title: [warning, ...more].join(", ") },
        warning,
        more.length > 0 && ` +${more.length}`,
      ),
    citiesTag("span", { class: "live-weather" }, weather),
    citiesTag(
      "span",
      { class: "live-day" },
      timeZone &&
        part(
          "clock",
          citiesTag("span", {
            class: sun.up ? "live-disc" : "live-disc is-night",
            role: "img",
            "aria-label": sun.up ? "Day" : "Night",
          }),
          clock(now, "short"),
        ),
      fresh && reading.sky && part("sky", reading.sky),
      timeZone && sun.next && part("sun", `${sun.up ? "Sunset" : "Sunrise"} ${clock(sun.next)}`),
    ),
  ];
}

// Draws the line under each monitor, and in its tile for when theater hides its plate. The wall
// keeps room for one in each row of monitors that has any.
function liveRender(room, state) {
  room.querySelector("#roomLive").checked = state.live;
  const columns = state.screens === 1 ? 1 : 2;
  const rows = new Set();
  state.order.forEach((index, position) => {
    const shown = state.live && position < state.screens;
    const place = shown ? livePlace(state.monitors[index]) : null;
    if (place) rows.add(Math.floor(position / columns));
    for (const line of [
      room.querySelectorAll(".monitor > .live")[index],
      room.querySelectorAll(".master-tile > .live")[position],
    ]) {
      line.hidden = !place;
      line.replaceChildren(...(place ? liveParts(place).filter(Boolean) : []));
    }
  });
  room.style.setProperty("--live-rows", String(rows.size));
}

function liveWire(room, state, update) {
  room.querySelector("#roomLive").addEventListener("change", (event) => {
    state.live = event.target.checked;
    update();
  });
  clearInterval(liveTimer);
  liveTimer = setInterval(() => {
    if (!room.isConnected) return clearInterval(liveTimer);
    if (!document.hidden) liveRender(room, state);
  }, LIVE_EVERY_MS);
}
