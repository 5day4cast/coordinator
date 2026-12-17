// The Watch party's leaderboard: a contest's entries over the whole room, opened from the Cities
// panel. Each entry has its place, points and prize, and a box for each of its picks under the
// pick's city, which says more when pointed at or tapped. Pressing an entry opens it in the panel.

// How far the note on a pick stays from the window's edges, in pixels.
const BOARD_GAP = 8;

// The id of the contest whose leaderboard is open.
let boardShown = null;

function boardDialog(room) {
  return room.querySelector("#watchBoard");
}

function boardWire(room, state) {
  const dialog = boardDialog(room);
  const note = dialog.querySelector(".board-note");
  boardShown = null;
  // `state` changes and the panel with it.
  const open = (entry) => {
    Object.assign(state.panel, { contest: boardShown, entry });
    state.tab = "cities";
    dialog.close();
    roomSave(state);
    roomRender(room, state);
  };
  const explain = (box) => {
    note.hidden = !box;
    if (!box) return;
    note.replaceChildren(
      ...box.dataset.about.split("\n").map((line) => citiesTag("span", {}, line)),
    );
    const at = box.getBoundingClientRect();
    const size = note.getBoundingClientRect();
    const middle = at.left + at.width / 2 - size.width / 2;
    const left = Math.min(Math.max(BOARD_GAP, middle), window.innerWidth - size.width - BOARD_GAP);
    const above = at.top - size.height - BOARD_GAP;
    note.style.left = `${left}px`;
    note.style.top = `${above < BOARD_GAP ? at.bottom + BOARD_GAP : above}px`;
  };
  dialog.addEventListener("close", () => {
    boardShown = null;
    explain(null);
  });
  dialog.addEventListener("scroll", () => explain(null), true);
  dialog.addEventListener("pointerover", ({ target }) => explain(target.closest(".board-box[data-about]")));
  dialog.addEventListener("pointerleave", () => explain(null));
  dialog.addEventListener("click", ({ target }) => {
    if (target === dialog || target.closest(".board-close")) return dialog.close();
    const box = target.closest(".board-box[data-about]");
    // A finger has no other way to ask about a pick.
    if (box && touchScreen()) return explain(box);
    const row = target.closest("tr[data-entry]");
    if (row) open(row.dataset.entry);
  });
}

function boardOpen(room, state, contest) {
  boardShown = contest.id;
  const dialog = boardDialog(room);
  // Shown first, so that drawing it can measure whether its cities fit.
  dialog.showModal();
  boardRender(room, state);
  dialog.querySelector("[aria-current]")?.scrollIntoView({ block: "nearest" });
}

// A pick's icon: a high, a low or the wind.
function boardIcon(stat) {
  const icons = document.getElementById("watchPickIcons").content;
  return icons.querySelector(`[data-stat="${stat}"]`)?.cloneNode(true);
}

// What a pick's box says: what was picked, what has happened, and whether that can still change.
function boardAbout(pick) {
  const numbers = [
    pick.forecast && `Forecast ${pick.forecast}`,
    `Pick ${citiesCall(pick.call)}`,
    pick.now && `So far ${pick.now}`,
  ];
  const settled = ["is-right", "is-wrong"].includes(pick.mark);
  const changes = settled ? ", and it can't change" : pick.mark.startsWith("is-leaning") ? " right now" : "";
  return [
    `${pick.city} ${CITIES_STATS[pick.stat].toLowerCase()}`,
    numbers.filter(Boolean).join(" · "),
    citiesStanding(pick) + changes,
  ].join("\n");
}

// Draws the open leaderboard, again each time the panel's readings arrive.
function boardRender(room, state) {
  const contest = boardShown && roomContest(boardShown);
  if (!contest) return;
  const dialog = boardDialog(room);
  const board = citiesBoard(contest);
  const entries = citiesEntries(contest, board);
  const shown = citiesEntry(state, contest);
  const lines = entries.flatMap((row) => row.lines ?? []);
  const cities = contest.cities
    .map(({ name }) => name)
    .filter((name) => lines.some(({ city }) => city === name));
  const short = (name) => name.replace(/, [A-Z]{2}$/, "");

  dialog.querySelector("h2").textContent = `${contest.label} leaderboard`;
  dialog.querySelector(".board-about").textContent = [
    `${entries.length} ${entries.length === 1 ? "entry" : "entries"}`,
    citiesWhen(contest),
    "Press an entry to see its cities",
  ].join(" · ");
  const heads = [
    ["Place", "board-place"],
    ["Player", "board-player"],
    ...cities.map((city) => [short(city), "board-city"]),
    ["Points", "board-points"],
    ["Prize", "board-prize"],
  ];
  dialog
    .querySelector("thead tr")
    .replaceChildren(
      ...heads.map(([title, name]) => citiesTag("th", { scope: "col", class: name }, title)),
    );
  const focused = dialog.contains(document.activeElement)
    ? document.activeElement.closest("tr")?.dataset.entry
    : null;
  dialog.querySelector("tbody").replaceChildren(
    ...entries.map((row) => {
      const { entry, name, place, score, sats } = row;
      const beaten = !sats && place && entries.some((other) => other.sats && other.place === place);
      return citiesTag(
        "tr",
        { "data-entry": entry, "aria-current": entry === shown && "true", class: sats && "is-paid" },
        citiesTag("td", { class: "board-place" }, place ?? ""),
        citiesTag("td", { class: "board-player" }, citiesTag("button", { type: "button" }, name)),
        cities.map((city) =>
          citiesTag(
            "td",
            { class: "board-city", "data-city": short(city) },
            (row.lines ?? [])
              .filter((pick) => pick.city === city)
              .map((pick) =>
                citiesTag(
                  "span",
                  { class: `board-box ${pick.mark}`, "data-about": boardAbout(pick) },
                  boardIcon(pick.stat),
                  citiesTag("span", { class: "is-sr-only" }, boardAbout(pick).replaceAll("\n", ", ")),
                ),
              ),
          ),
        ),
        citiesTag("td", { class: "board-points" }, score ?? ""),
        citiesTag(
          "td",
          { class: "board-prize" },
          sats ? citiesSats(sats) : beaten && citiesTag("small", {}, "Behind on the tiebreak"),
        ),
      );
    }),
  );
  const scroller = dialog.querySelector(".board-scroll");
  scroller.classList.toggle("is-scrolling", scroller.scrollWidth > scroller.clientWidth);
  if (focused) dialog.querySelector(`tr[data-entry="${focused}"] button`)?.focus({ preventScroll: true });
}
