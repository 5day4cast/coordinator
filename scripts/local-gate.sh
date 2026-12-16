#!/usr/bin/env bash
# Phased local verification gate for 5day4cast/coordinator (matches Trupe / Order Up).
# Usage:
#   scripts/local-gate.sh [--dry-run] [--factory-phase PHASE]
#
# Consumes Order Up native scope env vars when present:
#   ORDER_UP_TIER           scoped|quick|pr|verification vs full|extended|scheduled|pre-release
#   ORDER_UP_PACKAGES       space-separated Cargo workspace packages
#   ORDER_UP_CARGO_P_ARGS   "-p <pkg> ..." fallback when ORDER_UP_PACKAGES is unset
#   ORDER_UP_NEXTEST_FILTER validated cargo-nextest -E filter expression
#   ORDER_UP_CHANGED_FILES  newline-separated repo-relative changed paths
#   ORDER_UP_SCOPE_JSON     Order Up resolved scope JSON (checked for truncation/validity)
#
# When invoked standalone without ORDER_UP_* set, runs the full workspace omnibus gate.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
export CARGO_INCREMENTAL=0

phase=""
dry_run="${LOCAL_GATE_DRY_RUN:-0}"
while (($#)); do
    case $1 in
        --factory-phase)
            [[ $# -ge 2 ]] || { echo "--factory-phase needs a name" >&2; exit 2; }
            phase=$2
            shift 2
            ;;
        --dry-run)
            dry_run=1
            shift
            ;;
        *)
            echo "usage: scripts/local-gate.sh [--dry-run] [--factory-phase format|nix-eval|fuzz|clippy|proptest|tests|ui-unit|gate-tests]" >&2
            exit 2
            ;;
    esac
done

run_cmd() {
    if [[ $dry_run == 1 ]]; then
        printf '[dry-run]'
        printf ' %q' "$@"
        printf '\n'
    else
        "$@"
    fi
}

in_nix() {
    if [[ -n ${IN_NIX_SHELL:-} ]]; then
        run_cmd "$@"
    else
        run_cmd nix develop --no-update-lock-file --command "$@"
    fi
}

# Validate ORDER_UP_SCOPE_JSON when provided. Malformed or truncated scope JSON
# fails closed to full workspace execution so no phase is skipped on partial data.
scope_json_ok=1
if [[ -n ${ORDER_UP_SCOPE_JSON:-} ]]; then
    if ! command -v python3 >/dev/null 2>&1 || ! python3 -c '
import json, os, sys
try:
    data = json.loads(os.environ["ORDER_UP_SCOPE_JSON"])
except Exception:
    sys.exit(1)
if not isinstance(data, dict) or data.get("truncated") is True:
    sys.exit(1)
' 2>/dev/null; then
        echo "local-gate: ORDER_UP_SCOPE_JSON is malformed or truncated, failing closed to full workspace" >&2
        scope_json_ok=0
    fi
fi

# Scoped execution is only active when Order Up explicitly sets a PR/scoped tier
# and ORDER_UP_SCOPE_JSON (if present) is valid and untruncated.
# Standalone invocations (ORDER_UP_TIER unset) and full/scheduled/extended/pre-release
# runs always execute the full omnibus workspace suite.
is_scoped_tier() {
    (( scope_json_ok == 1 )) || return 1
    case ${ORDER_UP_TIER:-} in
        scoped|quick|pr|verification) return 0 ;;
        *) return 1 ;;
    esac
}

changed_files=()
if [[ -n ${ORDER_UP_CHANGED_FILES:-} ]]; then
    while IFS= read -r line; do
        [[ -n $line ]] && changed_files+=("$line")
    done <<< "$ORDER_UP_CHANGED_FILES"
fi

