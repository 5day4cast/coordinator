# Coordinator Development Commands
# Run `just help` to see all available commands

# Default recipe - show help
default:
    @just --list

# ============================================
# Build Commands
# ============================================

# Build the entire workspace
build:
    cargo build --workspace

# Build in release mode
build-release:
    cargo build --workspace --release

# Build the coordinator binary only
build-coordinator:
    cargo build -p coordinator-cli --bin coordinator

# Build the wallet CLI only
build-wallet-cli:
    cargo build -p coordinator-cli --bin wallet-cli

# Build WASM module
build-wasm:
    wasm-pack build crates/coordinator-wasm --target web --out-dir ../../pkg

# Build WASM module in release mode
build-wasm-release:
    wasm-pack build crates/coordinator-wasm --target web --release --out-dir ../../pkg

# ============================================
# Test Commands
# ============================================

# Run all tests
test:
    cargo test --workspace

# Run tests with output
test-verbose:
    cargo test --workspace -- --nocapture

# Run a specific test
test-one name:
    cargo test --workspace {{name}} -- --nocapture

# Run integration tests only
test-integration:
    cargo test --workspace --test '*'

# Run unit tests only
test-unit:
    cargo test --workspace --lib

# ============================================
# Code Quality
# ============================================

# Run clippy linter
clippy:
    cargo clippy --workspace --all-targets -- -D warnings

# Format code
fmt:
    cargo fmt --all

# Check formatting without modifying
fmt-check:
    cargo fmt --all -- --check

# Run all checks (format, clippy, test)
check-all: fmt-check clippy test

# ============================================
# Database Commands
# ============================================

# Run database migrations
migrate:
    sqlx migrate run --source crates/coordinator-infra/migrations/competitions
    sqlx migrate run --source crates/coordinator-infra/migrations/users

# Create a new migration
migrate-add name:
    sqlx migrate add -r {{name}} --source crates/coordinator-infra/migrations/competitions

# Prepare SQLx offline data
sqlx-prepare:
    cargo sqlx prepare --workspace

# ============================================
# Development Stack
# ============================================

# Start all development services (bitcoin, lnd, keymeld)
start:
    start-all

# Stop all development services
stop:
    stop-all

# Restart all services
restart: stop start

# Clean data directories and restart
fresh: stop
    clean-data
    @just start

# ============================================
# Individual Services
# ============================================

# Start Bitcoin regtest
bitcoin-start:
    start-regtest

# Stop Bitcoin
bitcoin-stop:
    stop-regtest

# Mine N blocks (default: 1)
mine n="1":
    mine-blocks {{n}}

# Start LND nodes
lnd-start:
    setup-lnd

# Setup channels between LND nodes
lnd-channels:
    setup-channels

# Stop LND nodes
lnd-stop:
    stop-lnd

# Start keymeld (gateway + enclaves)
keymeld-start:
    run-keymeld

# Stop keymeld
keymeld-stop:
    stop-keymeld

# ============================================
# Run Commands
# ============================================

# Create the operator token the admin listener requires (idempotent)
admin-token:
    @mkdir -p creds
    @test -s creds/admin_token || (openssl rand -hex 32 > creds/admin_token && chmod 600 creds/admin_token && echo "wrote creds/admin_token")

# Run the coordinator server
run: admin-token
    cargo run -p coordinator-cli --bin coordinator

# Run coordinator with debug logging
run-debug: admin-token
    RUST_LOG=debug cargo run -p coordinator-cli --bin coordinator

# Run coordinator with trace logging
run-trace: admin-token
    RUST_LOG=trace cargo run -p coordinator-cli --bin coordinator

# Run the wallet CLI
wallet *args:
    cargo run -p coordinator-cli --bin wallet-cli -- {{args}}

# ============================================
# E2E Testing (Rust integration tests)
# ============================================

# Run e2e tests (starts services, runs tests, stops services)
e2e: start
    @echo "Waiting for services to be ready..."
    @sleep 5
    cargo test --test e2e -- --test-threads=1 || (just stop && exit 1)
    @just stop

