#!/usr/bin/env bash
# Run template JavaScript tests in the builder's reserved small-job lane.
set -euo pipefail
[[ $(hostname -s) == lab-builder ]] || { echo 'Run this script on lab-builder.' >&2; exit 2; }
cd "$(dirname "${BASH_SOURCE[0]}")/../e2e"
exec lab-gate --project 5day4cast/coordinator --isolated --memory-gb 2 --jobs 2 -- \
    timeout --kill-after=10s 300s node --test --test-concurrency=2 unit/*.test.cjs
