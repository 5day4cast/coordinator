import json
import tempfile
import unittest
from pathlib import Path

import pyarrow as pa
import pyarrow.parquet as pq
from datetime import datetime

import guidance as g

NOW = g.timestamp("2026-12-23T12:00:00Z")
START = "2026-12-24T06:00:00Z"
END = "2026-12-25T06:00:00Z"
ISSUE = "2026-12-23T11:00:00Z"
COORDS = {"KBOS": [42.36, -71.01], "KPVD": [41.73, -71.43],
          "KPWM": [43.65, -70.31], "KDEN": [39.86, -104.67]}
RING = [[-73, 40], [-73, 45], [-69, 45], [-69, 40], [-73, 40]]
POLY = {"type": "Polygon", "coordinates": [RING]}


class ImportTests(unittest.TestCase):
    def setUp(self):
        self.sites = g.Sites(COORDS)

    def test_read_only_hazard_archive_uses_actual_source_time_and_polygons(self):
        with tempfile.TemporaryDirectory() as root:
            day = Path(root) / "2026-12-23"
            day.mkdir()
            row = dict(source="nws_hazards", message_id="id", cycle=datetime.fromisoformat(ISSUE),
                       expires_at=datetime.fromisoformat("2026-12-23T18:00:00Z"),
                       valid_at=datetime.fromisoformat(START), ends_at=datetime.fromisoformat(END),
                       metric="Winter Storm Watch", geometry_wkb=g.shape(POLY).wkb)
            table = pa.Table.from_pylist([row]).replace_schema_metadata({
                "storm_schema":"1", "source":"nws_hazards",
                "receipts":json.dumps([{"updated":"2026-12-23T11:59:00Z"}])})
            pq.write_table(table, day / "storms_2026-12-23T12:00:00Z.parquet")
            updated, result = g.national(Path(root), self.sites, lambda: NOW)
            self.assertEqual(updated, NOW-60)
            self.assertEqual(len(result), 1)
            self.assertLess(result[0]["expires"], result[0]["start"])
            self.assertNotIn("KDEN", result[0]["stations"])
            with self.assertRaises(ValueError):
                g.national(Path(root), self.sites, lambda: NOW + 1750)

    def test_holes_in_warning_areas_exclude_stations(self):
        hole = [[-72, 41], [-71, 41], [-71, 42], [-72, 42], [-72, 41]]
        self.assertEqual(self.sites.inside(g.shape({"type": "MultiPolygon",
                                                   "coordinates": [[RING, hole]]})), {"KBOS", "KPWM"})

    def test_spc_risk_layers_keep_their_units(self):
        fields = dict(VALID_ISO=START, EXPIRE_ISO=END, ISSUE_ISO=ISSUE)
        for layer, label, dn, expected in [("cat", "SLGT", 4, 2), ("wind", "0.15", 15, 15),
                                           ("hail", "0.05", 5, 5), ("torn", "0.02", 2, 2)]:
            feature = {"geometry": POLY, "properties": dict(fields, LABEL=label, DN=dn)}
            result = g.spc(feature, self.sites, layer, NOW)
            self.assertEqual(result["product"]["spc"], {"layer": g.LAYERS[layer], "level": expected})
            self.assertNotIn("KDEN", result["stations"])
            self.assertIsNone(g.spc(feature, self.sites, layer, g.timestamp(END)))

    def test_refresh_only_downloads_bulk_spc_files(self):
        calls = []
        def fetch(url):
            self.assertTrue(url.startswith("https://www.spc.noaa.gov/products/outlook/"))
            calls.append(url)
            return {"features": [{}]}

        data = {"stations": COORDS}
        with tempfile.TemporaryDirectory() as root:
            dest = Path(root) / "active.json"
            g.publish(dest, g.refresh(data, clock=lambda: NOW, fetch=fetch))
            self.assertFalse(json.loads(dest.read_bytes())["rows"])
            self.assertEqual(len(set(calls)), 9)
