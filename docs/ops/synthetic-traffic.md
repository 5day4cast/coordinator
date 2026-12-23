# Synthetic entry traffic

Use synth to test staggered players, abandoned entries, and duplicate or late submissions. Each run records its scenario, seed, timing bounds, and resolved player plan before competition creation.

The default scheduler runs only `queued_one_pool`. It plans 20 entries in one pool with a hard cap of 20 tickets. First place receives 70% and second receives 30% at that size.

Registration stays open until its deadline. The queue needs at least three complete entries to form a pool. Paid tickets without completed entries do not meet that minimum. Fewer than three complete entries cancel the queue and leave its paid escrows for refund tracking.

The competition's existing payout rule gives the winner the whole pot below ten players. With ten through twenty players, it pays two places. Fee checks can require more than three players before a formed pool funds.

To keep both formats open, set `scheduler.keep_open.lane` to a dedicated `queued_one_pool` lane and `scheduler.keep_open.streak_lane` to a dedicated `queued_streak` lane with Streak settings. Both lanes use interval scheduling and `fill = "backfill"`. Synth checks each format separately and starts its replacement before the last available signup closes. Without `streak_lane`, any open competition still counts toward the single target. Upgrade synth before enabling the new setting.

Other scenarios remain available for manual runs or explicit schedules, including `queued_streak` and `streak_lifecycle` for multi-round weekly Streak / Survivor pools (configurable per lane via `[scheduler.lanes.streak]` with `total_rounds`, `round_interval_secs`, `observation_window_secs`, and `strikes_allowed`; defaults to a 3-round, 48h-interval, 1-strike season where synthetic players submit empty upfront entries and then submit Round 1 `avoid_tail` picks once the pool reaches `awaiting_attestation`). Existing runs continue their payout and refund tracking when their lanes are removed. Two-place competitions require the matching coordinator and Keymeld capacity releases before this default is deployed.

These scenarios can pay real entries from the configured node. The remote CLI asks for confirmation unless `--yes` is supplied.

## Control scenarios

Use **Scenarios** on the Synth dashboard to pause or enable each scenario. The table shows its configured lanes or **Manual only**, its recent results, and its last run. Changes are stored in Synth's database and survive service restarts.

Pause stops new scheduled and manual runs of that scenario. Runs already recorded continue, including entry payments, payout tracking, and refunds. Enabling a scenario permits the next scheduled run; it does not start one immediately or add a manual-only scenario to the scheduler. Browser controls use the dashboard's existing HTMX script and operator-write protection.

## Select eligible stations

For opt-in daily station and category recommendations, see [Daily recommendations](../../crates/coordinator-weather/README.md).

Every new Synth competition checks Oracle's `/stations/eligible` endpoint. Scheduled lanes and manual scenario triggers rank eligible stations by forecast weather. A lane without a `picker` block uses weather selection. `mode = "fixed"` or `candidates = "configured"` restricts selection to configured stations that are also eligible.

The **Create competition** form preserves the operator's station choices and checks each against the eligible list. Each selected station must have a forecast in the requested observation window. Missing eligibility, an empty list, or insufficient forecast data stops creation before entry payments. Synth does not substitute stations from the general station directory. Successful eligibility responses are cached for up to ten minutes; failed requests are retried on the next attempt.

When the observation window starts in the future and lasts 1 to 48 whole hours, a lane reads the eligible stations and their forecasts in one request to Oracle's `/stations/eligible/forecasts` (Oracle 2.7.0 and later). Longer windows, and Oracles without that endpoint, use the eligible list and forecast batches of 50 stations. All lanes share four Oracle requests in flight. A request Oracle sheds (503), a 429, another server error or a transport error is tried up to four times, waiting 2, 4 and 8 seconds plus up to a second of jitter.

After synth starts, each lane's first run waits 45 seconds more than the lane before it. If a lane's run creates no competition, because its stations could not be picked or confirmed or the coordinator refused creation, the attempt is recorded as a failed run with the step it failed at (`pick_stations`, `plan_run` or `create_competition`) and counted in `synth_scenario_runs_total`. The lane tries again five minutes later, up to three times, and counts each retry in `synth_lane_start_retries_total{lane}`. A retry is skipped if the lane started another run meanwhile, or if it would leave less than half of an aligned lane's entry window. A failed start does not hold back the keep-open check, which starts the keep-open lane again at its next check when nothing else is open.