# Run e2e tests without managing services (assumes services are running)
e2e-only:
    cargo test --test e2e -- --test-threads=1

# ============================================
# Playwright E2E Tests (browser-based)
# ============================================

# Install Playwright dependencies
playwright-install:
    cd e2e && npm install && npx playwright install chromium

# Run Playwright tests (services must be running)
playwright:
    cd e2e && npm test

# Run Playwright tests with visible browser
playwright-headed:
    cd e2e && npm run test:headed

# Run Playwright tests with interactive UI
playwright-ui:
    cd e2e && npm run test:ui

# Run Playwright tests in debug mode
playwright-debug:
    cd e2e && npm run test:debug

# Generate Playwright test code by recording
playwright-codegen:
    cd e2e && npm run codegen http://localhost:9990

# ============================================
# E2E Mock Testing (for CI - no external services)
# ============================================

# Run Playwright E2E tests with mocked services (for CI)
# Uses internal mock implementations - no LND, keymeld, or oracle needed
e2e-mock:
    cd e2e && npm test

# Run mock E2E tests with visible browser (for debugging)
e2e-mock-headed:
    cd e2e && npm run test:headed

# Run mock E2E tests with interactive UI
e2e-mock-ui:
    cd e2e && npm run test:ui

# Run coordinator with e2e mock config (for manual testing)
run-e2e-mock:
    cargo run -p coordinator-cli --bin coordinator -- --config ./config/e2e.toml

# Run coordinator with e2e mock config and debug logging
run-e2e-mock-debug:
    RUST_LOG=debug cargo run -p coordinator-cli --bin coordinator -- --config ./config/e2e.toml

# ============================================
# Utility Commands
# ============================================

# Clean build artifacts
clean:
    cargo clean

# Clean data and logs directories
clean-data:
    clean-data

# Clean everything (build artifacts + data)
clean-all: clean clean-data

# Show service status
status:
    @echo "=== Bitcoin ==="
    @bitcoin-cli -datadir=data/bitcoin -rpcuser=coordinator -rpcpassword=coordinatorpass getblockchaininfo 2>/dev/null | jq '{blocks, chain}' || echo "Not running"
    @echo ""
    @echo "=== LND1 (coordinator) ==="
    @lncli --lnddir=data/lnd1 --rpcserver=127.0.0.1:10009 --network=regtest getinfo 2>/dev/null | jq '{alias, num_active_channels, synced_to_chain}' || echo "Not running"
    @echo ""
    @echo "=== LND2 (participant) ==="
    @lncli --lnddir=data/lnd2 --rpcserver=127.0.0.1:10010 --network=regtest getinfo 2>/dev/null | jq '{alias, num_active_channels, synced_to_chain}' || echo "Not running"
    @echo ""
    @echo "=== Keymeld ==="
    @curl -s http://127.0.0.1:8090/health 2>/dev/null && echo "Running" || echo "Not running"

# View logs for a service
logs service:
    @if [ -f "logs/{{service}}.log" ]; then \
        tail -f "logs/{{service}}.log"; \
    else \
        echo "Log file not found: logs/{{service}}.log"; \
        echo "Available logs:"; \
        ls -la logs/ 2>/dev/null || echo "No logs directory"; \
    fi

# ============================================
# Staging / Remote Testing
# ============================================

# Port-forward keymeld from staging cluster for local testing
# Requires: kubectl access to staging cluster
# Uses port 8090 to match local k3d setup
keymeld-staging:
    @echo "Port-forwarding keymeld from staging cluster..."
    @echo "Keymeld will be available at http://localhost:8090"
    @echo "Press Ctrl+C to stop"
    kubectl port-forward -n keymeld svc/keymeld 8090:8080

# Port-forward keymeld on a custom local port
keymeld-staging-port port="8090":
    @echo "Port-forwarding keymeld from staging to localhost:{{port}}..."
    kubectl port-forward -n keymeld svc/keymeld {{port}}:8080

# ============================================
# CI Commands
# ============================================

# Run CI checks (what CI will run)
ci: fmt-check clippy test

# Build for CI (release mode)
ci-build:
    cargo build --workspace --release --locked

