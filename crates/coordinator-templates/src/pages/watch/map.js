// The Watch party's map: the cities in the lower 48 a contest can be held in (`/watch/map`), as
// points. Pressing one opens the tuner for it. Those with a street camera stand out, and a list
// narrows the map to one contest's cities.

// The part of the country usa-map.svg draws, and its size, as shared_map.rs has them.
const MAP_SIZE = { width: 599.96, height: 327.28 };
const MAP_EDGES = { north: 49.3931, south: 24.545874, east: -66.95, west: -124.75 };
const MAP_ZOOM_MAX = 14;
// How much a press of a zoom button, or a tap among crowded cities, zooms in.
const MAP_ZOOM_STEP = 2.2;
// How near a city a pointer or a finger has to be, and how near to each other two cities are too
// close for a finger to tell apart, in pixels.
const MAP_REACH = 16;
const MAP_TOUCH_REACH = 26;
const MAP_CROWDED = 14;
// How far a press moves before it drags the map, in pixels.
const MAP_DRAG_PX = 5;
// The names' size, in pixels, and how many pixels a unit of the map takes from which each kind of city
// has one where it fits.
const MAP_NAME_PX = 13;
const MAP_NAMES_FROM = { cam: 1.5, other: 3 };
// How far in the map goes by itself to show a contest's cities, and how much of the part shown they
// may fill.
const MAP_FIT_MAX = 7;
const MAP_FIT_FILL = 0.6;
// How much of the part shown may be past the country's edge, so a city there can sit inside it.
const MAP_PAST_EDGE = 0.15;

function mapMercator(lat) {
  return Math.log(Math.tan(Math.PI / 4 + (lat * Math.PI) / 360));
}

// Where a place is on usa-map.svg, or null when it is outside the lower 48.
function mapPoint({ lat, lon }) {
  const { north, south, east, west } = MAP_EDGES;
  if (lat < south || lat > north || lon < west || lon > east) return null;
  const [top, bottom] = [mapMercator(north), mapMercator(south)];
  return {
    x: ((lon - west) / (east - west)) * MAP_SIZE.width,
    y: ((top - mapMercator(lat)) / (top - bottom)) * MAP_SIZE.height,
  };
}

// The map's points: each of `cities` once, as one with a street camera or another.
function mapPoints(cities) {
  const named = new Map(cities.map((city) => [city.name, city]));
  return [...named.values()].flatMap((city) => {
    const at = mapPoint(city);
    return at ? [{ ...at, city, kind: roomCamOf(city.name) ? "cam" : "other" }] : [];
  });
}

// Which of `points` a press at `x`, `y` is on: the nearest within `reach`.
function mapNearest(points, x, y, reach) {
  let best = null;
  let least = reach;
  for (const point of points) {
    const distance = Math.hypot(point.x - x, point.y - y);
    if (distance < least) [best, least] = [point, distance];
  }
  return best;
}

// The names that fit in `view` without covering each other, the first of `points` first: each beside
// its point.
function mapNames(points, size, view) {
  const taken = [];
  const free = (box) =>
    box.left >= view.left &&
    box.right <= view.right &&
    box.top >= view.top &&
    box.bottom <= view.bottom &&
    taken.every(
      (other) =>
        box.left > other.right ||
        box.right < other.left ||
        box.top > other.bottom ||
        box.bottom < other.top,
    );
  return points.flatMap((point) => {
    const text = point.city.name.replace(/, [A-Z]{2}$/, "");
    const width = text.length * size * 0.52;
    const places = [
      ["start", size * 0.6, size * 0.35],
      ["end", -size * 0.6, size * 0.35],
      ["middle", 0, -size * 0.7],
      ["middle", 0, size * 1.4],
    ];
    for (const [anchor, dx, dy] of places) {
      const [x, y] = [point.x + dx, point.y + dy];
      const left = x - { start: 0, middle: width / 2, end: width }[anchor];
      const box = { left, right: left + width, top: y - size * 0.8, bottom: y + size * 0.2 };
      if (!free(box)) continue;
      taken.push(box);
      return [{ text, x, y, anchor, kind: point.kind }];
    }
    return [];
  });
}

// The cities contests can be held in, read each time the map opens, as they change by the day.
async function mapCities() {
  const response = await fetch("/watch/map");
  if (!response.ok) throw new Error(`the map's cities answered ${response.status}`);
  return response.json();
}

