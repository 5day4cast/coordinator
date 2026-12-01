// A city's hourly forecast: its map painted hour by hour from NOAA's grid, and the chart under it
// for the category chosen. It rests a moment on the hour that category's picks turn on.
const HOURLY = {
  temp: {
    offset: 60,
    unit: "°",
    ramp: [
      [-20, 243, 217, 255], [0, 177, 91, 224], [20, 122, 63, 208], [28, 111, 102, 255],
      [32, 77, 134, 255], [38, 63, 180, 245], [44, 79, 214, 207], [50, 99, 214, 138],
      [56, 201, 220, 90], [62, 255, 210, 74], [70, 255, 173, 66], [80, 255, 125, 58],
      [90, 240, 74, 74], [100, 196, 40, 96], [112, 122, 20, 70],
    ],
  },
  wind: {
    offset: 0,
    unit: " kt",
    ramp: [
      [0, 36, 64, 143], [4, 68, 80, 180], [8, 122, 102, 214], [12, 180, 138, 242],
      [18, 228, 198, 255], [26, 255, 255, 255], [40, 255, 190, 120], [60, 255, 94, 116],
    ],
  },
};
const HOURLY_MISSING = 255;
const HOURLY_STEP = 420;
const HOURLY_REST = 1600;

function hourlyColor(ramp, value) {
  let i = 0;
  while (i < ramp.length - 2 && value > ramp[i + 1][0]) i++;
  const [from, to] = [ramp[i], ramp[i + 1]];
  const part = Math.min(1, Math.max(0, (value - from[0]) / (to[0] - from[0])));
  return [1, 2, 3].map((c) => Math.round(from[c] + (to[c] - from[c]) * part));
}

// The grid's values at one hour, each missing one taken from the nearest that has one.
function hourlyFrame(bytes, hour, cols, rows) {
  const cells = cols * rows;
  const frame = bytes.subarray(hour * cells, (hour + 1) * cells);
  const known = [];
  frame.forEach((value, i) => {
    if (value !== HOURLY_MISSING) known.push([i % cols, Math.floor(i / cols), value]);
  });
  if (known.length === 0) return null;
  return Array.from(frame, (value, i) => {
    if (value !== HOURLY_MISSING) return value;
    const [x, y] = [i % cols, Math.floor(i / cols)];
    let best = known[0];
    let least = Infinity;
    for (const cell of known) {
      const distance = (cell[0] - x) ** 2 + (cell[1] - y) ** 2;
      if (distance < least) [best, least] = [cell, distance];
    }
    return best[2];
  });
}

// A smooth curve through four evenly spaced values, between the second and third.
function hourlyCurve(a, b, c, d, part) {
  return b + 0.5 * part * (c - a + part * (2 * a - 5 * b + 4 * c - d + part * (3 * (b - c) + d - a)));
}

function paintHourlyGrid(canvas, frame, cols, rows, { offset, ramp }) {
  const { width, height } = canvas;
  const context = canvas.getContext("2d");
  const image = context.createImageData(width, height);
  const at = (x, y) =>
    frame[Math.min(rows - 1, Math.max(0, y)) * cols + Math.min(cols - 1, Math.max(0, x))];
  const colors = new Map();
  for (let y = 0; y < height; y++) {
    const gridY = ((y + 0.5) / height) * rows - 0.5;
    const top = Math.floor(gridY);
    for (let x = 0; x < width; x++) {
      const gridX = ((x + 0.5) / width) * cols - 0.5;
      const left = Math.floor(gridX);
      const row = (dy) =>
        hourlyCurve(at(left - 1, top + dy), at(left, top + dy), at(left + 1, top + dy), at(left + 2, top + dy), gridX - left);
      const value = Math.round(hourlyCurve(row(-1), row(0), row(1), row(2), gridY - top)) - offset;
      if (!colors.has(value)) colors.set(value, hourlyColor(ramp, value));
      image.data.set([...colors.get(value), 255], (y * width + x) * 4);
    }
  }
  context.putImageData(image, 0, 0);
}

