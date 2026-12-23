# U.S. storm guidance for regional competitions

The picker uses a forecast area's intersection with the competition day. It gives
operators the product name and scores only supported weather at eligible stations.
A watch, warning or outlook does not establish that a storm occurred at an airport.
Public competition names describe the shared forecast. This tool does not deliver
weather alerts.

## Evidence by storm family

| Family | How weather agencies distinguish it | Picker behavior |
| --- | --- | --- |
| Thunderstorms, severe storms, tornadoes, hail and damaging gusts | NWS severe thunderstorm criteria include gusts of at least 58 mph or hail at least one inch across. Tornado warnings rely on radar or reports. [NWS criteria](https://www.weather.gov/box/criteria) | Use the issued alert or [SPC outlook](https://www.weather.gov/media/cae/SPCProductReferenceSheet.pdf). Keep the categorical risk separate from the chance within 25 miles. Require forecast wind or precipitation, with wind required for a wind outlook. |
| Hurricanes, tropical storms and typhoons | Tropical cyclone classification uses maximum sustained surface winds. Tropical storms span 34–63 kt and hurricanes start at 64 kt. [NHC glossary](https://www.nhc.noaa.gov/aboutgloss.shtml) | Use official watches and warnings with forecast wind or precipitation. A marine hurricane-force wind product only supplies wind context. Never infer cyclone category, name or landfall from a station peak. |
| Winter storms, mixed precipitation, ice storms and lake-effect snow | Winter thresholds depend on local conditions and duration. [NWS winter criteria](https://www.weather.gov/box/product_descriptions) and [lake-effect mechanism](https://www.weather.gov/safety/winter-lake-effect-snow) | Use snow or liquid for a winter product, snow for lake effect and liquid for ice storms. Liquid is scored as precipitation, never as ice accretion. |
| Blizzards and snow squalls | A blizzard requires 35 mph wind or frequent gusts, falling or blowing snow, visibility near or below a quarter mile and at least three hours. Squalls are short-lived. [NWS definitions](https://www.weather.gov/dtx/winter_defs) | Require both forecast wind and measurable snow under the applicable warning. This can miss blowing snow over an existing snowpack. |
| Floods and flash floods | [Flash floods](https://forecast.weather.gov/glossary.php?word=Flash+Flood) typically develop within six hours of their trigger. Rain totals alone cannot diagnose runoff. | Require liquid precipitation and an official flood product. Dry river flooding cannot trigger a rain contest. |
| Windstorms, dust storms and blowing dust | [Dust storm warnings](https://forecast.weather.gov/glossary.php?word=DUST+STORM+WARNING) require visibility evidence. [Wind criteria](https://forecast.weather.gov/glossary.php?word=Warning) include duration or gusts. | Require forecast wind. Never derive dust or visibility from speed alone. |
| Storm surge, coastal or lakeshore flooding, high surf, gales, marine storms and freezing spray | [Marine and coastal products](https://www.weather.gov/okx/wwa_definitions) distinguish winds, water levels and waves. | Use wind only where the actual alert area covers enough stations. No extrapolation from sea to shore. |
| Nor’easters | A coastal track, circulation and wind persistence distinguish the system. | The [station screen](../README.md#interpreting-a-possible-noreaster) reports a possible pattern and can include overlapping official guidance. |

An active product may be absent at next-day lead time, especially for tornadoes,
flash floods and snow squalls. SPC categorical polygons cover Days 1–3. Tornado,
hail and wind probabilities cover Days 1–2. The picker does not treat missing
guidance as evidence of calm conditions. Coverage depends on the issuing agency,
station network and product. U.S. territories and noncontiguous states can use
available NWS products and local patterns even where SPC has no outlook.

Some system names still need different evidence. A [supercell](https://www.weather.gov/ama/supercell)
requires a rotating updraft, and a [derecho](https://www.noaa.gov/jetstream/derechos)
requires an extensive, organized wind damage track. A [rapidly deepening cyclone](https://oceanservice.noaa.gov/facts/bombogenesis.html)
requires pressure history and latitude. An [atmospheric river](https://cw3e.ucsd.edu/arscale/)
requires integrated water vapor transport and duration. The picker can use
the associated wind, precipitation or snow without diagnosing these systems.
For historical evaluation join time-stamped forecast snapshots to later
[NOAA Storm Events](https://www.ncei.noaa.gov/access/storm-events-database/search)
reports separately. Never use later reports to choose an earlier competition.

## Build the local files

Use Python 3.13 with guidance/requirements.txt. Supply the oracle's public
station JSON. Rebuild when stations move. The index and periodic refresh run outside Synth. Use a private directory and
the same account for the writer and reader, or grant the reader file access.

```sh
python -m unittest test_guidance
curl -fsS "$ORACLE_URL/stations" -o stations.json
python guidance.py index stations.json index.json
python guidance.py refresh index.json bulletins.json --archive "$WEATHER_DATA"
synth outlook --oracle "$ORACLE_URL" --days 3 --bulletin-file "$PWD/bulletins.json"
```

Refresh shortly before selection. The oracle bulk collector writes the
[NWS national hazard map](https://tgftp.nws.noaa.gov/SL.us008001/DF.sha/DC.cap/DS.WWA/)
to `storms_*.parquet`. Each refresh reads the latest local hazard file
and nine [SPC layers](https://mapservices.weather.noaa.gov/vector/rest/services/outlooks/SPC_wx_outlks/FeatureServer).
Omit `--archive` for SPC only. There are no per-station network requests.
Tornado and flash flood warnings are excluded from automatic selection. The picker
never creates a short-window competition in response to a warning. The writer takes a file lock and
atomically replaces its snapshot. Monitor skipped feeds on stderr. A successful
partial refresh drops absent sources. A failed refresh leaves the last file in
place until it ages out. No refresh is scheduled by the crate.

Only current operational VTEC records count. Each refresh replaces the
previous map. Polygons sharing a CAP ID, product and timestamps are grouped.
Sites on polygon boundaries, in holes or outside the area are excluded.
Per-alert links in the map are ignored. Both station ID and
coordinates must still match at selection time.

Synth ignores snapshots over 4 MiB, over 30 minutes old or from the future.
An alert must still be current at selection time. Its onset and end must overlap
the 06 UTC competition day. Effective time and message expiry stand in for
missing onset and end. SPC uses the actual forecast validity interval.
Even a partial-day overlap can count, so the picker cannot claim simultaneous
peaks. All distances, counts, ordering and refresh limits are application choices.

The coastal screen runs first, followed by NWS warnings, watches, SPC severe
categories, specific probability contours, NWS advisories, general thunderstorm
areas and the remaining local patterns. Within an equal priority the first
matching feed area wins. No group combines disjoint bulletins to reach quorum.
Up to four overlapping products are recorded for the group. Model thresholds,
storm exclusions, reporting, spacing, signing delays and oracle compatibility
still apply. Remove `bulletin_file` to restore station-only selection.