Oracle 2.9.1 coverage evidence is required. Synth checks the requested history and
window, report freshness, coverage timestamp, and forecast extent before selection.
These checks also run against locally cached lists. Missing or expired evidence
stops creation before players pay.

Stations whose latest window needs no missed-report allowance rank first.
Weather scores and the airport preference rank stations within that coverage group.
Each saved selection includes its clean-day count and largest recent report gap.

Weather selection skips storms. A forecast is storm-strength when its strongest wind is at least 45 mph and at least 2 inches of rain fall across the window. Snow and ice do not count toward it. Synth leaves out every station with a storm-strength forecast and every station within 300 km of one. Stations a lane cannot pick still count as storm sources: those it used recently, and those no longer reporting. Scores are scaled after the storm stations are removed. Stations in a landfalling tropical storm stop reporting, and their competitions cannot settle. Wind alone does not identify a storm: a mountain-summit station forecast at over 90 mph reported throughout. The run page lists the stations left out and the strongest storm forecasts. Each lane can change the thresholds below its `[[scheduler.lanes]]` entry, or set `enabled = false` to turn the guard off. The defaults are:

```toml
[scheduler.lanes.picker.storm]
enabled = true
wind_mph = 45
rain_in = 2.0
radius_km = 300
```

The default eligibility lookback is three days. Eligibility describes recent coverage; it cannot guarantee future reports. Settlement still waits for the Oracle's observation and coverage checks. Use the saved weather selection and the competition's Oracle event to investigate a delay.

## Authorize operator writes

Browser writes require an allowed Origin and the dashboard's CSRF nonce. The dashboard adds the nonce automatically.
Cross-origin forms and browser requests without the nonce receive HTTP 403 before a run or payment starts.

Configure the public origin when a reverse proxy changes the Host header. Include the public port:

```toml
[server]
allowed_origins = ["https://synth.lab.tee8z.fyi:9443"]
# Optional: needed only for programmatic writes, including the remote CLI.
operator_token_file = "/run/secrets/synth-operator-token"
```

Without `allowed_origins`, synth compares the Origin with the request Host. It ignores forwarded headers.
The operator network must continue to restrict dashboard access. The CSRF nonce does not replace that access restriction.

Use a randomly generated token of at least 32 characters. Set `SYNTH_OPERATOR_TOKEN_FILE` or pass `--operator-token-file` to the remote CLI.
Programmatic POST requests require `Authorization: Bearer <token>` and must omit browser Origin and Fetch Metadata headers.
Without `operator_token_file`, programmatic writes are disabled. Browser controls and scheduled runs remain available.

## Limit ticket payments

`defaults.max_ticket_fees_sats` limits the total coordinator and network fees above the configured `entry_fee`. Its default is 1,000 sats.
For example, a 5,000-sat stake can pay a ticket of at most 6,000 sats. LND routing fees retain their separate configured cap.

Before payment, synth verifies the signed BOLT11 amount, hash, expiry, and paying-node network. It also checks the planned stake and fee cap.
Amountless invoices, fractional-sat mismatches, and arithmetic overflows fail before payment.
The entry trace stores the exact canonical invoice and validated values before LND receives the payment request.

## Recover uncertain rebalances

Scheduled and manual rebalances share one admission guard. A concurrent trigger fails before reading balances or creating invoices.
Run one synth process per database. The guard coordinates tasks within that process; it is not a distributed lease.

Each Lightning rebalance saves its invoice and payment hash before sending. A pending intent prevents replacement invoices for that leg across restarts.
The dashboard shows an uncertain result when the send response cannot establish the outcome.

On the next trigger, synth queries LND for the saved hash before reading balances:

| LND result | Action |
| --- | --- |
| Succeeded with the expected hash and amount | Record the transfer as moved. |
| Definitively failed | Record failure and release the intent. |
| Never initiated, with the invoice expired | Record failure and release the intent. |
| In flight, unavailable, or not initiated before expiry | Keep the intent pending and issue no replacement. |

A reconciliation pass does not also start a replacement on that leg. Subsequent passes read balances again before calculating another payment.
Keep LND payment history available until pending intents resolve. Do not delete pending database rows to retry an uncertain payment.
This recovery protocol covers Lightning channel rebalances. On-chain top-ups retain their existing confirmation handling.

