# Daily recommendations

Synth owns eligibility, weights, the storm exclusion radius, recency, station spacing and
competition writes. Daily recommendations prefer stations at least 300 km apart
both when shortlisting up to 20 candidates and when choosing the final stations.
If too few qualify at that spacing, the picker fills the remaining places in rank
order. The lane controls the count. This crate asks for evidence for wet
categories, and selects the largest shared category set that can fill the lane. Ties go
to the group with the earliest ranked members. Synth applies its spacing policy within
that group. A model cannot authorize an ineligible station or change an existing game.

A daily competition always includes high and low. The optional forecast floors are
15 mph for peak wind (input in knots), 0.10 inches of total precipitation (liquid
equivalent), 0.10 inches of rain alone and 0.5 inches of snowfall. Each amount
requires its own forecast and recent reporting capability at every chosen station.
Rain and total precipitation need a signing delay of at least two hours, snow six.
A loaded curve can suppress wind, total precipitation or snow below 50% estimated
activity. Rain uses its own forecast threshold. Precipitation probability alone
cannot qualify any amount. Losing a compatibility request
leaves only temperatures and possibly wind. The recorded explanation lists the fields
and where the decision came from.

## Regional forecast events

Run a read-only preview before scheduling a lane. The command prints one JSON line
per upcoming 06 UTC window. It uses the default eligibility, reporting and storm
checks and has no competition writer or payment client. It checks up to five days
sequentially. The scheduled run selects again with its own settings and recent
history at registration time. Previews never reserve stations or create entries.

```sh
synth outlook --oracle "$ORACLE_URL" --days 5 --stations 3
```

Regional mode searches the eligible set before taking the national shortlist. It
looks for these daily signals in priority order. With optional [U.S. storm
guidance](guidance/README.md), regional selection checks NWS alerts and SPC
outlooks after the two coastal patterns and before the remaining local signals.
A product can bring a region into consideration at the daily forecast floors.
The operator explanation retains the forecast risk or alert type.

| Forecast pattern | Condition at each station |
| --- | --- |
| NE winds and snow | Atlantic corridor, peak above 20 knots from 23–67° and at least 2 inches of snow |
| NE winds and precipitation | Same geography and wind, at least 0.75 inches liquid equivalent |
| Wind and snow | At least 2 inches of snow and peak wind of 18 knots |
| Snowfall | At least 2 inches |
| Heavy precipitation | At least 0.75 inches liquid equivalent |
| Strong winds | At least 25 knots |
| Heat | High of at least 95 °F |
| Deep cold | Low of at most 10 °F |

For each pattern the picker finds the densest neighbourhood around a matching
station, with at least 30 km between members. The radius is the smaller of
`cluster_km` and 350 km. The search stops at one full compatibility batch.
At least three sites with valid coordinates and no recent missed-report allowance
must agree. The order of the existing weather ranking breaks ties. The learned
curves and configured signing delay can rule out individual categories before
the search. Only groups that can score the defining metrics get a name.
Within that group the picker also prefers wider spacing. A regional group gets
first use of the oracle batch. If its defining field fails confirmation, the
unnamed daily fallback can still use any individually verified fields from the
same batch. The coordinator selects the nickname in that case.

The label describes a shared forecast, for example **New England Wind and Snow**.
It does not identify the meteorological cause, storm track, or simultaneous
hour of peak conditions. A widespread event can be omitted when the storm
guard excludes stations. Scheduled regional lanes require the guard enabled
and an explicit `cluster_km` of at least 30. Omitting the radius in a picker
table selects zero, which disables clustering.

### Interpreting a possible nor’easter

