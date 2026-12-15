// Round 1 uses the same frozen bands and choices as every later round.
// Only checkout includes a payment. Subsequent saves use the paid entry id.
function setupStreak() {
  const mounted = new WeakMap();
  const dates = new Intl.DateTimeFormat(undefined, {
    weekday: "short", month: "short", day: "numeric", hour: "numeric", minute: "2-digit", timeZoneName: "short",
  });
  const when = value => dates.format(new Date(value));
  const metric = { temp_high: "High temperature", temp_low: "Low temperature", wind_speed: "Wind speed" };
  const unit = line => line.metric === "wind_speed" ? " kt" : "°F";
  const side = { not_under: "Not Under", not_over: "Not Over" };
  const same = (a, b) => a?.target === b?.target && a?.metric === b?.metric;
  // Only format display text. Checkout verifies the original line against the oracle.
  const weather = value => Number(value.toFixed(2));
  function limit(line, prediction) {
    const lower = prediction === "not_under";
    const value = weather(lower ? line.lower : line.upper);
    if (value === 0) return "at or " + (lower ? "above" : "below") + " forecast";
    return (lower === (value < 0) ? "no more than " : "at least ") +
      Math.abs(value) + unit(line) + (value < 0 ? " below" : " above") + " forecast";
  }
  function describe(pick, line) {
    const label = [pick.target, metric[pick.metric], side[pick.prediction]].join(" · ");
    return line ? label + " · " + limit(line, pick.prediction) : label;
  }
  const element = (tag, text, style) => {
    const node = document.createElement(tag);
    if (text) node.textContent = text;
    if (style) node.className = style;
    return node;
  };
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
    if (!config.strikes_allowed) return "A loss resets your streak.";
    return config.strikes_allowed === 1 ? "One loss eliminates you." : config.strikes_allowed + " losses eliminate you.";
  }
  function reminder(round, id) {
    const stamp = date => date.toISOString().replace(/[-:]/g, "").slice(0, 15) + "Z";
    return button("Add Round " + round.round_number + " deadline to calendar", () => {
      const lock = new Date(round.start_observation_date);
      const calendar = [
        "BEGIN:VCALENDAR", "VERSION:2.0", "PRODID:-//5day4cast//Weekly Streak//EN", "BEGIN:VEVENT",
        "UID:" + id + "-" + round.round_number + "@5day4cast.com", "DTSTAMP:" + stamp(new Date()),
        "DTSTART:" + stamp(new Date(lock - 3600000)), "DTEND:" + stamp(lock),
        "SUMMARY:Streak Round " + round.round_number + " closes in one hour",
        "URL:" + location.origin + "/entries", "END:VEVENT", "END:VCALENDAR", "",
      ].join("\r\n");
      const url = URL.createObjectURL(new Blob([calendar], { type: "text/calendar" }));
      const download = link("Calendar", url);
      download.download = "streak-round-" + round.round_number + ".ics";
      download.click();
      setTimeout(() => URL.revokeObjectURL(url), 1000);
    }, "button is-text is-small");
  }
  function picker(host, round, names, initial, changed) {
    const lines = round.lines.filter(l => metric[l.metric] && Number.isFinite(l.lower) && Number.isFinite(l.upper));
    if (!lines.length) {
      host.append(element("p", "Lines aren’t available yet. Refresh to try again."));
      return;
    }
    const select = element("select");
    const label = element("label", "City and weather measure", "streak-line");
    for (const line of lines) {
      const name = names?.[line.target];
      select.add(new Option((name ? name + " (" + line.target + ")" : line.target) + " · " + metric[line.metric]));
    }
    select.selectedIndex = Math.max(0, lines.findIndex(l => same(l, initial)));
    label.append(select);
    const options = element("fieldset", null, "streak-options");
    const legend = element("legend");
    const group = "streak-" + crypto.randomUUID();
    function render(selected) {
      const line = lines[select.selectedIndex];
      legend.textContent = metric[line.metric] + " at " + line.target + " · How will it compare with the official forecast?";
      options.replaceChildren(legend);
      function choose(prediction) {
        changed(prediction ? { target: line.target, metric: line.metric, prediction } : null, line);
      }
      for (const [prediction, title] of Object.entries(side)) {
        const card = element("label");
        const input = element("input");
        input.type = "radio";
        input.name = group;
        input.value = prediction;
        input.checked = selected === prediction;
        input.onchange = () => choose(prediction);
        card.append(input, element("strong", title), element("span", "Wins if " + limit(line, prediction)));
        options.append(card);
      }
      choose(selected);
    }
    select.onchange = () => render(null);
    render(same(lines[select.selectedIndex], initial) ? initial.prediction : null);
    host.append(label, options, element("p", "Both sides win between these limits, including the endpoints.", "streak-hint"));
  }

  async function mount(host, preserve = false) {
    const signer = isLoggedIn() ? session.nostrClient : null;
    const token = {};
    mounted.set(host, token);
    const active = () => host.isConnected && mounted.get(host) === token && signer === (isLoggedIn() ? session.nostrClient : null);
    const join = host.dataset.streakJoin;
    const id = join || host.dataset.streakSeason;
    const signup = host.dataset.streakSignup;
    const intro = host.querySelector("[data-streak-intro]");
    const form = host.closest("form");
    const previous = preserve && form?.streakChoice?.pick;
    const summary = document.querySelector("[data-streak-summary]");
    const pay = document.getElementById("submitEntry");
    const panel = host.querySelector("[data-streak-content]");
    const reload = () => mount(host, true);
    if (form) {
      form.streakChoice = null;
      form.showStreakReceipt = null;
      host.querySelector("h2").textContent = "Make your Round 1 pick";
      if (intro) intro.hidden = false;
      pay.hidden = false;
      summary.textContent = "Checking your Round 1 entry…";
    }
    panel.replaceChildren(element("p", "Loading season…"));
    if (!join && !signer) {
      panel.replaceChildren(button("Log in to see your picks", showLogin));
      if (signup) panel.append(link("Join Streak", signup));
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
      panel.replaceChildren();
      if (join) {
        if (ids.length) {
          panel.append(link("You’re entered · View or edit your pick", "/competitions/" + id + "/leaderboard"));
          if (ids.length >= Number(host.dataset.entryLimit)) {
            if (intro) intro.hidden = true;
            pay.hidden = true;
            summary.textContent = "Already entered. No payment needed.";
            host.querySelector("h2").textContent = "Your season";
            return;
          }
        }
        host.querySelector("h2").textContent = "Make your Round 1 pick";
        if (first.status !== "upcoming" || Date.parse(first.open_at) <= Date.now()) {
          if (intro) intro.hidden = true;
          host.querySelector("h2").textContent = "Entry has closed";
          pay.hidden = true;
          summary.textContent = "Entry has closed.";
          panel.append(link("View season", "/competitions/" + id + "/leaderboard"));
          return;
        }
        const deadline = "Edit until " + when(first.start_observation_date) + ".";
        panel.append(element("p", "Up to " + config.total_rounds + " rounds · " + rule(config) + " " + deadline, "streak-time"));
        picker(panel, first, data.station_names, previous, (pick, line) => {
          const label = pick && describe(pick, line);
          form.streakChoice = pick ? { pick, line, label, signer, deadline, next: data.rounds[1] } : null;
          summary.textContent = label || "Choose your Round 1 pick to continue.";
          pay.setAttribute("aria-disabled", String(!pick || pay.disabled));
          if (pick) document.getElementById("errorMessage")?.classList.add("hidden");
        });
        if (!first.lines.length) panel.append(button("Refresh lines", reload));
        form.showStreakReceipt = (choice, confirmed) => {
          if (!active()) return;
          if (intro) intro.hidden = true;
          if (!confirmed) {
            summary.textContent = "Entered · Check your Round 1 pick";
            host.querySelector("h2").textContent = "Your seat is confirmed";
            panel.replaceChildren(element("p", "We couldn’t verify your pick. Check it before lock. No new payment is needed."),
              link("Check Round 1", "/competitions/" + id + "/leaderboard"), reminder(first, id));
            return;
          }
          const next = choice.next;
          summary.textContent = "Round 1 saved · " + choice.label;
          host.querySelector("h2").textContent = "Your Round 1 pick is in";
          panel.replaceChildren(element("strong", choice.label), element("p", choice.deadline),
            link("View season or change your pick", "/competitions/" + id + "/leaderboard"));
          if (next) panel.append(element("p", "Round 2 is scheduled for " + when(next.open_at) + ". Return through My entries if you advance."), reminder(next, id));
        };
        return;
      }
      const canJoin = signup && first.status === "upcoming" && Date.now() < Date.parse(first.open_at);
      if (!ids.length) {
        if (canJoin) {
          panel.append(element("p", "Pick Round 1 and pay once for the season."), link("Join Streak", signup));
        } else {
          panel.append(element("p", "No entry here for this account. If pools have formed, open yours from My entries."), link("My entries", "/entries"));
        }
      }
      for (const [index, entry] of ids.entries()) {
        const block = element("article", null, "streak-personal");
        panel.append(block);
        if (ids.length > 1) block.append(element("h3", "Entry " + (index + 1) + " · " + entry.slice(-6)));
        const standing = data.standings.find(s => s.entry_id === entry);
        const round = data.rounds.find(r => r.round_number === data.current_round);
        const mine = r => r.picks.find(p => p.entry_id === entry);
        if (standing && !standing.alive) {
          block.append(element("h2", "Eliminated in Round " + standing.eliminated_round),
            element("p", standing.elimination_reason === "missed_pick" ? "You missed the pick deadline." : "You used your last strike."));
        } else if (!round) {
          block.append(element("h2", "Season complete"));
        } else {
          const n = round.round_number;
          const opening = n === 1 && round.status === "upcoming";
          const saved = mine(round) || (opening && data.opening_picks?.find(p => p.entry_id === entry));
          block.append(element("h2", "Round " + n + " of " + config.total_rounds));
          if (saved) block.append(element("strong", "Saved · " + describe(saved, round.lines.find(line => same(line, saved))), "streak-saved"));
          if (round.status === "locked" || Date.now() >= Date.parse(round.start_observation_date)) {
            block.append(element("p", "Picks locked. " + (saved ? "Waiting for the result." : "No pick recorded.")));
          } else if (!opening && round.status !== "open") {
            block.append(element("p", "Picks open " + when(round.open_at)));
          } else if (!opening && !standing) {
            block.append(element("p", "Your pool is forming. Refresh in a moment or open My entries."), link("My entries", "/entries"));
          } else {
            block.append(element("p", (saved ? "Edit until " : "Pick by ") + when(round.start_observation_date) + ". " + rule(config) + " Miss a pick and you’re out.", "streak-time"));
            let selected;
            let saving = false;
            const message = element("p", null, "streak-hint");
            const save = button(saved ? "Update pick" : "Save Round " + n + " pick", async () => {
              if (saving || !selected) return;
              const pick = selected;
              saving = true;
              save.disabled = true;
              const controls = block.querySelectorAll("select, fieldset");
              controls.forEach(control => { control.disabled = true; });
              message.textContent = "Saving…";
              try {
                const res = await client.post(api + "/rounds/" + n + "/pick", { entry_id: entry, ...pick }, options);
                const confirmed = await res.json();
                if (!active()) return;
                if (confirmed.entry_id !== entry || confirmed.round_number !== n || !same(confirmed, pick) || confirmed.prediction !== pick.prediction) throw new Error("Unconfirmed");
                reload();
              } catch {
                if (!active()) return;
                message.textContent = "Couldn’t confirm this pick. Refresh to check the saved pick and deadline.";
                saving = false;
                controls.forEach(control => { control.disabled = false; });
                save.disabled = !selected;
              }
            }, "button is-primary");
            picker(block, round, data.station_names, saved, pick => {
              selected = pick;
              const unchanged = pick && saved && same(pick, saved) && pick.prediction === saved.prediction;
              save.disabled = !pick || unchanged;
              message.textContent = !pick ? "Choose a side to save your pick." :
                unchanged ? "" : "Unsaved changes";
            });
            const next = saved ? data.rounds[n] : round;
            const actions = element("div", null, "streak-actions");
            if (round.lines.length) actions.append(save);
            if (next) actions.append(reminder(next, id));
            block.append(actions, message);
          }
        }
        if (standing) block.append(element("p", "Best streak · " + standing.best_streak + (config.strikes_allowed ? "   |   Strikes · " + standing.strikes + "/" + config.strikes_allowed : "")));
        for (const past of data.rounds.filter(r => r.status === "settled").reverse()) {
          const pick = mine(past);
          if (!pick && standing?.eliminated_round !== past.round_number) continue;
          const result = element("div", null, "streak-result");
          result.append(element("strong", "Round " + past.round_number + " · " + (pick ? pick.outcome : "Missed")));
          if (pick) {
            result.append(element("span", describe(pick, past.lines.find(line => same(line, pick)))));
            const reading = past.readings.find(r => same(r, pick));
            if (reading?.baseline != null && reading.observed != null) {
              result.append(element("span", "Forecast " + weather(reading.baseline) + unit(pick) + " · Observed " + weather(reading.observed) + unit(pick) +
                (pick.outcome === "win" ? " · Margin +" + (pick.margin_tenths / 10).toFixed(1) : "")));
            } else if (pick.outcome === "push") result.append(element("span", "No verified reading. Your streak is unchanged."));
          }
          block.append(result);
        }
      }
      if (canJoin && ids.length && ids.length < Number(host.dataset.entryLimit)) {
        panel.append(link("Add another entry", signup));
      }
      panel.prepend(button("Refresh season", reload, "button is-text is-small streak-refresh"));
    } catch {
      if (!active()) return;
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
    }
  }
  document.addEventListener("htmx:after:swap", () => scan());
  document.body.addEventListener("fw:login", () => scan(true, true));
  document.body.addEventListener("fw:logout", () => scan(true));
  scan();
}
