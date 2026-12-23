"""Build the static station index once, then atomically refresh area guidance."""
import argparse
import fcntl
import json
import os
import sys
import tempfile
import time
from collections import defaultdict
from datetime import UTC, datetime, timedelta
from pathlib import Path
from urllib.request import Request, urlopen

import pyarrow.parquet as pq
from shapely import STRtree, from_wkb, points
from shapely.errors import GEOSException
from shapely.geometry import shape

USER_AGENT = "5day4cast-coordinator/1.0 (https://github.com/5day4cast/coordinator)"
SPC = "https://www.spc.noaa.gov/products/outlook/day{}otlk_{}.lyr.geojson"
LAYERS = {"cat": "categorical", "torn": "tornado", "hail": "hail", "wind": "wind"}
CATEGORIES = {"TSTM": 0, "MRGL": 1, "SLGT": 2, "ENH": 3, "MDT": 4, "HIGH": 5}


def download(url):
    req = Request(url, headers={"User-Agent": USER_AGENT, "Accept": "application/geo+json, application/json"})
    with urlopen(req, timeout=15) as response:
        data = response.read(32 * 1024 * 1024 + 1)
    if len(data) > 32 * 1024 * 1024:
        raise ValueError("excessive response size")
    return json.loads(data)


def timestamp(value):
    date = datetime.fromisoformat(value)
    if date.tzinfo is None:
        raise ValueError("missing UTC offset")
    return int(date.timestamp())


class Sites:
    def __init__(self, coordinates):
        if not coordinates:
            raise ValueError("empty station index")
        self.coords = coordinates
        self.ids = list(coordinates)
        self.tree = STRtree(points([(lon, lat) for lat, lon in coordinates.values()]))

    def inside(self, geometry):
        if geometry.geom_type not in ("Polygon", "MultiPolygon") or not geometry.is_valid:
            return set()
        return {self.ids[i] for i in self.tree.query(geometry, predicate="contains")}


def index(stations):
    coords = {}
    for station in stations:
        lat, lon = station.get("latitude"), station.get("longitude")
        if lat is not None and lon is not None and -90 <= lat <= 90 and -180 <= lon <= 180:
            coords[station["station_id"]] = (lat, lon)
    return {"stations": coords}


def national(directory, sites, clock):
    now = int(clock())
    today = datetime.fromtimestamp(now, UTC).date()
    for day in (today, today - timedelta(days=1)):
        for path in sorted((directory / str(day)).glob("storms_*.parquet"), reverse=True):
            generated = timestamp(path.stem.removeprefix("storms_"))
            if not 0 <= now - generated <= 1800 or path.stat().st_size > 128 * 1024**2:
                continue
            with pq.ParquetFile(path) as parquet:
                meta = parquet.metadata.metadata or {}
                if meta.get(b"source") != b"nws_hazards" or meta.get(b"storm_schema") != b"1":
                    continue
                updated = timestamp(json.loads(meta[b"receipts"])[0]["updated"])
                if not 0 <= now - updated <= 1800:
                    raise ValueError("stale national hazards")
                return updated, aggregate(parquet.iter_batches(batch_size=128), sites, now)
    raise ValueError("missing recent national hazards")


def aggregate(batches, sites, now):
    groups = defaultdict(set)
    for batch in batches:
        for r in batch.to_pylist():
            if r["source"] != "nws_hazards" or not r["message_id"]:
                continue
            issued, expires, start, end = (int(r[key].timestamp()) for key in
                                           ("cycle", "expires_at", "valid_at", "ends_at"))
            if issued > now or expires <= now or end <= max(now, start):
                continue
            ids = sites.inside(from_wkb(r["geometry_wkb"]))
            groups[r["message_id"], r["metric"], issued, expires, start, end].update(ids)
    return [row({"nws": event}, issued, expires, start, end, sites, ids)
            for (_, event, issued, expires, start, end), ids in groups.items() if len(ids) >= 3]


def spc(feature, sites, layer, now):
    props = feature["properties"]
    label = props["LABEL"]
    if layer == "cat":
        level = CATEGORIES.get(label)
    else:
        level = props["DN"]
        if not level or float(label) != level / 100:
            return None
    if level is None or not feature.get("geometry"):
        return None
    issued = timestamp(props["ISSUE_ISO"])
    start = timestamp(props["VALID_ISO"])
    end = timestamp(props["EXPIRE_ISO"])
    if issued > now or end <= max(now, start):
        return None
    product = {"spc": {"layer": LAYERS[layer], "level": level}}
    return row(product, issued, end, start, end, sites, sites.inside(shape(feature["geometry"])))


def row(product, issued, expires, start, end, sites, ids):
    if len(ids) < 3:
        return None
    return dict(product=product, issued=issued, expires=expires, start=start, end=end,
                stations={s: sites.coords[s] for s in sorted(ids)})


def refresh(data, directory=None, clock=time.time, fetch=download):
    sites = Sites(data["stations"])
    updated, rows = int(clock()), []
    received = 0
    if directory is not None:
        try:
            updated, rows = national(directory, sites, clock)
            received += 1
        except (OSError, ValueError, KeyError, TypeError, AttributeError, IndexError, GEOSException) as error:
            print(f"Skipped national hazards ({error})", file=sys.stderr)
    sources = [(SPC.format(day, layer), layer) for day in (1, 2, 3)
               for layer in (LAYERS if day < 3 else ["cat"])]
    for url, layer in sources:
        try:
            features = fetch(url)["features"]
            if not isinstance(features, list):
                raise ValueError("expected a feature collection")
            received += 1
        except (KeyError, OSError, ValueError, TypeError) as error:
            print(f"Skipped {url} ({error})", file=sys.stderr)
            continue
        for feature in features:
            try:
                match = spc(feature, sites, layer, int(clock()))
                if match:
                    rows.append(match)
            except (KeyError, TypeError, ValueError, GEOSException, AttributeError):
                continue
    if not received:
        raise ValueError("no current guidance sources")
    return {"version": 1, "updated": updated, "rows": rows}


def publish(path, data):
    payload = json.dumps(data, allow_nan=False, separators=(",", ":")).encode()
    if len(payload) > 4 * 1024 * 1024:
        raise ValueError("snapshot exceeds 4 MiB")
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as out:
        tmp = Path(out.name)
        try:
            out.write(payload)
            out.flush()
            os.fsync(out.fileno())
            os.replace(tmp, path)
        finally:
            tmp.unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser()
    commands = parser.add_subparsers(dest="command", required=True)
    build = commands.add_parser("index")
    for name in ("stations", "output"):
        build.add_argument(name, type=Path)
    update = commands.add_parser("refresh")
    update.add_argument("index", type=Path)
    update.add_argument("output", type=Path)
    update.add_argument("--archive", type=Path, help="Read-only oracle Parquet root")
    args = parser.parse_args()
    with args.output.with_suffix(".lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if args.command == "index":
            result = index(json.loads(args.stations.read_bytes()))
        else:
            result = refresh(json.loads(args.index.read_bytes()), args.archive)
        publish(args.output, result)


if __name__ == "__main__":
    main()
