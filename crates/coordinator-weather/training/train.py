"""One writer. Each invocation fills a few missing days, then evaluates a rolling window."""
import argparse
import fcntl
import json
import os
import resource
import time
from collections import Counter
from datetime import UTC, datetime, timedelta
from pathlib import Path

for variable in ("OPENBLAS_NUM_THREADS", "OMP_NUM_THREADS", "MKL_NUM_THREADS"):
    os.environ[variable] = "2"

import numpy as np
from catboost import CatBoostClassifier
from sklearn.ensemble import HistGradientBoostingClassifier
from sklearn.linear_model import LogisticRegression

from archive import METRICS, examples

GRID = np.arange(101).reshape(-1, 1)


def summarize(rows):
    # Collapse equal inputs to counts per label. No station data is persisted.
    counts = Counter()
    for _, _, metric, forecast, observed in rows:
        _, _, _, minimum, scale = METRICS[metric]
        bucket = min(100, int(forecast * scale + .5))
        counts[metric, bucket, int(observed >= minimum), int(forecast >= minimum)] += 1
    return [(*key, n) for key, n in sorted(counts.items())]


def publish(path, data):
    tmp = path.with_suffix(".tmp")
    with tmp.open("w") as out:
        json.dump(data, out, allow_nan=False)
        out.flush()
        os.fsync(out.fileno())
    os.replace(tmp, path)


def score(days, curve):
    error, size, hits, picks, daily = 0., 0, 0, 0, []
    for rows in days:
        # Compare over the same forecast-active population that Synth can admit.
        ranks = Counter()
        for bucket, label, active, n in rows:
            if not active:
                continue
            probability = float(curve[bucket])
            size += n
            error += n * (probability - label)**2
            if probability >= .5:
                picks += n
                hits += n * label
            ranks[probability, label] += n
        left, correct = 20, 0.
        for p in sorted({p for p, _ in ranks}, reverse=True):
            count = ranks[p, 1] + ranks[p, 0]
            correct += min(left, count) * ranks[p, 1] / count
            left -= min(left, count)
            if not left:
                daily.append(correct / 20)
                break
    return dict(brier=error / max(1, size), top20=sum(daily) / max(1, len(daily)),
                precision=hits / max(1, picks), retained=picks / max(1, size),
                active=size, ranked_days=len(daily))


def compare(days):
    # Last 14 complete days for evaluation. Allow a day for late observations.
    counts = np.zeros((101, 2), dtype=np.int64)
    active = np.zeros(2, dtype=np.int64)
    for day in days[:-15]:
        for bucket, label, allowed, n in day:
            counts[bucket, label] += n
            active[label] += allowed * n
    if min(active) < 50:
        return None, {"reason": "insufficient positive or negative active examples"}
    x, y = np.nonzero(counts)
    weights = counts[x, y]
    holdout = days[-14:]
    rate = active[1] / active.sum()
    baseline = score(holdout, np.full(101, rate))
    # Raw threshold always includes every active station. Rank it by forecast magnitude.
    baseline["precision"] = score(holdout, np.ones(101))["precision"]
    baseline["retained"] = 1.
    baseline["top20"] = score(holdout, GRID[:, 0] / 100)["top20"]
    results = {"threshold": baseline}
    best = baseline["brier"]
    winner = None
    candidates = {
        "logistic": LogisticRegression(max_iter=100),
        "histogram": HistGradientBoostingClassifier(max_iter=60, min_samples_leaf=3,
            max_leaf_nodes=8, early_stopping=False, random_state=42),
        "cat_boost": CatBoostClassifier(iterations=60, depth=4, thread_count=2,
            random_seed=42, verbose=False, allow_writing_files=False),
    }
    for name, estimator in candidates.items():
        wall, cpu = time.monotonic(), time.process_time()
        estimator.fit(x[:, None], y, sample_weight=weights)
        curve = estimator.predict_proba(GRID)[:, 1]
        stats = score(holdout, curve)
        results[name] = dict(stats, seconds=time.monotonic()-wall, cpu=time.process_time()-cpu)
        # Keep the cheaper incumbent when differences are small.
        if (stats["ranked_days"] >= 10 and stats["retained"] >= .5
                and stats["precision"] >= baseline["precision"]
                and stats["top20"] >= baseline["top20"] - .01 and stats["brier"] < best - .001):
            best = stats["brier"]
            winner = dict(estimator=name, probabilities=curve.tolist())
    return winner, results


def run(args):
    now = datetime.now(UTC)
    # A 06 UTC day plus 6 hours reporting lag must have elapsed.
    last = (now - timedelta(hours=36)).date()
    dates = [last - timedelta(days=i) for i in range(119, -1, -1)]
    cache = args.state / f"days-v1-{args.lead}"
    cache.mkdir(exist_ok=True)
    slots = args.days
    history = []
    # Fill newest days first, spending the remaining daily budget on older gaps.
    for date in reversed(dates):
        path = cache / f"{date}.json"
        if not path.exists() and slots:
            rows = examples(args.archive, date, args.lead)
            slots -= 1
            if rows:
                publish(path, summarize(rows))
            else:
                # Skip gaps for one week, then retry late publications.
                publish(path, [])
        if path.exists():
            records = json.loads(path.read_text())
            if not records and time.time() - path.stat().st_mtime > 7 * 86400:
                path.unlink()
            history.append((date, records))
    model = {"version": 1, "trained_at": int(now.timestamp()), "lead_hours": args.lead}
    for metric in METRICS:
        samples = [(date, [r[1:] for r in rows if r[0] == metric]) for date, rows in reversed(history)]
        samples = [(d, rows) for d, rows in samples if rows]
        if len(samples) < 45 or samples[-1][0] < last - timedelta(days=2):
            print(json.dumps(dict(metric=metric, days=len(samples), reason="need 45 days and fresh labels")))
            continue
        curve, report = compare([rows for _, rows in samples])
        print(json.dumps(dict(metric=metric, days=len(samples), report=report,
                              chosen=curve["estimator"] if curve else "threshold")))
        if curve:
            model[metric] = curve
    if any(m in model for m in METRICS):
        publish(args.state / "recommendations.json", model)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("archive", type=Path)
    parser.add_argument("state", type=Path)
    parser.add_argument("--days", type=int, choices=range(1, 8), default=2)
    parser.add_argument("--lead", type=int, choices=range(1, 26), default=12)
    args = parser.parse_args()
    if not args.archive.is_dir():
        parser.error("missing oracle archive")
    args.state.mkdir(exist_ok=True, parents=True)
    with (args.state / "writer.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        run(args)
    print(json.dumps(dict(cpu_seconds=time.process_time(),
                          peak_mib=resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1024)))