function mapWire(room, state, tuner) {
  const dialog = room.querySelector("#watchMap");
  const stage = dialog.querySelector(".map-stage svg");
  const note = dialog.querySelector(".room-note");
  const only = dialog.querySelector("select");
  // The cities a contest can be held in, and the points of those shown.
  let eligible = [];
  let points = [];
  // The middle of the part shown, in the map's units, and how far in it is.
  const view = { x: MAP_SIZE.width / 2, y: MAP_SIZE.height / 2, zoom: 1 };
  let button = null;

  // How many pixels a unit of the map takes.
  const scale = () => {
    const { width, height } = stage.getBoundingClientRect();
    return Math.min(width / MAP_SIZE.width, height / MAP_SIZE.height) * view.zoom;
  };
  // A point of the window, in the map's units.
  const toMap = (clientX, clientY) => {
    const box = stage.getBoundingClientRect();
    return {
      x: view.x + (clientX - box.left - box.width / 2) / scale(),
      y: view.y + (clientY - box.top - box.height / 2) / scale(),
    };
  };
  const dots = (kind) =>
    points
      .filter((point) => point.kind === kind)
      .map(({ x, y }) => `M${x.toFixed(2)} ${y.toFixed(2)}h0`)
      .join("");

  const draw = () => {
    const box = stage.getBoundingClientRect();
    const k = scale();
    if (k === 0) return;
    const [width, height] = [box.width / k, box.height / k];
    const hold = (at, shown, whole) => {
      const inside = shown * (0.5 - (view.zoom > 1 ? MAP_PAST_EDGE : 0));
      return inside * 2 >= whole ? whole / 2 : Math.min(Math.max(at, inside), whole - inside);
    };
    view.x = hold(view.x, width, MAP_SIZE.width);
    view.y = hold(view.y, height, MAP_SIZE.height);
    const [left, top] = [view.x - width / 2, view.y - height / 2];
    stage.setAttribute("viewBox", `${left} ${top} ${width} ${height}`);
    stage.style.setProperty("--px", `${1 / k}px`);
    // Smaller points where the whole country is, so they do not run together.
    stage.style.setProperty("--dot", String(Math.min(Math.max(k / 2, 0.35), 1)));
    const named = points
      .filter(
        ({ x, y, kind }) =>
          (only.value || k >= MAP_NAMES_FROM[kind]) &&
          x > left && x < left + width && y > top && y < top + height,
      )
      .sort((a, b) => MAP_NAMES_FROM[a.kind] - MAP_NAMES_FROM[b.kind]);
    stage.querySelector(".map-names").replaceChildren(
      ...mapNames(named, MAP_NAME_PX / k, {
        left,
        top,
        right: left + width,
        bottom: top + height,
      }).map(({ text, x, y, anchor, kind }) => {
        const name = document.createElementNS(stage.namespaceURI, "text");
        for (const [key, value] of Object.entries({ x, y, "text-anchor": anchor, class: kind })) {
          name.setAttribute(key, value);
        }
        name.textContent = text;
        return name;
      }),
    );
    dialog.querySelector("[data-zoom=out]").disabled = view.zoom <= 1;
    dialog.querySelector("[data-zoom=in]").disabled = view.zoom >= MAP_ZOOM_MAX;
  };

  // Zooms by `factor`, keeping what is at `clientX`, `clientY` where it is.
  const zoom = (factor, clientX, clientY) => {
    const box = stage.getBoundingClientRect();
    const [x, y] = [clientX ?? box.left + box.width / 2, clientY ?? box.top + box.height / 2];
    const before = toMap(x, y);
    view.zoom = Math.min(Math.max(view.zoom * factor, 1), MAP_ZOOM_MAX);
    const after = toMap(x, y);
    view.x += before.x - after.x;
    view.y += before.y - after.y;
    point(null);
    draw();
  };

  // Marks the city a press would open, and names it.
  const point = (found, clientX, clientY) => {
    stage.classList.toggle("is-pointing", Boolean(found));
    stage
      .querySelector(".map-found")
      .setAttribute("d", found ? `M${found.x} ${found.y}h0` : "");
    note.hidden = !found;
    if (!found) return;
    const on = citiesOn(state, found.city.name).map((position) => position + 1);
    const about = [
      found.city.name,
      on.length > 0 && `On ${on.length > 1 ? "screens" : "screen"} ${on.join(" and ")}`,
      roomCamOf(found.city.name) && "Has a street camera",
    ];
    note.replaceChildren(...about.filter(Boolean).map((line) => citiesTag("span", {}, line)));
    roomNoteAt(note, { left: clientX, top: clientY, width: 0, height: 0, bottom: clientY });
  };
  const at = ({ clientX, clientY }, reach) => {
    const { x, y } = toMap(clientX, clientY);
    return mapNearest(points, x, y, reach / scale());
  };

  const pick = ({ city }) => {
    dialog.close();
    const contest = roomContest(only.value) ?? citiesContest(state);
    tuner.openCity(roomCityPlace(city), contest, citiesEntry(state, contest), button);
  };

  // Shows the points of the contest picked, or of every city, its contests' own included: one may
  // have gone off the list since its contest began.
  const fill = () => {
    const contest = roomContest(only.value);
    const held = roomContests.flatMap(({ cities }) => cities);
    points = mapPoints(contest ? contest.cities : [...held, ...eligible]);
    for (const kind of Object.keys(MAP_NAMES_FROM)) {
      stage.querySelector(`.map-${kind}`).setAttribute("d", dots(kind));
    }
    const on = points.filter(({ city }) => citiesOn(state, city.name).length > 0);
    stage.querySelector(".map-on").setAttribute("d", on.map(({ x, y }) => `M${x} ${y}h0`).join(""));
    draw();
  };

  // Goes to a contest's cities, or back out to the whole country.
  const fit = () => {
    Object.assign(view, { x: MAP_SIZE.width / 2, y: MAP_SIZE.height / 2, zoom: 1 });
    if (only.value && points.length > 0) {
      const [xs, ys] = [points.map(({ x }) => x), points.map(({ y }) => y)];
      const [left, right] = [Math.min(...xs), Math.max(...xs)];
      const [top, bottom] = [Math.min(...ys), Math.max(...ys)];
      const { width, height } = stage.getBoundingClientRect();
      const room = Math.min(width / (right - left || 1), height / (bottom - top || 1));
      const zoom = (room * MAP_FIT_FILL) / scale();
      Object.assign(view, {
        x: (left + right) / 2,
        y: (top + bottom) / 2,
        zoom: Math.min(Math.max(zoom, 1), MAP_FIT_MAX),
      });
    }
    draw();
  };

  const open = async (opener) => {
    button = opener;
    const picked = only.value;
    only.replaceChildren(
      new Option("All cities", ""),
      ...citiesGroups().map(([label, contests]) =>
        citiesTag(
          "optgroup",
          { label },
          contests.map((contest) => {
            // Two contests can have one name.
            const when = citiesWhen(contest);
            return new Option(`${contest.label}, ${when[0].toLowerCase()}${when.slice(1)}`, contest.id);
          }),
        ),
      ),
    );
    only.value = roomContest(picked)?.id ?? "";
    only.closest("label").hidden = roomContests.length === 0;
    dialog.showModal();
    fill();
    fit();
    try {
      eligible = await mapCities();
      if (dialog.open) fill();
    } catch (error) {
      console.warn("The map could not load its cities:", error);
    }
  };

  only.addEventListener("change", () => {
    fill();
    fit();
  });
  for (const opener of room.querySelectorAll("[data-map]")) {
    opener.addEventListener("click", () => open(opener));
  }
  dialog.addEventListener("close", () => point(null));
  dialog.addEventListener("click", ({ target }) => {
    const step = target.closest("[data-zoom]")?.dataset.zoom;
    if (step) zoom(step === "in" ? MAP_ZOOM_STEP : 1 / MAP_ZOOM_STEP);
    else if (target === dialog || target.closest(".room-close")) dialog.close();
  });
  new ResizeObserver(() => dialog.open && draw()).observe(stage);

  stage.addEventListener(
    "wheel",
    (event) => {
      event.preventDefault();
      zoom(Math.exp(-event.deltaY * 0.002), event.clientX, event.clientY);
    },
    { passive: false },
  );
  // One pointer drags the map and two pinch it. One that stays put presses the city under it.
  const held = new Map();
  let moved = false;
  let touched = false;
  stage.addEventListener("pointerdown", (event) => {
    if (held.size === 0) moved = false;
    touched = event.pointerType !== "mouse";
    held.set(event.pointerId, event);
    stage.setPointerCapture(event.pointerId);
  });
  stage.addEventListener("pointermove", (event) => {
    const before = held.get(event.pointerId);
    if (!before) return event.pointerType === "mouse" && point(at(event, MAP_REACH), event.clientX, event.clientY);
    const [dx, dy] = [event.clientX - before.clientX, event.clientY - before.clientY];
    const other = [...held.values()].find(({ pointerId }) => pointerId !== event.pointerId);
    if (other) {
      const gap = ({ clientX, clientY }) =>
        Math.hypot(clientX - other.clientX, clientY - other.clientY) || 1;
      moved = true;
      zoom(
        gap(event) / gap(before),
        (event.clientX + other.clientX) / 2,
        (event.clientY + other.clientY) / 2,
      );
    } else {
      if (!moved && Math.hypot(dx, dy) < MAP_DRAG_PX) return;
      moved = true;
      view.x -= dx / scale();
      view.y -= dy / scale();
      point(null);
      draw();
    }
    held.set(event.pointerId, event);
  });
  for (const name of ["pointerup", "pointercancel"]) {
    stage.addEventListener(name, ({ pointerId }) => held.delete(pointerId));
  }
  // On the click, since closing the map any sooner leaves the click to what is under it.
  stage.addEventListener("click", (event) => {
    if (moved) return;
    const found = at(event, touched ? MAP_TOUCH_REACH : MAP_REACH);
    const { x, y } = toMap(event.clientX, event.clientY);
    const near = MAP_CROWDED / scale();
    const crowd = points.filter((city) => Math.hypot(city.x - x, city.y - y) < near);
    // A finger covers several cities at once, so a tap among them zooms in on them first.
    if (touched && crowd.length > 1 && view.zoom < MAP_ZOOM_MAX) {
      zoom(MAP_ZOOM_STEP, event.clientX, event.clientY);
    } else if (found) pick(found);
  });
  stage.addEventListener("pointerleave", () => point(null));
}
