"""Reduce one climate day of local oracle Parquet to small advisory training examples."""
import json
import math
from collections import defaultdict
from datetime import UTC, datetime, timedelta

import pyarrow.parquet as pq

HOUR = timedelta(hours=1)
DAY = 24 * HOUR
# (input column, unit column, unit, minimum active amount, bins per unit)
METRICS = {
    "wind": ("wind_speed", "wind_speed_unit_code", "knots", 15 / 1.15078, 1),
    "precip": ("liquid_precipitation_amt", "liquid_precipitation_unit_code", "inches", .1, 100),
    "snow": ("snow_amt", "snow_amt_unit_code", "inches", .5, 10),
}


def timestamp(value):
    stamp = datetime.fromisoformat(value)
    if stamp.tzinfo is None:
        raise ValueError("expected UTC offset")
    return stamp.astimezone(UTC)


def files(root, kind, start, end):
    """The archive uses UTC date directories. Do not walk the whole archive."""
    day = start.date()
    while day <= end.date():
        for path in sorted((root / day.isoformat()).glob(f"{kind}_*.parquet")):
            published = timestamp(path.stem.split("_", 1)[1])
            if start <= published <= end:
                yield published, path
        day += DAY


def rows(file, columns):
    use = list(set(file.schema_arrow.names).intersection(columns))
    for batch in file.iter_batches(batch_size=4096, columns=use, use_threads=False):
        yield from batch.to_pylist()


def valid(value):
    return isinstance(value, (int, float)) and math.isfinite(value) and value >= 0


def total(periods, start):
    cursor = start
    amount = 0.
    for (begin, end), value in sorted(periods.items()):
        if cursor != begin or end <= begin or not valid(value):
            return None
        amount += value
        cursor = end
    return amount if cursor == start + DAY else None


def forecasts(root, start, cutoff):
    # Use one complete publication, never a mosaic with a later forecast.
    recent = max(files(root, "forecasts", cutoff - 12 * HOUR, cutoff), default=None)
    if recent is None:
        return {}
    columns = ["station_id", "generated_at", "begin_time", "end_time", "quality_status",
               "source_received_at"] + [name for spec in METRICS.values() for name in spec[:2]]
    samples = defaultdict(dict)
    with pq.ParquetFile(recent[1]) as file:
        for row in rows(file, columns):
            if row.get("quality_status") not in (None, "validated"):
                continue
            if timestamp(row["generated_at"]) > cutoff:
                continue
            if row.get("source_received_at") and timestamp(row["source_received_at"]) > cutoff:
                continue
            begin, end = timestamp(row["begin_time"]), timestamp(row["end_time"])
            if not start <= begin < start + DAY or not begin <= end <= start + DAY:
                continue
            for metric, (key, unit, expected, _, _) in METRICS.items():
                value = row.get(key)
                if row.get(unit) != expected or not valid(value):
                    continue
                add(samples[row["station_id"], metric], (begin, end), value)
    result = {}
    for key, periods in samples.items():
        if key[1] == "wind":
            # Require forecast samples across the entire day.
            if len({t.hour // 6 for t, _ in periods}) < 4 or None in periods.values():
                continue
            amount = max(periods.values())
        else:
            amount = total(periods, start)
        if valid(amount):
            result[key] = amount
    return result


def add(values, key, value):
    # Different reports of the same interval are ambiguous. Drop that label.
    if values.setdefault(key, value) != value:
        values[key] = None


def observations(root, start):
    wind, rain, snow = defaultdict(dict), defaultdict(dict), {}
    for _, path in files(root, "observations", start, start + DAY + 6 * HOUR):
        with pq.ParquetFile(path) as file:
            for row in rows(file, ["station_id", "generated_at", "wind_speed", "wind_speed_unit_code"]):
                t = timestamp(row["generated_at"])
                speed = row.get("wind_speed")
                if (start <= t < start + DAY and row.get("wind_speed_unit_code") == "knots"
                        and valid(speed) and speed <= 100):
                    hour = int((t - start) // HOUR)
                    reports = wind[row["station_id"]]
                    reports[hour] = max(reports.get(hour, 0), speed)
            meta = file.metadata.metadata or {}
            for row in json.loads(meta.get(b"mrms_precipitation", b"{}")).get("rows", []):
                if row["status"] != "validated" or row.get("reason") or not valid(row.get("liquid_in")):
                    continue
                begin, end = timestamp(row["start"]), timestamp(row["end"])
                if start <= begin < end <= start + DAY and end - begin == HOUR:
                    add(rain[row["station_id"]], (begin, end), row["liquid_in"])
            for row in json.loads(meta.get(b"climate_observations", b"{}")).get("rows", []):
                if (row["climate_date"] == start.date().isoformat()
                        and row["snow_status"] == "validated" and valid(row.get("snow_in"))):
                    add(snow, row["station_id"], row["snow_in"])
    observed = {(sid, "wind"): max(reports.values())
                for sid, reports in wind.items() if len(reports) == 24}
    for sid, periods in rain.items():
        amount = total(periods, start)
        if valid(amount) and amount <= 10:
            observed[sid, "precip"] = amount
    observed.update({(sid, "snow"): amount for sid, amount in snow.items()
                     if valid(amount) and amount <= 50})
    return observed


def examples(root, date, lead):
    start = datetime(date.year, date.month, date.day, 6, tzinfo=UTC)
    inputs = forecasts(root, start, start - lead * HOUR)
    if not inputs:
        return []
    actual = observations(root, start)
    return [(date.isoformat(), station, metric, value, actual[station, metric])
            for (station, metric), value in inputs.items() if (station, metric) in actual]