Wallet reads for automatic top-ups respect ark-swapd's `Retry-After` response on HTTP 429 or 503.
Synth adds jitter and makes at most three attempts within four minutes, including request timeouts.
These reads remain background work under the shared GetVtxos budget.
Other failures return immediately for investigation.

The legacy `rebalance.arkade` top-up uses the wallet's payable balance.
Coins too close to expiry cannot hide a shortfall that blocks new entries.
Confirmed boarding coins and the settlement interval still prevent duplicate top-ups.

## Refill the Ark swap wallet

ark-swapd pays each Arkade escrow from its own Ark wallet, so the wallet only drains. `[ark_refill]` sends it coins on-chain from an LND payer. It is off by default:

```toml
[ark_refill]
enabled = true
low_water_sats = 100000     # refill when payable + boarding + an unshown refill fall below this
target_sats = 400000        # send enough to reach this
max_send_sats = 500000      # per refill
max_daily_sats = 1500000    # over any 24 hours
min_interval_secs = 1800    # between refills, including refused ones
check_interval_secs = 300

[ark_refill.ark_swap]       # where the wallet is read
url = "http://127.0.0.1:9737"
token_file = "/run/secrets/ark-swap.token"

[ark_refill.lnd]            # the payer
rest_url = "https://127.0.0.1:8080"
macaroon_file = "/run/secrets/ark-refill.macaroon"
tls_cert_file = "/run/secrets/payer-tls.cert"
sat_per_vbyte = 2           # optional; LND estimates a rate when unset
```

The payer's macaroon needs `onchain:read`, `onchain:write` and `info:read`, and nothing else. Bake one with `lncli bakemacaroon onchain:read onchain:write info:read`.

Each check reads `GET /v1/wallet` on ark-swapd. It sends nothing while coins wait at the boarding address, while synth's last refill is unconfirmed or not yet shown by ark-swapd, within `min_interval_secs` of the last attempt, or when the send would pass `max_daily_sats`. Otherwise it checks that the boarding address belongs to the payer's network and calls `POST /v1/transactions` with the label `synth-ark-refill`.

Each refill is saved before the send. A refill whose response was lost stays pending, and the next check looks for it in the payer's wallet by label, address and amount. A refill missing from the payer's wallet after an hour is recorded as dropped. One that confirmed but that ark-swapd has not shown after six hours is recorded as unseen. Neither holds back the next refill.

While `ark_refill` is enabled, `rebalance.arkade` sends nothing. The dashboard's Ark wallet card shows the wallet, the last refill and the next check, and pauses refills as a scenario is paused. `/ark-refill` lists every refill.

Synth exports `synth_ark_refill_total`, `synth_ark_refill_sat_total`, `synth_ark_refill_last_success_timestamp_seconds` and `synth_ark_refill_failures_total`. The coordinator exports the wallet itself at each read: `coordinator_ark_wallet_sat{balance="payable|boarding|expiring|recoverable"}`, `coordinator_ark_wallet_earliest_expiry_timestamp_seconds`, `coordinator_ark_wallet_last_board_success_timestamp_seconds`, `coordinator_ark_wallet_last_board_failure_timestamp_seconds` and `coordinator_ark_wallet_read_timestamp_seconds`. A value ark-swapd did not report reads `NaN`.

## Configure entry timing

```toml
[defaults]
users = 20
max_ticket_fees_sats = 1000
entry_window_secs = 1200
observation_windows_secs = [86400]
lightning_address = "player@example.org"

[defaults.entry_timing]
arrival = { min_secs = 0, max_secs = 90 }
before_payment = { min_secs = 5, max_secs = 60 }
before_submit = { min_secs = 10, max_secs = 120 }
deadline_margin_secs = 60

[scheduler]
enabled = true
interval_secs = 3600
scenarios = ["queued_one_pool"]
```

All ranges are inclusive seconds. Each player receives separate samples from the run's seeded random generator.

| Field | Meaning |
| --- | --- |
| `arrival` | Delay from competition creation before requesting a ticket. |
| `before_payment` | Wait after ticket registration, before payment. |
| `before_submit` | Wait after payment, before entry submission. |
| `deadline_margin_secs` | Time reserved before the entry deadline. Payment also reserves the backend's 60-second invoice cutoff. |

The maximum arrival and payment waits must fit before the invoice cutoff. All three maximum waits and the margin must fit inside the entry window.

Execution checks the actual competition deadline before payment and submission. Network delays can still cause a run to fail its deadline checks.

Entry windows must be 61–86,400 seconds. Observation windows must be 1–604,800 seconds.