# Explicit allowlist of paths known not to require Cargo/Rust builds or tests.
# Any unmatched path (e.g. config/e2e.toml, scripts/*, .github/workflows/*) fails closed.
is_explicit_non_rust_path() {
    case $1 in
        AGENTS.md|*/AGENTS.md) return 1 ;;
        docs/*|*.md|LICENSE|.gitignore|e2e/*) return 0 ;;
        *) return 1 ;;
    esac
}

# True only when in an untruncated scoped tier with non-empty ORDER_UP_CHANGED_FILES
# where EVERY changed path is on the explicit non-Rust allowlist.
is_known_non_rust_only_diff() {
    is_scoped_tier || return 1
    (( ${#changed_files[@]} > 0 )) || return 1
    local path
    for path in "${changed_files[@]}"; do
        is_explicit_non_rust_path "$path" || return 1
    done
    return 0
}

# True when every path in ORDER_UP_CHANGED_FILES is recognized for whole-gate phase skipping.
# Unrecognized paths (config/*, scripts/*, .github/*, root build files) fail closed.
all_changed_files_recognized_for_skip() {
    is_scoped_tier || return 1
    (( ${#changed_files[@]} > 0 )) || return 1
    local path
    for path in "${changed_files[@]}"; do
        if is_explicit_non_rust_path "$path"; then
            continue
        fi
        case $path in
            crates/*) continue ;;
            *) return 1 ;;
        esac
    done
    return 0
}

# Check whether any path in ORDER_UP_CHANGED_FILES matches a phase predicate.
# Only skips phases when invoked without --factory-phase (Order Up already runs
# phase path selection before invoking --factory-phase) and when every changed
# file is recognized and untruncated; otherwise fails closed (returns 0 = run).
changed_files_match_phase() {
    local target_phase=$1
    if [[ -n $phase ]]; then
        return 0
    fi
    if ! all_changed_files_recognized_for_skip; then
        return 0
    fi
    local path
    for path in "${changed_files[@]}"; do
        case $target_phase in
            format)
                case $path in
                    crates/*|fuzz/*|Cargo.toml|Cargo.lock|flake.nix|flake.lock)
                        return 0
                        ;;
                esac
                ;;
            nix-eval)
                case $path in
                    flake.nix|flake.lock|nix/*|Cargo.toml|Cargo.lock)
                        return 0
                        ;;
                esac
                ;;
            fuzz)
                case $path in
                    fuzz/*|scripts/fuzz/*|\
                    crates/coordinator-ark/*|crates/coordinator-ark-escrow/*|crates/coordinator-ark-swap/*|\
                    crates/coordinator-competitions/*|crates/coordinator-config/*|crates/coordinator-core/*|crates/coordinator-escrow/*|crates/coordinator-escrow-verifier/*|\
                    crates/coordinator-infra/*|crates/coordinator-payout-witness/*|crates/coordinator-recover/*|\
                    crates/coordinator-social/src/users/*|crates/coordinator-social/src/lib.rs|crates/coordinator-social/Cargo.toml|\
                    crates/coordinator/src/startup.rs|crates/coordinator/src/config.rs|\
                    Cargo.toml|Cargo.lock|flake.nix|flake.lock)
                        return 0
                        ;;
                esac
                ;;
            proptest)
                case $path in
                    crates/coordinator/tests/properties.rs|\
                    crates/coordinator/src/domain/mod.rs|\
                    crates/coordinator/src/startup.rs|crates/coordinator/src/config.rs|\
                    crates/coordinator/Cargo.toml|\
                    crates/coordinator-ark/*|crates/coordinator-ark-escrow/*|crates/coordinator-ark-swap/*|\
                    crates/coordinator-competitions/*|crates/coordinator-config/*|crates/coordinator-core/*|crates/coordinator-escrow/*|crates/coordinator-escrow-verifier/*|\
                    crates/coordinator-infra/*|crates/coordinator-payout-witness/*|crates/coordinator-recover/*|\
                    crates/coordinator-social/src/users/*|crates/coordinator-social/src/lib.rs|crates/coordinator-social/Cargo.toml|\
                    Cargo.toml|Cargo.lock|flake.nix|flake.lock)
                        return 0
                        ;;
                esac
                ;;
            ui-unit)
                case $path in
                    crates/coordinator-templates/*|crates/coordinator-ui-assets/*|crates/coordinator-recover-wasm/page/*|e2e/*|vendor/*|flake.nix|flake.lock)
                        return 0
                        ;;
                esac
                ;;
            gate-tests)
                case $path in
                    scripts/local-gate.sh|scripts/test_local_gate.py|.order-up.toml|.github/workflows/ci.yml|flake.nix|flake.lock)
                        return 0
                        ;;
                esac
                ;;
            *)
                return 0
                ;;
        esac
    done
    return 1
}

# Map a Cargo workspace package name (e.g. coordinator-synth) to its crate directory (crates/synth).
crate_dir_for_pkg() {
    local target_pkg=$1
    local manifest pkg_name
    for manifest in crates/*/Cargo.toml; do
        [[ -f $manifest ]] || continue
        pkg_name=$(awk '
            /^\[package\][[:space:]]*$/ { in_pkg=1; next }
            /^\[/ { in_pkg=0 }
            in_pkg && /^[[:space:]]*name[[:space:]]*=/ {
                sub(/^[^"]*"/, ""); sub(/".*$/, ""); print; exit
            }
        ' "$manifest")
        if [[ $pkg_name == "$target_pkg" ]]; then
            dirname "$manifest"
            return 0
        fi
    done
    return 1
}

# Resolve validated workspace Cargo package names from ORDER_UP_PACKAGES or ORDER_UP_CARGO_P_ARGS.
# Rejects multiline values and non-workspace package names; returns 1 to fail closed to --workspace.
scoped_pkgs=()
cargo_p_args=()
resolve_scoped_packages() {
    scoped_pkgs=()
    cargo_p_args=()
    is_scoped_tier || return 1

    local raw_pkgs=()
    if [[ -n ${ORDER_UP_PACKAGES:-} ]]; then
        [[ $ORDER_UP_PACKAGES != *$'\n'* && $ORDER_UP_PACKAGES != *$'\r'* ]] || return 1
        read -r -a raw_pkgs <<< "$ORDER_UP_PACKAGES"
    elif [[ -n ${ORDER_UP_CARGO_P_ARGS:-} ]]; then
        [[ $ORDER_UP_CARGO_P_ARGS != *$'\n'* && $ORDER_UP_CARGO_P_ARGS != *$'\r'* ]] || return 1
        local tokens=() i=0
        read -r -a tokens <<< "$ORDER_UP_CARGO_P_ARGS"
        while (( i < ${#tokens[@]} )); do
            case ${tokens[i]} in
                -p|--package)
                    (( i + 1 < ${#tokens[@]} )) || return 1
                    raw_pkgs+=("${tokens[i+1]}")
                    (( i += 2 ))
                    ;;
                --package=*)
                    raw_pkgs+=("${tokens[i]#--package=}")
                    (( i += 1 ))
                    ;;
                *)
                    return 1
                    ;;
            esac
        done
    else
        return 1
    fi

    (( ${#raw_pkgs[@]} > 0 )) || return 1
    local pkg
    for pkg in "${raw_pkgs[@]}"; do
        [[ $pkg =~ ^[A-Za-z0-9][A-Za-z0-9_-]*$ ]] || return 1
        crate_dir_for_pkg "$pkg" >/dev/null || return 1
        scoped_pkgs+=("$pkg")
        cargo_p_args+=(-p "$pkg")
    done
    return 0
}

# Trim and validate ORDER_UP_NEXTEST_FILTER if provided (defense-in-depth against flag injection).
# Whitespace-only values are treated as unset.
resolved_nextest_filter() {
    local filter=${ORDER_UP_NEXTEST_FILTER:-}
    filter="${filter#"${filter%%[![:space:]]*}"}"
    filter="${filter%"${filter##*[![:space:]]}"}"
    [[ -n $filter ]] || return 1
    if [[ $filter == *$'\n'* || $filter == *$'\r'* || $filter == -* ]]; then
        echo "warning: ignoring unsafe ORDER_UP_NEXTEST_FILTER: $filter" >&2
        return 1
    fi
    printf '%s' "$filter"
}

# True when at least one scoped package is expected to define tests under nextest
# (coordinator-verifier-enclave is a thin binary entrypoint with 0 unit tests).
scoped_packages_expect_tests() {
    local pkg
    for pkg in "${scoped_pkgs[@]}"; do
        if [[ $pkg != "coordinator-verifier-enclave" ]]; then
            return 0
        fi
    done
    return 1
}

run_phase() {
    case $1 in
        format)
            if ! changed_files_match_phase format; then
                echo "format: skipping (no matching changed files)"
                return 0
            fi
            in_nix cargo fmt --all --check
            ;;
        nix-eval)
            if ! changed_files_match_phase nix-eval; then
                echo "nix-eval: skipping (no matching changed files)"
                return 0
            fi
            run_cmd nix flake check --no-build --no-update-lock-file
            ;;
        fuzz)
            if ! changed_files_match_phase fuzz; then
                echo "fuzz: skipping (no matching changed files)"
                return 0
            fi
            run_cmd nix develop .#fuzz --no-update-lock-file --command bash scripts/fuzz/fuzz.sh check
            ;;
        clippy)
            if resolve_scoped_packages; then
                in_nix cargo clippy --locked "${cargo_p_args[@]}" --all-targets -- -D warnings -A clippy::double_must_use
            elif [[ -z ${ORDER_UP_PACKAGES:-} && -z ${ORDER_UP_CARGO_P_ARGS:-} ]] && is_known_non_rust_only_diff; then
                echo "clippy: skipping (only explicit non-Rust files in ORDER_UP_CHANGED_FILES)"
            else
                in_nix cargo clippy --locked --workspace --all-targets -- -D warnings -A clippy::double_must_use
            fi
            ;;
        proptest)
            if ! changed_files_match_phase proptest; then
                echo "proptest: skipping (no matching changed files)"
                return 0
            fi
            if resolve_scoped_packages; then
                local proptest_args=() pkg crate_dir
                for pkg in "${scoped_pkgs[@]}"; do
                    crate_dir=$(crate_dir_for_pkg "$pkg")
                    if [[ -f "$crate_dir/tests/properties.rs" ]]; then
                        proptest_args+=(-p "$pkg")
                    fi
                done
                if (( ${#proptest_args[@]} == 0 )); then
                    echo "proptest: skipping (no scoped packages define tests/properties.rs: ${scoped_pkgs[*]})"
                    return 0
                fi
                in_nix env PROPTEST_CASES="${PROPTEST_CASES:-256}" cargo test --locked "${proptest_args[@]}" --test properties
            elif [[ -z ${ORDER_UP_PACKAGES:-} && -z ${ORDER_UP_CARGO_P_ARGS:-} ]] && is_known_non_rust_only_diff; then
                echo "proptest: skipping (only explicit non-Rust files in ORDER_UP_CHANGED_FILES)"
            else
                in_nix env PROPTEST_CASES="${PROPTEST_CASES:-256}" cargo test --locked --workspace --test properties
            fi
            ;;
        tests)
            # Integration tests start their own async runtimes, SQLite writers, and
            # loopback servers. Bound simultaneous fixtures on shared builders.
            case ${NEXTEST_TEST_THREADS:-} in
                1|2|3|4) ;;
                *) export NEXTEST_TEST_THREADS=4 ;;
            esac
            if resolve_scoped_packages; then
                local nextest_cmd=(cargo nextest run --locked "${cargo_p_args[@]}")
                local filter=""
                if filter=$(resolved_nextest_filter); then
                    nextest_cmd+=(--no-tests=fail -E "$filter")
                elif scoped_packages_expect_tests; then
                    nextest_cmd+=(--no-tests=fail)
                fi
                in_nix "${nextest_cmd[@]}"

                local doc_args=() pkg crate_dir
                for pkg in "${scoped_pkgs[@]}"; do
                    # Only skip coordinator doctests when virtual scoping narrowed coordinator;
                    # retain doctests for any co-edited non-coordinator library crates.
                    if [[ -n $filter && $pkg == "coordinator" ]]; then
                        continue
                    fi
                    crate_dir=$(crate_dir_for_pkg "$pkg")
                    if [[ -f "$crate_dir/src/lib.rs" ]]; then
                        doc_args+=(-p "$pkg")
                    fi
                done
                if (( ${#doc_args[@]} == 0 )); then
                    if [[ -n $filter ]]; then
                        echo "doctests: skipping under narrowed nextest filter"
                    else
                        echo "doctests: skipping (no scoped packages define src/lib.rs: ${scoped_pkgs[*]})"
                    fi
                    return 0
                fi
                in_nix cargo test --locked "${doc_args[@]}" --doc
            elif [[ -z ${ORDER_UP_PACKAGES:-} && -z ${ORDER_UP_CARGO_P_ARGS:-} ]] && is_known_non_rust_only_diff; then
                echo "tests: skipping (only explicit non-Rust files in ORDER_UP_CHANGED_FILES)"
            else
                in_nix cargo nextest run --workspace --locked --no-tests=fail
                in_nix cargo test --workspace --locked --doc
            fi
            ;;
        ui-unit)
            if ! changed_files_match_phase ui-unit; then
                echo "ui-unit: skipping (no matching changed files)"
                return 0
            fi
            in_nix bash -lc 'cd e2e && node --test --test-concurrency=2 unit/*.test.cjs'
            ;;
        gate-tests)
            if ! changed_files_match_phase gate-tests; then
                echo "gate-tests: skipping (no matching changed files)"
                return 0
            fi
            run_cmd python3 -m unittest discover -s scripts -p 'test_local_gate.py' -v
            ;;
        *)
            echo "unknown phase: $1" >&2
            exit 2
            ;;
    esac
}

if [[ -n ${ORDER_UP_TIER:-} ]]; then
    echo "local-gate: tier=${ORDER_UP_TIER} packages=[${ORDER_UP_PACKAGES:-}] nextest_filter=[${ORDER_UP_NEXTEST_FILTER:-}] changed_files=${#changed_files[@]}"
fi

if [[ -n $phase ]]; then
    run_phase "$phase"
else
    for p in format nix-eval fuzz clippy proptest tests ui-unit gate-tests; do
        echo "=== gate phase: $p ==="
        run_phase "$p"
    done
fi