The [National Weather Service](https://www.weather.gov/safety/winter-noreaster)
describes coastal storms with northeast winds. Rain can be the main impact.
[Hirsch et al.](https://journals.ametsoc.org/abstract/journals/clim/14/5/1520-0442_2001_014_0882_aecwsc_2.0.co_2.xml)
used a closed low, East Coast corridor, generally north-northeastward track and
a wind criterion above 20 knots for a six-hour analysis period to identify East
Coast winter storms. That study used gridded meteorological fields.

The picker uses the speed as a screening heuristic. Direction is the nearest
eight-point compass sector to northeast, in whole degrees true. If the oracle
returns multiple rows tied for peak speed with inconsistent directions, the
picker discards direction. It cannot resolve ties within an aggregated row. The coarse
geographic boxes in regional.rs can include inland sites. These boxes, daily
precipitation floors, station count and distance criteria are product choices.
Only the operator explanation flags a possible nor’easter. A daily maximum
cannot establish sustained wind, simultaneous peaks, circulation or track.
[WPC pressure-center forecasts](https://www.wpc.ncep.noaa.gov/basicwx/read_coded_fcst_bull.shtml)
could provide time-indexed low positions for future corroboration.

## Schedule a synthetic lane

Use an unlisted lane, with a configured set large enough for the requested count.
Use `mode = "recommended"` to skip regional discovery. The model path is optional. Remove the picker table to return to ordinary weather
selection. Explicit scoring fields and Streak are incompatible with recommended mode.

```toml
[[scheduler.lanes]]
name = "daily-weather"
align = "climate_day"
scenarios = ["queued_one_pool"]
observation_windows_secs = [86400]
entry_window_secs = 43200
signing_delay_secs = 21600
stations_per_run = 3
unlisted = true

[scheduler.lanes.picker]
mode = "regional"
cluster_km = 350
# Optional snapshot from guidance/guidance.py
# bulletin_file = "/var/lib/weather-models/bulletins.json"
recommendation_file = "/var/lib/weather-models/recommendations.json"
```

## Train offline

Use a Python 3.13 environment with training/requirements.txt installed. Run from
training/ with a read-only archive under YYYY-MM-DD directories and a private
writable state directory. Only the published JSON needs to be readable by Synth.

```sh
python -m unittest test_training
python train.py /mnt/oracle-archive /var/lib/weather-models --lead 12 --days 2
```

Choose the lead from the actual opening time. A scheduled 18:00 UTC opening for
06:00 UTC the following day uses `--lead 12`. A keep-open lane that creates
the same competition around 05:26 UTC uses `--lead 25`, cutting off forecasts
at 05:00 UTC. The 30-minute tolerance applies to both.

Run once nightly after observation delivery. A file lock admits one writer. Each run
examines at most two uncached climate days by default, newest first within 120 days.
Use up to seven per invocation to catch up. Empty days retry after a week.
The cache contains aggregate counts per metric, forecast bin, threshold flag and
observed outcome. Keep separate state directories for different archives and leads.

Forecast files must precede the selection cutoff. The reader checks issue and receipt
times where available. Legacy file timestamps approximate availability. Hourly wind
coverage, contiguous MRMS hours and validated ACIS snow rows supply advisory labels.
The trainer reads archive metadata without replaying source documents. These labels
do not establish settlement. Missing evidence produces no example.

The trainer compares logistic regression, histogram gradient boosting and CatBoost on
a single discretized forecast per category. Each fit uses at most 202 weighted rows.
A knot, a hundredth of an inch of liquid or a tenth of an inch of snow is one bin,
capped at 100. The exported 101 probabilities cover every model input. No Python
process or network call is required for inference. Set a service memory cap and
timeout for archive parsing, which can cost more than fitting. JSON logs report
CPU seconds, maximum resident MiB, fit times and evaluation results.

Each category needs 45 labeled dates and recent observations. The final 14 dates are
held out with one date of separation. Candidates must improve Brier score by more
than 0.001, retain half the forecast-active rows, preserve precision and stay within
one percentage point of forecast ranking at 20 across at least ten qualifying dates.
These checks measure activity. They do not test player skill, ties or payouts.
Replay the exact opening-time forecasts before enabling a listed competition.

Publication replaces the file atomically only when a curve qualifies. No winner
leaves the last file untouched. Synth falls back to forecast floors on unreadable,
malformed, future, oversized or week-old models and when the lead differs by more
than 30 minutes. Missing curves use the floors independently.