The unpaid ticket reservation lasts 600 seconds. Both abandonment cases extend shorter entry windows before recording the run.

The minimum extended window is `600 + maximum arrival + maximum payment wait + maximum submission wait + max(margin, 60) + 120` seconds.

The example's 1,200-second entry window exceeds its 1,050-second minimum. The saved configuration contains the effective entry window.

## Select cases

| Case | Expected behavior |
| --- | --- |
| `full_lifecycle` | All players register, pay, and submit. The money tracker follows settlement afterward. |
| `abandoned_unpaid` | One player leaves without paying. A replacement reuses the seat after its reservation expires. |
| `paid_abandonment` | One player pays but does not submit. Its paid seat remains unavailable after the unpaid reservation period. Cancellation must refund paid tickets. |
| `duplicate_submission` | One player repeats the same entry submission. The duplicate must not create another entry. |
| `late_submission` | One player pays, then submits after entry closes. The submission must fail; cancellation must refund paid tickets. |
| `escrow_refund` | An intentionally unfilled competition cancels and refunds its paid tickets. |
| `queued_split` | 27 players enter a queued competition with pools of 2 to 25. When registration closes it must form `ceil(27 / 25)` pools whose sizes differ by at most one and which hold every entry exactly once. Each pool is then followed to funding and on to awaiting its attestation. |
| `queued_one_pool` | 20 players enter one capped queue by default. At closing, at least 3 complete entries form one pool. The largest pool pays first 70% and second 30%. |
| `queued_too_few` | 2 players enter a queued competition that needs 3 per pool. It must be cancelled without pools and refund both escrows to the players' Lightning Address. |
| `queued_leftover_refund` | 4 players pay into a queued competition and one never submits an entry. The pool must form from the 3 complete tickets and run, and the incomplete ticket must be refunded from the queue. |
| `stress_full_pool` | Players, 25 by default, arrive in a burst for a competition at the pool cap of 25 seats. See [Stress a full pool](#stress-a-full-pool). |

The planner chooses one exceptional player for each named behavior case. Other players follow the complete-entry plan.

Cases that require escrow refunds need a configured payer and a Lightning Address. These prerequisites are checked before competition creation.

Queued cases need both too, since every queued entry waits in an Arkade escrow and names the Lightning Address it is refunded to. Each queued case sets its own player count; `--queue-players` changes how many players enter completely, and `--max-pool-players` the largest pool. For example, `--queue-players 5 --max-pool-players 3` splits into pools of 3 and 2 with five payments instead of 27. Queued cases keep an entry window of at least 300 seconds, and 600 for `queued_split`.

A pool whose kickoff batch fails is not covered yet. It needs an operator test hook on the coordinator that fails one pool's batch.

The money tracker follows the queue and each child pool. Authenticated entry lists assign submitted tickets to their pools. Saved assignments survive coordinator outages and synth restarts. Unassigned paid tickets remain on the queue for refund tracking. Conflicting or missing placement evidence prevents a successful money verdict.

Each pool keeps its own settlement, payout receipts, refunds, and transaction evidence. The run succeeds only after every tracked payment reaches a verified final outcome. Run details and exports show pool identities and separate ledgers.

Tracking deadlines use the latest observation, signing, contract-expiry, and escrow-refund terms, plus the configured grace period. The parent keeps the latest child deadline. Expected settlement can therefore continue beyond eight hours. Unverified trails remain eligible for later checks. The database migration reopens historical unverified and timed-out trails.

Scheduled runs cycle through every scenario at one observation duration, then advance to the next duration. Every configured case receives every configured duration.

The scheduler waits `interval_secs` after each run finishes. Settlement tracking continues separately.

## Start or replay a run

Start a manual case with explicit bounds:

```sh
synth run duplicate-submission \
  --url "$SYNTH_URL" --operator-token-file "$SYNTH_OPERATOR_TOKEN_FILE" \
  --users 3 --seed 42 \
  --entry-window-secs 1200 --observation-window-secs 7200 \
  --arrival-min-secs 0 --arrival-max-secs 90 \
  --before-payment-min-secs 5 --before-payment-max-secs 60 \
  --before-submit-min-secs 10 --before-submit-max-secs 120 \
  --deadline-margin-secs 60 --wait --timeout 8h
```

Use the recorded seed, scenario, users, timing bounds, and observation duration to replay a plan. The same inputs reproduce player waits and weather picks.

A replay creates new identifiers and timestamps. Network timing and weather outcomes can differ.

The direct operator command `coord synth run` accepts the same timing flags. The dashboard lists all supported cases from the runner's scenario registry.

## Create a competition by hand

The dashboard's "Create a competition" form, above the live panels, makes one competition the way the scenarios make theirs. It is recorded as a `manual_competition` run, so the money tracker follows it like any other run.

| Field | Default | Rule |
| --- | --- | --- |
| Stations | All configured stations | 1 to 50 distinct IDs; add others as free text, separated by commas or spaces. |
| Entry fee | `defaults.entry_fee` | At least 1 sat. |
| Entry window | 1 hour | 61 seconds to 24 hours. |
| Observation window | The first configured window the oracle attests | One of `defaults.observation_windows_secs`, and 24 hours to 7 days or a 12-hour UTC half. A 12-hour window starts at the next 00:00 or 12:00 UTC after the entry window. |
| Seats | The pool cap, 25 | 2 to 25. |
| Listed | Unlisted | Listed puts the oracle event on the public list. |
| Fill with synth players | 0 | Up to the seats. |

With 0 players the competition is created and left open for people. With more, synth's players arrive spread over the entry window, using the configured entry timing, and pay from the configured node.
They are refused before anything is recorded while the coordinator pauses entries for network fees or the Arkade server.

The form waits up to a minute for the coordinator, then shows the competition's link and id, or the coordinator's refusal in its own words.
The CLI posts the same form:

```sh
synth run manual-competition \
  --url "$SYNTH_URL" --operator-token-file "$SYNTH_OPERATOR_TOKEN_FILE" \
  --stations KDEN,KJFK --entry-window 1h --window 1d [--players 5] \
  [--entry-fee 5000] [--seats 25] [--listed] --yes
```

No schedule or lane runs `manual_competition`.

## Stress a full pool

`stress_full_pool` pushes one competition to its upper bound. It creates a competition with as many seats as the coordinator gives one pool (25), unlisted unless the lane sets `unlisted = false`. Then `users` players arrive at random within `burst_window_secs` of its creation.
At most `concurrency` players at a time request a ticket, register, pay and submit, with no wait between steps. A refused player tries again after a short backoff, up to `retries` times.

Each player's step records how long each of its steps took and every refusal, with the HTTP status and the coordinator's message. The `stress_entries` step counts players admitted and refused, by reason, and names the slowest step.
The run passes when at least `min_admitted` players got in, the competition kicked off with all of them, and its money settled like `full_lifecycle`. Otherwise `stress_result` fails with the counts.

A player who has started paying never pays again, and a paid ticket holds its seat. The run pays for at most 25 tickets of at most `entry_fee + max_ticket_fees_sats` each, plus LND routing fees.
With the defaults' 1,000-sat entry fee and 1,000-sat fee cap, that is 50,000 sats.
Before creating anything, the run refuses to start if the coordinator's fee for a ticket now plus its network fee is above `max_ticket_fees_sats`. Synth's LND client reads no wallet balance, so the node's balance is not checked; keep the payer funded for the maximum.

It is off by default: no default schedule includes it. Run it from the dashboard or `synth run stress-full-pool`, or give it a lane of its own:

```toml
[[scheduler.lanes]]
name = "stress"
scenarios = ["stress_full_pool"]
interval_secs = 604800
entry_window_secs = 3600
observation_windows_secs = [86400]
# Set false to list its competitions on the oracle; only a lane of stress runs may.
unlisted = true

[scheduler.lanes.stress]
users = 25
burst_window_secs = 60
concurrency = 10
retries = 3
min_admitted = 25
```

The burst must end at least 180 seconds before entries close. Every setting is optional; the values shown are the defaults.

## Preserve older configurations

Without `scheduler.scenarios`, synth uses `scheduler.scenario`. Its default is `queued_one_pool`. An explicit scenario or lane list retains its configured cases.

The default player band contains only 20 players. Set `defaults.players.bands` explicitly to vary counts. The default queued scenario draws at least three players and refuses plans that exceed its entry cap.

Without timing fields, all waits and the configured margin remain zero. Existing single-scenario schedules retain observation-duration rotation.

The scalar `defaults.observation_window_secs` remains supported. The plural field accepts either a scalar or a list.

An omitted seed is generated before the run is saved. Set `defaults.seed` for a reproducible scheduled sequence; each successive run increments that seed.
The sequence restarts when synth restarts, except in a lane that carries on from a resumed run (see below).

## Resume runs after a restart

At startup, synth carries on each run the last shutdown left running from its last finished step. Finished steps stand as saved. Waits on the coordinator run again and return at once for states already reached. Entries that had not started run as planned, at their planned arrival times. An entry that stopped before payment, holding a ticket it had not paid, starts again with a new ticket, under a new entry id once the old one is too old to pay for. An entry that reached payment is never paid again. Synth checks whether its ticket is paid. For a normal entry, Synth saves the exact submission body before payment. After restart, it checks for an accepted entry, then submits that saved body if registration is still open. It preserves the planned submission delay and checks the deadline margin. Lost responses are reconciled against the authenticated entry list. Intentional abandonment, duplicate, and late-submission cases retain their original behavior. Older traces without a saved body, entries whose deadline passed, and entries started over an hour before they could be submitted remain under refund tracking. The trace's `resumed` note records the outcome. A step that was running at the restart finishes in its own row. `synth_resumed_runs_total` counts resumed runs.

A run is marked interrupted, with the reason in its error, when its plan cannot be read, when it is a stress run, or when the coordinator does not have its competition. If the coordinator is unavailable during startup, synth retries every 10 seconds for five minutes before marking the run interrupted.

A restart does not start a lane over. Each lane run saves its lane, its cycle and when the lane started it. When a resumed run made its competition and that competition still takes entries, its lane starts no run at startup. The lane's next run starts when it was due without the restart: one interval after the latest such run, or at the next half for an aligned lane. Its scenario and window rotation continue from that run's cycle. A keep-open lane may still start early when its check finds nothing open. Runs saved by older releases do not record their lane; such a run counts for a lane when exactly one lane plans runs like it. A lane with no resumed run taking entries starts as before.

## Check recorded results

The run's `config_json` records `planned_scenario`, `seed`, `entry_plan`, and its resolved duration. The executor loads this saved configuration.

Each entry trace records planned waits, elapsed waits, ticket details, and whether payment started. The runner saves payment intent before calling the payer.

If a progress write or acknowledgement fails, that actor stops before its next payment. Concurrent actors already paying are allowed to finish and record their results.

A failed run does not prove that no payment occurred. Inspect its entry traces and money trail before any retry.

An expected rejection must have the specific entry error being tested. Authentication failures, transport failures, and server errors fail the scenario.

## Read monitoring metrics

`/metrics` registers collectors at server startup. Run counters and duration histograms describe scenarios completed by the current process; they reset on restart.

`synth_competition_lifecycle_healthy` reads persisted settlement evidence from runs meant to pay out: `full_lifecycle`, `queued_split` and `queued_one_pool`. It is `1` for the latest assessed run with verified payouts, `0` for a failed or stuck outcome, and `NaN` when evidence is absent or unverified. A newer run still within its settlement deadline does not erase an earlier assessed result. An overdue unresolved run does. Interrupted runs, runs that failed before creating a competition, and runs that ended refunded or with nothing paid are skipped. The gauge also becomes `NaN` if none of these runs' money trails has refreshed for 30 minutes.

`synth_last_successful_run_timestamp` is the persisted time when payouts of any of those runs were first verified, not the earlier time when scenario steps ended. Repeated refreshes do not advance it. Read this timestamp with the health gauge to distinguish recent success from old evidence. Existing verified rows migrate using their last stored trail refresh time because earlier verification timestamps were not retained.

Stress runs add `synth_stress_step_seconds{step}` for each ticket, registration, payment and submission, refused or not. They also add `synth_stress_admitted_total` and `synth_stress_refused_total{reason}`. The reason is one of `paused`, `full`, `ticket`, `payment`, `registration`, `submission` or `other`.

Every five minutes, Synth asks the coordinator which competitions never ran and still hold escrows. It shows them under Stuck money as "Competitions that didn't run". A 503 that names a short `Retry-After` is retried twice. After a failure, Synth asks again a minute later and keeps the last list on the dashboard, with its age and the error. `synth_unrefunded_last_listed_timestamp_seconds` records the last successful check, and `synth_unrefunded_check_failures_total` counts failed checks. Alert on the timestamp's age, not on single failures.

The dashboard's Last Run card reads the latest completed run and its money verdict from the database. Its link and steps belong to that same run, including after a restart or while a newer run is in progress.
