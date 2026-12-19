// Round 1 uses the same frozen bands and choices as every later round. A round's choices are
// the server's forecast cards (`forecast_choices`), one radio group for the page, which this
// script opens to the player who can pick and fills with their saved pick.
// Only checkout includes a payment. Subsequent saves use the paid entry id.
function setupStreak() {
  const mounted = new WeakMap();
  const dates = new Intl.DateTimeFormat(undefined, {
    weekday: "short", month: "short", day: "numeric", hour: "numeric", minute: "2-digit", timeZoneName: "short",
  });
  const when = value => dates.format(new Date(value));
  const metric = { temp_high: "High", temp_low: "Low", wind_speed: "Peak wind" };
  const unit = line => line.metric === "wind_speed" ? " kt" : "°F";
  const word = pick => pick.metric === "wind_speed"
    ? (pick.prediction === "not_under" ? "Windier" : "Calmer")
    : (pick.prediction === "not_under" ? "Warmer" : "Cooler");
  const same = (a, b) => a?.target === b?.target && a?.metric === b?.metric;
  const sameSide = (a, b) => same(a, b) && a?.prediction === b?.prediction;
  // Only format display text. Checkout verifies the original line against the oracle.
  const weather = value => Number(value.toFixed(2));
  // What a side needs against the forecast it is judged on, as `streak_target` says it.
  function need(line, prediction) {
    const warm = prediction === "not_under";
    const edge = weather(warm ? line.lower : line.upper);
    if (Math.abs(edge) < 0.05) return "the forecast or " + (warm ? "more" : "less");
    const off = Math.abs(edge).toFixed(1) + unit(line);
    if (warm) return (edge < 0 ? "no more than " + off + " under" : "at least " + off + " over") + " the forecast";
    return (edge > 0 ? "no more than " + off + " over" : "at least " + off + " under") + " the forecast";
  }
  function describe(pick, line, names) {
    const label = (names?.[pick.target] || pick.target) + " " + metric[pick.metric] + " · " + word(pick);
    return line ? label + " · wins at " + need(line, pick.prediction) : label;
  }
  const element = (tag, text, style) => {
    const node = document.createElement(tag);
    if (text) node.textContent = text;
    if (style) node.className = style;
    return node;
  };
  // A pick as the entry panel shows it: the city, the forecast and side, then what it needs,
  // its number large when today's forecast gives one (`44.7°F or more`).
  function show(summary, pick, city, needs, kicker) {
    const what = element("span", metric[pick.metric] + " · ", "streak-summary-what");
    what.append(element("b", word(pick), pick.prediction === "not_under" ? "is-warm" : "is-cool"));
    const wins = element("span", "Wins at ", "streak-summary-needs");
    const exact = needs.match(/^(\S+) (or more|or less)$/);
    if (exact) wins.append(element("b", exact[1]), " " + exact[2]);
    else wins.append(needs);
    summary.replaceChildren(...(kicker ? [element("span", kicker, "streak-summary-kicker")] : []),
      element("span", city, "streak-summary-city"), what, wins);
  }
  function button(label, action, style = "button is-light") {
    const node = element("button", label, style);
    node.type = "button";
    node.onclick = action;
    return node;
  }
  function link(label, href) {
    const node = element("a", label);
    node.href = href;
    return node;
  }
  function rule(config) {
    if (!config.strikes_allowed) return "A wrong pick resets your streak. No pick puts you out.";
    if (config.strikes_allowed === 1) return "A wrong pick or no pick puts you out.";
    return config.strikes_allowed + " wrong picks put you out, and so does no pick.";
  }
  function reminder(round, id, game) {
    const stamp = date => date.toISOString().replace(/[-:]/g, "").slice(0, 15) + "Z";
    return button("Add Round " + round.round_number + " deadline to calendar", () => {
      const lock = new Date(round.start_observation_date);
      const calendar = [
        "BEGIN:VCALENDAR", "VERSION:2.0", "PRODID:-//5day4cast//Weekly Streak//EN", "BEGIN:VEVENT",
        "UID:" + id + "-" + round.round_number + "@5day4cast.com", "DTSTAMP:" + stamp(new Date()),
        "DTSTART:" + stamp(new Date(lock - 3600000)), "DTEND:" + stamp(lock),
        "SUMMARY:" + game + " Round " + round.round_number + " picks close in one hour",
        "URL:" + location.origin + "/entries", "END:VEVENT", "END:VCALENDAR", "",
      ].join("\r\n");
      const url = URL.createObjectURL(new Blob([calendar], { type: "text/calendar" }));
      const download = link("Calendar", url);
      download.download = "streak-round-" + round.round_number + ".ics";
      download.click();
      setTimeout(() => URL.revokeObjectURL(url), 1000);
    }, "button is-text is-small");
  }
  // The round's forecast cards beside `host`: the entry form's, or the season page's.
  const cardsOf = host => (host.closest("form") || host.closest(".streak-season"))?.querySelector("#entryForecasts");
  const sides = host => [...(cardsOf(host)?.querySelectorAll('input[name="streak-pick"]') ?? [])];
  const picked = input => input && { target: input.dataset.target, metric: input.dataset.metric, prediction: input.value };

  async function mount(host, preserve = false) {
    const signer = isLoggedIn() ? session.nostrClient : null;
    const token = {};
    mounted.set(host, token);
    const active = () => host.isConnected && mounted.get(host) === token && signer === (isLoggedIn() ? session.nostrClient : null);
    const join = host.dataset.streakJoin;
    const id = join || host.dataset.streakSeason;
    const signup = host.dataset.streakSignup;
    // "Survivor Pool", or "Streak" for a season where a wrong pick only resets a streak.
    const game = host.dataset.weekly;
    const intro = host.querySelector("[data-streak-intro]");
    const form = host.closest("form");
    const previous = preserve && (form?.streakChoice?.pick || picked(sides(host).find(input => input.checked)));
    const summary = document.querySelector("[data-streak-summary]");
    const pay = document.getElementById("submitEntry");
    const panel = host.querySelector("[data-streak-content]");
    const reload = () => mount(host, true);
    // What the cards show: the round this player picks for, their pick, whether they can change
    // it now, and what to do when they do. `hidden` puts the cards away where nobody picks.
    // `relabel` rewords the pick once the cards, with today's numbers, arrive after it.
    let state = { round: null, selected: null, enabled: false, changed: null, hidden: false, relabel: null };
    const stale = element("p", "This week’s forecasts just changed. Refresh the page to pick from them.", "streak-hint");
    stale.hidden = true;
    function apply() {
      if (!active()) return;
      const cards = cardsOf(host);
      if (!cards) return;
      cards.hidden = state.hidden;
      const round = Number(cards.dataset.streakRound);
      stale.hidden = !state.enabled || !round || round === state.round;
      for (const input of sides(host)) {
        input.disabled = !state.enabled || !stale.hidden || !input.dataset.label;
        input.checked = sameSide(picked(input), state.selected);
      }
      if (state.enabled) state.relabel?.();
    }
    // The cards' side for a pick of their round, whose words carry today's numbers.
    const cardFor = pick => Number(cardsOf(host)?.dataset.streakRound) === state.round &&
      sides(host).find(input => sameSide(picked(input), pick));
    // The cards' own words for a pick of their round; else the line's.
    function label(pick, line, names) {
      return cardFor(pick)?.dataset.label || describe(pick, line, names);
    }
    host.streakSync = apply;
    host.streakChanged = input => {
      if (!state.enabled || !active()) return;
      state.selected = picked(input);
      state.changed?.(state.selected);
    };
    if (form) {
      form.streakChoice = null;
      form.showStreakReceipt = null;
      host.querySelector("h2").textContent = "Make your Round 1 pick";
      if (intro) intro.hidden = false;
      pay.hidden = false;
      summary.textContent = "Checking your Round 1 entry…";
    }
    apply();
    panel.replaceChildren(element("p", "Loading your season…"));
    if (!join && !signer) {
      panel.replaceChildren(element("p", "Log in to pick and see your results."), button("Log in", showLogin));
      if (signup) panel.append(link("Join " + game, signup));
      return;
    }
    const base = document.body.dataset.apiBase || location.origin;
    const api = base + "/api/v1/competitions/" + id + "/streak";
    const client = signer && new AuthorizedClient(signer, base);
    const options = { cache: "no-store", isActive: active };
    try {
      const response = client ? await client.get(api + "/me", options) : await fetch(api, { cache: "no-store" });
      if (!response.ok) throw new Error("Season unavailable");
      const data = await response.json();
      if (!active()) return;
      if (data.event_id !== id || !data.rounds.length) throw new Error("Season mismatch");
      const first = data.rounds[0];
      const ids = data.my_entry_ids || [];
      const config = data.streak;
      const names = data.station_names;
      panel.replaceChildren(stale);
      if (join) {
        const closed = first.status !== "upcoming" || Date.parse(first.open_at) <= Date.now();
        const full = ids.length >= Number(host.dataset.entryLimit);
        if (ids.length) panel.append(link("You’re in. See your season or change your pick", "/competitions/" + id + "/leaderboard"));
        if (full || closed) {
          if (intro) intro.hidden = true;
          pay.hidden = true;
          state = { ...state, hidden: true };
          apply();
          summary.textContent = full ? "Already entered. No payment needed." : "Entry has closed.";
          host.querySelector("h2").textContent = full ? "Your season" : "Entry has closed";
          if (!full) panel.append(link("See the season", "/competitions/" + id + "/leaderboard"));
          return;
        }
        const deadline = "You can change your pick until " + when(first.start_observation_date) + ".";
        panel.append(element("p", "Up to " + config.total_rounds + " weekly rounds. " + rule(config) + " " + deadline, "streak-time"));
        const showPick = (pick, line, kicker) => {
          const input = cardFor(pick);
          show(summary, pick, input?.dataset.city || names?.[pick.target] || pick.target,
            input?.dataset.needs || need(line, pick.prediction), kicker);
        };
        const changed = pick => {
          const line = pick && first.lines.find(line => same(line, pick));
          const text = line ? label(pick, line, names) : "";
          form.streakChoice = line ? { pick, line, label: text, signer, deadline, next: data.rounds[1] } : null;
          if (line) showPick(pick, line);
          else summary.textContent = "Pick a forecast and a side to continue.";
          pay.setAttribute("aria-disabled", String(!line || pay.disabled));
          if (line) document.getElementById("errorMessage")?.classList.add("hidden");
        };
        // The same choice, so a payment already under way still matches it.
        const relabel = () => {
          const choice = form.streakChoice;
          if (!choice) return;
          choice.label = label(choice.pick, choice.line, names);
          showPick(choice.pick, choice.line);
        };
        state = { round: 1, selected: previous || null, enabled: true, changed, hidden: false, relabel };
        apply();
        changed(state.selected);
        if (!first.lines.length) panel.append(element("p", "This round’s lines aren’t ready yet."), button("Refresh", reload));
        form.showStreakReceipt = (choice, confirmed) => {
          if (!active()) return;
          if (intro) intro.hidden = true;
          state = { ...state, enabled: false, hidden: true };
          apply();
          if (!confirmed) {
            summary.textContent = "Entered · Check your Round 1 pick";
            host.querySelector("h2").textContent = "Your seat is confirmed";
            panel.replaceChildren(element("p", "We couldn’t check your pick. Look at it before picks close. No new payment is needed."),
              link("Check Round 1", "/competitions/" + id + "/leaderboard"), reminder(first, id, game));
            return;
          }
          const next = choice.next;
          showPick(choice.pick, choice.line, "Round 1 saved");
          host.querySelector("h2").textContent = "Your Round 1 pick is in";
          panel.replaceChildren(element("strong", choice.label), element("p", choice.deadline),
            link("See your season or change your pick", "/competitions/" + id + "/leaderboard"));
          if (next) panel.append(element("p", "Round 2 opens " + when(next.open_at) + ". Come back through My entries to pick it."), reminder(next, id, game));
        };
        return;
      }
      const canJoin = signup && first.status === "upcoming" && Date.now() < Date.parse(first.open_at);
      if (!ids.length) {
        if (canJoin) {
          panel.append(element("p", "Pick Round 1 and pay once for the whole season."), link("Join " + game, signup));
        } else {
          panel.append(element("p", "This account has no entry here. If pools have formed, open yours from My entries."), link("My entries", "/entries"));
        }
      }
      const round = data.rounds.find(r => r.round_number === data.current_round);
      if (round) state = { ...state, round: round.round_number };
      const pickers = [];
      for (const [index, entry] of ids.entries()) {
        const block = element("article", null, "streak-personal");
        panel.append(block);
        if (ids.length > 1) block.append(element("h3", "Entry " + (index + 1) + " · " + entry.slice(-6)));
        const standing = data.standings.find(s => s.entry_id === entry);
        const mine = r => r.picks.find(p => p.entry_id === entry);
        if (standing && !standing.alive) {
          block.append(element("h2", "Out in Round " + standing.eliminated_round),
            element("p", standing.elimination_reason === "missed_pick" ? "You didn’t pick in time." : "You used your last strike."));
        } else if (!round) {
          block.append(element("h2", "Season complete"));
        } else {
          const n = round.round_number;
          const opening = n === 1 && round.status === "upcoming";
          const saved = mine(round) || (opening && data.opening_picks?.find(p => p.entry_id === entry)) || null;
          const line = saved && round.lines.find(line => same(line, saved));
          block.append(element("h2", "Round " + n + " of " + config.total_rounds));
          if (saved) block.append(element("strong", "Your pick · " + label(saved, line, names), "streak-saved"));
          if (round.status === "locked" || Date.now() >= Date.parse(round.start_observation_date)) {
            block.append(element("p", "Picks are locked. " + (saved ? "Waiting for the result." : "You made no pick.")));
            if (saved && !state.selected) state = { ...state, round: n, selected: saved };
          } else if (!opening && round.status !== "open") {
            block.append(element("p", "Picks open " + when(round.open_at)));
          } else if (!opening && !standing) {
            block.append(element("p", "Your pool is forming. Refresh in a moment or open My entries."), link("My entries", "/entries"));
          } else {
            block.append(element("p", (saved ? "You can change it until " : "Pick by ") + when(round.start_observation_date) + ". " + rule(config), "streak-time"));
            const picker = { entry, n, saved, block, message: element("p", null, "streak-hint") };
            picker.choose = button("Pick for this entry", () => choose(picker));
            picker.save = button(saved ? "Update pick" : "Save Round " + n + " pick", () => save(picker), "button is-primary");
            const actions = element("div", null, "streak-actions");
            if (round.lines.length) actions.append(picker.choose, picker.save);
            const next = saved ? data.rounds[n] : round;
            if (next) actions.append(reminder(next, id, game));
            block.append(actions, picker.message);
            pickers.push(picker);
          }
        }
        if (standing) block.append(element("p", config.strikes_allowed
          ? "Right picks " + standing.best_streak + " · Strikes " + standing.strikes + " of " + config.strikes_allowed
          : "Best streak " + standing.best_streak));
        for (const past of data.rounds.filter(r => r.status === "settled").reverse()) {
          const pick = mine(past);
          if (!pick && standing?.eliminated_round !== past.round_number) continue;
          const result = element("div", null, "streak-result");
          const outcome = { win: "Won", loss: "Lost", push: "Push" }[pick?.outcome] || "No pick";
          result.append(element("strong", "Round " + past.round_number + " · " + outcome));
          if (pick) {
            result.append(element("span", describe(pick, past.lines.find(line => same(line, pick)), names)));
            const reading = past.readings.find(r => same(r, pick));
            if (reading?.baseline != null && reading.observed != null) {
              result.append(element("span", "Final forecast " + weather(reading.baseline) + unit(pick) + " · Observed " + weather(reading.observed) + unit(pick) +
                (pick.outcome === "win" ? " · Margin +" + (pick.margin_tenths / 10).toFixed(1) : "")));
            } else if (pick.outcome === "push") result.append(element("span", "No verified reading, so this round doesn’t count."));
          }
          block.append(result);
        }
      }
      // The cards pick for one entry at a time; with more than one, its own button switches.
      function choose(picker) {
        for (const other of pickers) {
          other.choose.hidden = other === picker || pickers.length === 1;
          other.save.hidden = other !== picker;
          other.message.textContent = "";
        }
        state = { ...state, round: picker.n, selected: picker.saved, enabled: true, changed: pick => mark(picker, pick), hidden: false };
        apply();
        mark(picker, state.selected);
      }
      function mark(picker, pick) {
        const unchanged = sameSide(pick, picker.saved);
        picker.save.disabled = !pick || unchanged;
        picker.message.textContent = !pick ? "Pick a forecast and a side above." : unchanged ? "" : "Not saved yet · " + label(pick, null, names);
      }
      let saving = false;
      async function save(picker) {
        if (saving || !state.selected) return;
        const pick = state.selected;
        saving = true;
        picker.save.disabled = true;
        state = { ...state, enabled: false };
        apply();
        picker.message.textContent = "Saving…";
        try {
          const res = await client.post(api + "/rounds/" + picker.n + "/pick", { entry_id: picker.entry, ...pick }, options);
          const confirmed = await res.json();
          if (!active()) return;
          if (confirmed.entry_id !== picker.entry || confirmed.round_number !== picker.n || !sameSide(confirmed, pick)) throw new Error("Unconfirmed");
          reload();
        } catch {
          if (!active()) return;
          saving = false;
          state = { ...state, enabled: true };
          apply();
          picker.message.textContent = "Couldn’t confirm this pick. Refresh to check your saved pick and the deadline.";
          picker.save.disabled = false;
        }
      }
      if (pickers.length) choose(pickers[0]);
      else apply();
      if (canJoin && ids.length && ids.length < Number(host.dataset.entryLimit)) {
        panel.append(link("Add another entry", signup));
      }
      panel.prepend(button("Refresh season", reload, "button is-text is-small streak-refresh"));
    } catch {
      if (!active()) return;
      state = { ...state, enabled: false };
      apply();
      if (form) {
        form.streakChoice = null;
        summary.textContent = "Round 1 unavailable. No payment requested.";
      }
      panel.replaceChildren(element("p", "Couldn’t load the season. Check your connection or sign in again."), button("Try again", reload));
    }
  }
  function scan(force = false, preserve = false) {
    for (const host of document.querySelectorAll("[data-streak-join], [data-streak-season]")) {
      if (force || !mounted.has(host)) mount(host, preserve);
      else host.streakSync?.();
    }
  }
  document.addEventListener("change", event => {
    const input = event.target;
    if (!input?.matches?.('input[name="streak-pick"]')) return;
    input.closest("form, .streak-season")?.querySelector("[data-streak-join], [data-streak-season]")?.streakChanged?.(input);
  });
  document.addEventListener("htmx:after:swap", () => scan());
  document.body.addEventListener("fw:login", () => scan(true, true));
  document.body.addEventListener("fw:logout", () => scan(true));
  scan();
}
