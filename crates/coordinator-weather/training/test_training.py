import json
import tempfile
import unittest
from datetime import UTC, datetime
from pathlib import Path
from types import SimpleNamespace

import pyarrow as pa
import pyarrow.parquet as pq

from archive import DAY, HOUR, examples, forecasts, observations, total
from train import compare, run, summarize


class Training(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.start = datetime(2026, 1, 8, 6, tzinfo=UTC)
        self.cutoff = self.start - 12 * HOUR

    def write(self, kind, stamp, rows, **metadata):
        day = self.root / stamp.date().isoformat()
        day.mkdir(exist_ok=True)
        data = pa.Table.from_pylist(rows).replace_schema_metadata({
            k: json.dumps({"rows": v}) for k, v in metadata.items()})
        pq.write_table(data, day / f"{kind}_{stamp.isoformat()}.parquet")

    def forecast(self, published, received, value):
        rows = [dict(station_id="A", generated_at=published.isoformat(),
                     source_received_at=received.isoformat(),
                     begin_time=(self.start + h * HOUR).isoformat(),
                     end_time=(self.start + (h + 6) * HOUR).isoformat(),
                     wind_speed=value, wind_speed_unit_code="knots",
                     snow_amt=.25, snow_amt_unit_code="inches",
                     liquid_precipitation_amt=.05, liquid_precipitation_unit_code="inches")
                for h in range(0, 24, 6)]
        self.write("forecasts", published, rows)

    def test_cutoff_checks_publication_and_receipt(self):
        self.forecast(self.cutoff, self.cutoff + HOUR, 25)
        self.assertEqual(forecasts(self.root, self.start, self.cutoff), {})
        self.forecast(self.cutoff, self.cutoff, 17)
        self.forecast(self.cutoff + HOUR, self.cutoff + HOUR, 70)
        self.assertEqual(forecasts(self.root, self.start, self.cutoff),
                         {("A", "wind"): 17, ("A", "snow"): 1., ("A", "precip"): .2})

    def test_early_open_excludes_the_following_hourly_publication(self):
        cutoff = self.start - 25 * HOUR
        self.forecast(cutoff, cutoff, 17)
        self.forecast(cutoff + HOUR, cutoff + HOUR, 70)
        self.assertEqual(forecasts(self.root, self.start, cutoff)["A", "wind"], 17)

    def test_observations_require_coverage_and_keep_true_zeroes(self):
        self.forecast(self.cutoff, self.cutoff, 17)
        wind = [dict(station_id="A", generated_at=(self.start+h*HOUR).isoformat(),
                     wind_speed=20, wind_speed_unit_code="knots") for h in range(24)]
        rain = [dict(station_id="A", start=(self.start+h*HOUR).isoformat(),
                     end=(self.start+(h+1)*HOUR).isoformat(), status="validated",
                     liquid_in=0.) for h in range(24)]
        snow = [dict(station_id="A", climate_date="2026-01-08", snow_status="validated", snow_in=0.)]
        self.write("observations", self.start+DAY, wind[:-1], mrms_precipitation=rain[1:],
                   climate_observations=snow)
        self.assertEqual(observations(self.root, self.start), {("A", "snow"): 0.})
        self.write("observations", self.start+DAY, wind, mrms_precipitation=rain,
                   climate_observations=snow)
        rows = examples(self.root, self.start.date(), 12)
        self.assertEqual(len(rows), 3)
        self.assertEqual(sorted(summarize(rows)), [
            ("precip", 20, 0, 1, 1), ("snow", 10, 0, 1, 1), ("wind", 17, 1, 1, 1)])
        self.assertIsNone(total({(self.start,self.start+HOUR): 0.},self.start))

    def test_backfill_limits_negative_cache_and_preserves_last_model(self):
        state = self.root / "models"
        state.mkdir()
        existing = state / "recommendations.json"
        existing.write_text("previous")
        args = SimpleNamespace(state=state, lead=12, days=2, archive=self.root)
        run(args)
        run(args)
        self.assertEqual(len(list(state.glob("days-v1-12/*.json"))), 4)
        self.assertEqual(existing.read_text(), "previous")

    def test_selection_emits_bounded_predictions_and_requires_support(self):
        day = [(15, 0, 1, 80), (15, 1, 1, 20), (30, 0, 1, 10), (30, 1, 1, 100)]
        winner, results = compare([day] * 45)
        self.assertEqual(set(results), {"threshold", "logistic", "histogram", "cat_boost"})
        self.assertEqual(len(winner["probabilities"]), 101)
        self.assertGreater(winner["probabilities"][30], .5)
        self.assertLess(winner["probabilities"][15], .5)
        self.assertIsNone(compare([[day[0]]] * 45)[0])