// The country's outline in map units, from the map the page draws already.
let hourlyLand = null;
function loadHourlyLand(url) {
  hourlyLand ??= fetch(url)
    .then((response) => {
      if (!response.ok) throw new Error(`map outline: ${response.status}`);
      return response.text();
    })
    .then((svg) => {
      const land = new Path2D();
      for (const [, d, x, y] of svg.matchAll(/ d="([^"]+)" transform="translate\(([-\d.]+) ([-\d.]+)\)"/g)) {
        land.addPath(new Path2D(d), new DOMMatrix().translate(Number(x), Number(y)));
      }
      return land;
    })
    .catch((error) => {
      hourlyLand = null;
      throw error;
    });
  return hourlyLand;
}

function setupHourlyForecast(panel) {
  panel.dataset.ready = "true";
  const map = panel.querySelector(".hourly-map");
  const canvas = map.querySelector("canvas");
  const slider = panel.querySelector(".hourly-bar input");
  const play = panel.querySelector(".hourly-play");
  const charts = [...panel.querySelectorAll(".hourly-chart")];
  const tabs = [...panel.querySelectorAll(".hourly-tabs button")];
  const times = map.dataset.times.split(",").map(Number);
  const [cols, rows] = [Number(map.dataset.cols), Number(map.dataset.rows)];
  const [left, top, width, height] = map.dataset.view.split(",").map(Number);
  const bytes = (kind) => Uint8Array.from(atob(map.dataset[kind]), (c) => c.charCodeAt(0));
  const grids = { temp: bytes("temp"), wind: bytes("wind") };
  const labels = [...map.querySelectorAll(".station-pin-caption")].map((text) => ({
    text,
    temp: text.dataset.temp.split(","),
    wind: text.dataset.wind.split(","),
  }));
  const grid = document.createElement("canvas");
  [grid.width, grid.height] = [160, 120];

  // Each chart's places for the hours, and its axis in the reader's time zone.
  const long = times.at(-1) - times[0] > 36 * 3600;
  for (const chart of charts) {
    const svg = chart.querySelector("svg");
    chart.places = ["x", "y"].map((axis) => svg.dataset[axis].split(",").map((v) => (v === "" ? null : Number(v))));
    for (const text of chart.querySelectorAll("[data-time]")) {
      text.textContent = new Date(text.dataset.time * 1000).toLocaleString(
        undefined,
        long ? { weekday: "short", hour: "numeric" } : { hour: "numeric" },
      );
    }
  }

  let chart = charts[0];
  let hour = Number(chart.dataset.peak);
  let land = null;
  let playing = !matchMedia("(prefers-reduced-motion: reduce)").matches;
  let onScreen = false;
  let timer = null;

  const paint = () => {
    const kind = chart.dataset.kind;
    const context = canvas.getContext("2d");
    context.setTransform(1, 0, 0, 1, 0, 0);
    context.clearRect(0, 0, canvas.width, canvas.height);
    if (!land) return;
    const scale = canvas.width / width;
    context.setTransform(scale, 0, 0, scale, -left * scale, -top * scale);
    context.save();
    context.translate(0.65, 0.85);
    context.fillStyle = "rgb(2 8 36 / 0.75)";
    context.fill(land);
    context.restore();
    context.fillStyle = "#3a5cc4";
    context.fill(land);
    const frame = hourlyFrame(grids[kind], hour, cols, rows);
    if (!frame) return;
    paintHourlyGrid(grid, frame, cols, rows, HOURLY[kind]);
    context.save();
    context.clip(land);
    context.drawImage(grid, left, top, width, height);
    context.restore();
  };

  const show = (next) => {
    hour = next;
    const { kind } = chart.dataset;
    const at = new Date(times[hour] * 1000).toLocaleString(undefined, { weekday: "short", hour: "numeric" });
    map.querySelector(".hourly-time").textContent = at;
    for (const label of labels) {
      const value = label[kind][hour];
      label.text.textContent = value === "" ? "" : `${value}${HOURLY[kind].unit}`;
    }
    slider.value = hour;
    slider.setAttribute("aria-valuetext", at);
    const [x, y] = chart.places.map((axis) => axis[hour]);
    const now = chart.querySelector(".hourly-now");
    now.toggleAttribute("hidden", x === null);
    if (x !== null) {
      now.setAttribute("transform", `translate(${x} 0)`);
      now.querySelector("circle").setAttribute("cy", y);
    }
    paint();
  };

  const schedule = () => {
    clearTimeout(timer);
    if (!playing || !onScreen) return;
    timer = setTimeout(() => {
      if (!panel.isConnected) return;
      show((hour + 1) % times.length);
      schedule();
    }, hour === Number(chart.dataset.peak) ? HOURLY_REST : HOURLY_STEP);
  };
  const setPlaying = (on) => {
    playing = on;
    play.textContent = on ? "❚❚" : "▶︎";
    play.setAttribute("aria-label", on ? "Pause" : "Play");
    schedule();
  };
  const stopAt = (next) => {
    setPlaying(false);
    show(next);
  };

  // The colours this competition's hours use here, lowest to highest.
  const showScale = () => {
    const { offset, ramp, unit } = HOURLY[chart.dataset.kind];
    const values = grids[chart.dataset.kind].filter((value) => value !== HOURLY_MISSING);
    const [low, high] = values.length ? hourlyEnds(values).map((value) => value - offset) : [0, 0];
    const first = Math.max(0, ramp.findLastIndex(([value]) => value <= low));
    const last = ramp.findIndex(([value]) => value >= high);
    const stops = ramp.slice(first, (last < 0 ? ramp.length : last) + 1);
    panel.querySelector(".hourly-scale").replaceChildren(
      ...stops.map(([value, ...color]) => {
        const stop = document.createElement("span");
        const swatch = document.createElement("i");
        swatch.style.background = `rgb(${color.join(" ")})`;
        stop.append(swatch, `${value}${unit}`);
        return stop;
      }),
    );
  };

  const choose = (metric) => {
    chart = charts.find((candidate) => candidate.dataset.metric === metric);
    for (const candidate of charts) candidate.hidden = candidate !== chart;
    for (const tab of tabs) tab.setAttribute("aria-pressed", String(tab.dataset.metric === metric));
    showScale();
    show(Number(chart.dataset.peak));
    schedule();
  };

  for (const tab of tabs) tab.addEventListener("click", () => choose(tab.dataset.metric));
  play.addEventListener("click", () => setPlaying(!playing));
  slider.addEventListener("input", () => stopAt(Number(slider.value)));
  for (const candidate of charts) {
    const svg = candidate.querySelector("svg");
    const point = (event) => {
      const box = svg.getBoundingClientRect();
      const x = ((event.clientX - box.left) / box.width) * svg.viewBox.baseVal.width;
      let best = hour;
      let least = Infinity;
      candidate.places[0].forEach((place, i) => {
        if (place !== null && Math.abs(place - x) < least) [best, least] = [i, Math.abs(place - x)];
      });
      stopAt(best);
    };
    svg.addEventListener("pointerdown", point);
    svg.addEventListener("pointermove", (event) => {
      if (event.pointerType === "mouse" || event.buttons) point(event);
    });
  }
  new IntersectionObserver(([entry]) => {
    onScreen = entry.isIntersecting;
    schedule();
  }).observe(map);

  setPlaying(playing);
  choose(chart.dataset.metric);
  loadHourlyLand(map.querySelector(".fm-land").getAttribute("href").split("#")[0])
    .then((outline) => {
      land = outline;
      paint();
    })
    .catch((error) => console.warn("hourly forecast:", error));
}

// The least and greatest of many values.
function hourlyEnds(values) {
  let [low, high] = [values[0], values[0]];
  for (const value of values) {
    if (value < low) low = value;
    if (value > high) high = value;
  }
  return [low, high];
}

function setupHourlyForecasts() {
  for (const panel of document.querySelectorAll(".hourly:not([data-ready])")) setupHourlyForecast(panel);
}