# ============================================
# Help
# ============================================

# Show detailed help
help:
    @echo "Coordinator Development Commands"
    @echo "================================="
    @echo ""
    @echo "Quick Start:"
    @echo "  just start     - Start all services (bitcoin, lnd, keymeld)"
    @echo "  just run       - Run the coordinator server"
    @echo "  just stop      - Stop all services"
    @echo ""
    @echo "Development:"
    @echo "  just build     - Build the project"
    @echo "  just test      - Run tests"
    @echo "  just check-all - Run all code quality checks"
    @echo ""
    @echo "E2E Testing (Rust):"
    @echo "  just e2e       - Run full e2e tests (manages services)"
    @echo "  just e2e-only  - Run e2e tests (services must be running)"
    @echo ""
    @echo "Playwright Testing (Browser):"
    @echo "  just playwright-install - Install Playwright and browsers"
    @echo "  just playwright         - Run Playwright tests"
    @echo "  just playwright-headed  - Run with visible browser"
    @echo "  just playwright-ui      - Run with interactive UI"
    @echo ""
    @echo "E2E Mock Testing (CI - no external services):"
    @echo "  just e2e-mock           - Run Playwright with mocked services"
    @echo "  just e2e-mock-headed    - Run with visible browser"
    @echo "  just run-e2e-mock       - Run coordinator with mock config"
    @echo ""
    @echo "Services:"
    @echo "  just status    - Show status of all services"
    @echo "  just logs X    - Tail logs for service X (lnd1, lnd2, gateway, enclave-0, etc.)"
    @echo "  just mine N    - Mine N blocks"
    @echo ""
    @echo "Staging / Remote Testing:"
    @echo "  just keymeld-staging      - Port-forward keymeld from staging cluster"
    @echo "  just keymeld-staging-port - Port-forward on custom port"
    @echo ""
    @echo "Run 'just --list' to see all available commands"

# =============================================================================
# Property Testing (proptest)
# =============================================================================

# Run property-based tests (override case count with `just proptest 1024`)
proptest cases="256":
    PROPTEST_CASES={{cases}} cargo test --workspace --test properties

# =============================================================================
# Fuzz Testing (libFuzzer / cargo-fuzz)
# =============================================================================

# Type-check all libFuzzer targets under fuzz/ (run inside `nix develop .#fuzz`)
fuzz-check:
    RUSTFLAGS="--cfg fuzzing" cargo check --manifest-path fuzz/Cargo.toml --bins

# Run one libFuzzer target for `seconds` (run inside `nix develop .#fuzz`)
fuzz target="recovery_kit_v2" seconds="30":
    cargo fuzz run {{target}} -- -max_total_time={{seconds}}

# Smoke-run every libFuzzer target for `seconds` each (run inside `nix develop .#fuzz`)
fuzz-all seconds="10":
    for target in $(cargo fuzz list); do \
        echo "=== fuzzing $target ({{seconds}}s) ==="; \
        cargo fuzz run "$target" -- -max_total_time={{seconds}}; \
    done

# =============================================================================
# Mutation Testing (cargo-mutants)
# =============================================================================

# Run mutation testing with cargo-mutants (uses .cargo/mutants.toml)
[positional-arguments]
mutants *args:
    env -u CARGO_TARGET_DIR cargo mutants --test-tool nextest "$@"

# Run mutation testing scoped only to changes against `base` (default: master)
mutants-diff base="master":
    env -u CARGO_TARGET_DIR cargo mutants --in-diff <(git diff {{base}}...HEAD) --test-tool nextest

# Run Trupe-style LLVM coverage-guided batched mutation testing (pass e.g. `list`, `map`, `all`, `report`)
[positional-arguments]
mutants-batch *args:
    python3 scripts/mutants/mutants.py "$@"

# Run bounded libFuzzer smoke pass across every target (inside `nix develop .#fuzz`)
fuzz-smoke runs="2000":
    bash scripts/fuzz/fuzz.sh smoke --runs {{runs}}

# Run the full local Order Up verification gate
gate *args:
    bash scripts/local-gate.sh {{args}}
