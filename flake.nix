{
  description = "Coordinator - DLC competition platform with keymeld signing";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane";

    # Match the SDK and verifier to the Keymeld pin in Cargo.toml (Keymeld v0.9.1).
    keymeld = {
      url = "github:tee8z/keymeld/3adce67a9d4d3c5667c5b7c2c1733f37973111c1";
    };
  };

  nixConfig = {
    extra-substituters = [ "https://cache.nixos.org/" ];
    extra-trusted-public-keys = [
      "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY="
    ];
  };

  outputs = { self, nixpkgs, flake-utils, rust-overlay, crane, keymeld, ... }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        overlays = [ (import rust-overlay) (import ./nix/openssl.nix) ];
        pkgs = import nixpkgs {
          inherit system overlays;
        };

        # Use latest stable Rust - older versions have issues with secp256k1-sys WASM builds
        rustToolchain = pkgs.rust-bin.stable.latest.default.override {
          extensions = [ "rust-src" "rust-analyzer" "llvm-tools-preview" ];
          targets = [ "wasm32-unknown-unknown" ];
        };

        craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;
        workspaceVersion = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;

        # Parse Cargo.lock to get the exact wasm-bindgen version
        # This ensures wasm-bindgen-cli always matches what cargo is using
        cargoLock = builtins.fromTOML (builtins.readFile ./Cargo.lock);
        wasmBindgenVersion = (pkgs.lib.findFirst
          (pkg: pkg.name == "wasm-bindgen")
          (throw "wasm-bindgen not found in Cargo.lock")
          cargoLock.package).version;

        # wasm-bindgen-cli version is derived from Cargo.lock automatically
        wasm-bindgen-cli = pkgs.rustPlatform.buildRustPackage rec {
          pname = "wasm-bindgen-cli";
          version = wasmBindgenVersion;
          src = pkgs.fetchCrate {
            inherit pname version;
            hash = "sha256-UsuxILm1G6PkmVw0I/JF12CRltAfCJQFOaT4hFwvR8E=";
          };
          cargoHash = "sha256-iqQiWbsKlLBiJFeqIYiXo3cqxGLSjNM8SOWXGM9u43E=";
          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = [ pkgs.opensslPatched ] ++ pkgs.lib.optionals pkgs.stdenv.isDarwin [
            pkgs.curl
            pkgs.darwin.apple_sdk.frameworks.Security
          ];
          # Only build the CLI binary
          cargoBuildFlags = [ "--bin" "wasm-bindgen" "--bin" "wasm-bindgen-test-runner" ];
          doCheck = false;
        };

        # Common environment variables
        commonEnvs = {
          SQLX_OFFLINE = "true";
          RUST_LOG = "info";
          CARGO_INCREMENTAL = "1";
          OPENSSL_NO_VENDOR = "1";
          LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
        };

        # Common build dependencies
        commonNativeBuildInputs = with pkgs; [
          pkg-config
          cmake
          perl  # Required for openssl-sys build
          llvmPackages.libclang  # Required for bindgen (sqlite3-sys)
        ];

        # libclang also exposes an unwrapped clang. Keep the Nix wrapper first
        # so host linkers invoked as "clang" can find libc startup objects.
        shellNativeBuildInputs = [ pkgs.clang ] ++ commonNativeBuildInputs;

        commonBuildInputs = with pkgs; [
          opensslPatched
          sqlite
          curl
        ];

        # Source filtering for Rust builds
        src = pkgs.lib.cleanSourceWith {
          src = craneLib.path ./.;
          filter = path: type:
            (craneLib.filterCargoSources path type)
            || (builtins.match ".*\\.sql$" path != null)
            || (builtins.match ".*migrations.*" path != null)
            || (builtins.match ".*\\.html$" path != null)
            || (builtins.match ".*\\.js$" path != null)
            || (builtins.match ".*\\.css$" path != null)
            || (builtins.match ".*\\.svg$" path != null)
            # Vendored browser assets (fonts, avatars, WeatherStar, htmx, Bulma) bundled by coordinator-ui-assets.
            || (builtins.match ".*/vendor(/.*)?$" path != null)
            # Map land silhouette included by coordinator-templates's weather map template.
            || (builtins.match ".*\\.path$" path != null)
            # Keymeld enclave measurements compiled into the browser WASM.
            || (builtins.match ".*/keymeld-trusted-pcrs\\.json$" path != null)
            # Coordinator recovery keys and relays compiled into the recovery tools.
            || (builtins.match ".*/recovery-defaults\\.json$" path != null)
            # The recorded lab competition that synth and coordinator tests read.
            || (builtins.match ".*/fixtures/lab-competition\\.json$" path != null);
        };

        # Build workspace dependencies once (for caching)
        workspaceDeps = craneLib.buildDepsOnly ({
          pname = "coordinator-workspace-deps";
          version = workspaceVersion;
          inherit src;
          buildInputs = commonBuildInputs;
          nativeBuildInputs = commonNativeBuildInputs;
        } // commonEnvs);

        # WASM build for coordinator-wasm crate using craneLib
        # This properly pre-fetches dependencies to work in Nix's sandboxed build
        wasmTarget = "wasm32-unknown-unknown";

        # Use unwrapped clang 18 for wasm32 C compilation.
        # The wrapped version adds flags like -fzero-call-used-regs which aren't
        # supported for wasm32 targets.
        clang18-unwrapped = pkgs.llvmPackages_18.clang-unwrapped;
        clang18-lib = pkgs.llvmPackages_18.libclang.lib;

        # Create a wrapper script that calls clang with the correct include paths
        # and suppresses the memmove implicit declaration error (secp256k1-sys's
        # wasm-sysroot is missing this declaration - fixed in secp256k1-sys 0.12.0+
        # but bitcoin 0.32.x still uses older versions)
        wasm32-clang = pkgs.writeShellScriptBin "wasm32-clang" ''
          exec ${clang18-unwrapped}/bin/clang \
            -isystem ${clang18-lib}/lib/clang/18/include \
            -Wno-error=implicit-function-declaration \
            "$@"
        '';

        # Build WASM dependencies first (fetches from network during eval, not build)
        wasmDeps = craneLib.buildDepsOnly ({
          pname = "coordinator-wasm-deps";
          version = workspaceVersion;
          inherit src;
          buildInputs = commonBuildInputs;
          nativeBuildInputs = commonNativeBuildInputs ++ [ wasm32-clang ];
          CARGO_BUILD_TARGET = wasmTarget;
          cargoExtraArgs = "-p coordinator-wasm";
          # Smaller and faster than `release` (see Cargo.toml).
          CARGO_PROFILE = "wasm-release";
          # Use our wrapper clang for wasm32 target to work around secp256k1-sys
          # missing memmove declaration in wasm-sysroot (fixed in 0.12.0+)
          CC_wasm32_unknown_unknown = "${wasm32-clang}/bin/wasm32-clang";
        } // commonEnvs);

        # Build the WASM crate with cargo, then run wasm-bindgen
        coordinator-wasm = pkgs.stdenv.mkDerivation {
          pname = "coordinator-wasm";
          version = workspaceVersion;

          # Use the cargo artifacts from craneLib which has pre-fetched deps
          src = craneLib.buildPackage ({
            pname = "coordinator-wasm-cargo";
            version = workspaceVersion;
            inherit src;
            cargoArtifacts = wasmDeps;
            buildInputs = commonBuildInputs;
            nativeBuildInputs = commonNativeBuildInputs;
            CARGO_BUILD_TARGET = wasmTarget;
            cargoExtraArgs = "-p coordinator-wasm";
            CARGO_PROFILE = "wasm-release";
            # Use our wrapper clang for wasm32 target
            CC_wasm32_unknown_unknown = "${wasm32-clang}/bin/wasm32-clang";

            # Don't run tests for WASM target
            doCheck = false;

            installPhase = ''
              mkdir -p $out
              cp target/${wasmTarget}/wasm-release/coordinator_wasm.wasm $out/
              # Also copy the Cargo.toml for wasm-bindgen to read metadata
              cp crates/coordinator-wasm/Cargo.toml $out/
            '';
          } // commonEnvs);

          nativeBuildInputs = [
            wasm-bindgen-cli
            pkgs.binaryen
          ];

          # The same steps as scripts/build-wasm.sh; keep the two in step.
          buildPhase = ''
            # Run wasm-bindgen to generate JS bindings
            wasm-bindgen \
              --target web \
              --out-dir pkg \
              --out-name coordinator_wasm \
              $src/coordinator_wasm.wasm
            wasm-opt -Oz --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext --enable-mutable-globals --enable-reference-types --enable-multivalue \
              pkg/coordinator_wasm_bg.wasm -o pkg/coordinator_wasm_bg.wasm
          '';

          installPhase = ''
            mkdir -p $out/pkg
            cp -r pkg/* $out/pkg/
          '';
        };

        # Deterministic recovery-only WASM module (`coordinator-recover-wasm`):
        # single host import (`env.random_bytes`), zero wasm-bindgen, bit-for-bit reproducible.
        recoverWasmRustFlags = builtins.concatStringsSep " " [
          ''--cfg getrandom_backend="custom"''
          "--remap-path-prefix=/build=/src"
          "--remap-path-prefix=${rustToolchain}=/rustc"
          "-C debuginfo=0"
        ];

        recoverWasmDeps = craneLib.buildDepsOnly ({
          pname = "coordinator-recover-wasm-deps";
          version = workspaceVersion;
          inherit src;
          buildInputs = commonBuildInputs;
          nativeBuildInputs = commonNativeBuildInputs ++ [ wasm32-clang ];
          CARGO_BUILD_TARGET = wasmTarget;
          cargoExtraArgs = "-p coordinator-recover-wasm";
          CARGO_PROFILE = "wasm-release";
          CC_wasm32_unknown_unknown = "${wasm32-clang}/bin/wasm32-clang";
          RUSTFLAGS = recoverWasmRustFlags;
        } // commonEnvs // {
          CARGO_INCREMENTAL = "0";
        });

        coordinator-recover-wasm = pkgs.stdenv.mkDerivation {
          pname = "coordinator-recover-wasm";
          version = workspaceVersion;

          src = craneLib.buildPackage ({
            pname = "coordinator-recover-wasm-cargo";
            version = workspaceVersion;
            inherit src;
            cargoArtifacts = recoverWasmDeps;
            buildInputs = commonBuildInputs;
            nativeBuildInputs = commonNativeBuildInputs ++ [ wasm32-clang ];
            CARGO_BUILD_TARGET = wasmTarget;
            cargoExtraArgs = "-p coordinator-recover-wasm";
            CARGO_PROFILE = "wasm-release";
            CC_wasm32_unknown_unknown = "${wasm32-clang}/bin/wasm32-clang";
            RUSTFLAGS = recoverWasmRustFlags;
            doCheck = false;

            installPhase = ''
              mkdir -p $out
              cp target/${wasmTarget}/wasm-release/coordinator_recover_wasm.wasm $out/
            '';
          } // commonEnvs // {
            CARGO_INCREMENTAL = "0";
          });

          nativeBuildInputs = [ pkgs.binaryen ];

          buildPhase = ''
            wasm-opt -Oz --strip-debug --strip-producers --strip-dwarf \
              --enable-bulk-memory --enable-nontrapping-float-to-int \
              --enable-sign-ext --enable-mutable-globals --enable-reference-types \
              --enable-multivalue \
              $src/coordinator_recover_wasm.wasm -o coordinator_recover_wasm.wasm
          '';

          installPhase = ''
            mkdir -p $out
            cp coordinator_recover_wasm.wasm $out/coordinator_recover_wasm.wasm
          '';
        };

        # Single-file guided recovery page (`5day4cast-recovery.html`), reproducible bit-for-bit.
        recoveryPageCommit = self.rev or self.dirtyRev or "dirty";
        recovery-page = pkgs.stdenv.mkDerivation {
          pname = "5day4cast-recovery-page";
          version = workspaceVersion;
          dontUnpack = true;
          nativeBuildInputs = [ pkgs.python3 ];

          buildPhase = ''
            python3 ${./scripts/assemble-recover-page.py} \
              --template ${./crates/coordinator-recover-wasm/page/template.html} \
              --css ${./crates/coordinator-recover-wasm/page/recover.css} \
              --js ${./crates/coordinator-recover-wasm/page/recover.js} \
              --wasm ${coordinator-recover-wasm}/coordinator_recover_wasm.wasm \
              --version ${pkgs.lib.escapeShellArg workspaceVersion} \
              --commit ${pkgs.lib.escapeShellArg recoveryPageCommit} \
              --output 5day4cast-recovery.html
            sha256sum 5day4cast-recovery.html > 5day4cast-recovery.html.sha256
          '';

          installPhase = ''
            mkdir -p $out
            cp 5day4cast-recovery.html $out/5day4cast-recovery.html
            cp 5day4cast-recovery.html.sha256 $out/5day4cast-recovery.html.sha256
            cp ${coordinator-recover-wasm}/coordinator_recover_wasm.wasm $out/coordinator_recover_wasm.wasm
          '';
        };

        # Main coordinator binary
        coordinator = craneLib.buildPackage ({
          pname = "coordinator";
          version = workspaceVersion;
          inherit src;
          cargoArtifacts = workspaceDeps;
          buildInputs = commonBuildInputs;
          nativeBuildInputs = commonNativeBuildInputs;
          cargoExtraArgs = "-p coordinator-cli --bin coordinator";

          postInstall = ''
            mkdir -p $out/share/coordinator
            cp -r crates/coordinator-infra/migrations $out/share/coordinator/
          '';
        } // commonEnvs);

        # Wallet CLI binary
        wallet-cli = craneLib.buildPackage ({
          pname = "wallet-cli";
          version = workspaceVersion;
          inherit src;
          cargoArtifacts = workspaceDeps;
          buildInputs = commonBuildInputs;
          nativeBuildInputs = commonNativeBuildInputs;
          cargoExtraArgs = "-p coordinator-cli --bin wallet-cli";
        } // commonEnvs);

        # Synth binary (synthetic testing service)
        synth = craneLib.buildPackage ({
          pname = "synth";
          version = workspaceVersion;
          inherit src;
          cargoArtifacts = workspaceDeps;
          buildInputs = commonBuildInputs;
          nativeBuildInputs = commonNativeBuildInputs;
          cargoExtraArgs = "--bin synth --bin coord";
        } // commonEnvs);

        # The gateway is generic. Coordinator's measured image owns the verifier.
        keymeld-gateway = keymeld.packages.${system}.keymeld-gateway-escrow;
        mkCoordinatorEnclave = { lnurl, localWitness ? false }: craneLib.buildPackage ({
          pname = if localWitness then "coordinator-verifier-enclave-simulation"
            else if lnurl then "coordinator-verifier-enclave-lnurl" else "coordinator-verifier-enclave";
          version = workspaceVersion;
          inherit src;
          cargoArtifacts = workspaceDeps;
          buildInputs = commonBuildInputs;
          nativeBuildInputs = commonNativeBuildInputs;
          cargoExtraArgs = "-p coordinator-verifier-enclave --bin coordinator-verifier-enclave"
            + pkgs.lib.optionalString (lnurl || localWitness)
              (" --features " + pkgs.lib.concatStringsSep ","
                (pkgs.lib.optional lnurl "lnurl" ++ pkgs.lib.optional localWitness "payout-witness-local"));
        } // commonEnvs);
        coordinator-verifier-enclave = mkCoordinatorEnclave { lnurl = false; };
        coordinator-verifier-enclave-lnurl = mkCoordinatorEnclave { lnurl = true; };
        coordinator-verifier-enclave-simulation = mkCoordinatorEnclave { lnurl = true; localWitness = true; };
        coordinator-lnurl-relay = craneLib.buildPackage ({
          pname = "coordinator-lnurl-relay";
          version = workspaceVersion;
          inherit src;
          cargoArtifacts = workspaceDeps;
          buildInputs = commonBuildInputs;
          nativeBuildInputs = commonNativeBuildInputs;
          cargoExtraArgs = "-p coordinator-lnurl-relay --bin coordinator-lnurl-relay";
        } // commonEnvs);
        coordinator-payout-witness = craneLib.buildPackage ({
          pname = "coordinator-payout-witness";
          version = workspaceVersion;
          inherit src;
          cargoArtifacts = workspaceDeps;
          buildInputs = commonBuildInputs;
          nativeBuildInputs = commonNativeBuildInputs;
          cargoExtraArgs = "-p coordinator-payout-witness --bin coordinator-payout-witness";
        } // commonEnvs);
        coordinator-nitro-entrypoint = pkgs.writeShellApplication {
          name = "coordinator-nitro-entrypoint";
          runtimeInputs = [ pkgs.socat pkgs.iproute2 pkgs.util-linux pkgs.coreutils ];
          text = builtins.readFile ./scripts/coordinator-nitro-entrypoint.sh;
        };
        mkCoordinatorEnclaveImage = suffix: enclave: pkgs.dockerTools.buildLayeredImage {
          name = "coordinator-verifier-enclave${suffix}";
          tag = "latest";
          contents = [ enclave coordinator-nitro-entrypoint pkgs.cacert pkgs.tzdata ];
          config = {
            Entrypoint = [ "${coordinator-nitro-entrypoint}/bin/coordinator-nitro-entrypoint" ];
            Cmd = [ "${enclave}/bin/coordinator-verifier-enclave" ];
            Env = [
              "SSL_CERT_FILE=${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt"
              "RUST_LOG=info"
              "COORDINATOR_ESCROW_LNURL_ENABLED=false"
              "COORDINATOR_LNURL_RELAY_PORT=8101"
            ];
          };
        };
        docker-coordinator-verifier-enclave = mkCoordinatorEnclaveImage "" coordinator-verifier-enclave;
        docker-coordinator-verifier-enclave-lnurl = mkCoordinatorEnclaveImage "-lnurl" coordinator-verifier-enclave-lnurl;
        docker-coordinator-lnurl-relay = pkgs.dockerTools.buildLayeredImage {
          name = "coordinator-lnurl-relay";
          tag = "latest";
          contents = [ coordinator-lnurl-relay ];
          config = {
            Cmd = [ "${coordinator-lnurl-relay}/bin/coordinator-lnurl-relay" ];
            Env = [ "COORDINATOR_LNURL_RELAY_PORT=8101" "TRANSPORT_MODE=vsock" ];
          };
        };
        build-coordinator-eif = pkgs.writeShellScriptBin "build-coordinator-eif" (
          builtins.readFile ./scripts/build-coordinator-verifier-enclave-eif.sh
        );

        # Python environment with moto for AWS S3 mocking
        moto-env = pkgs.python3.withPackages (ps: with ps; [
          moto
          flask
          flask-cors
          werkzeug
          boto3
        ]);

        # ============================================
        # Helper Scripts for Development Environment
        # ============================================

        # Script: Start Bitcoin regtest
        start-regtest = pkgs.writeShellScriptBin "start-regtest" ''
          set -e
          DATA_DIR="''${DATA_DIR:-$PWD/data}"
          LOGS_DIR="''${LOGS_DIR:-$PWD/logs}"
          BITCOIN_DIR="$DATA_DIR/bitcoin"

          mkdir -p "$BITCOIN_DIR" "$LOGS_DIR"

          # Create bitcoin.conf if not exists
          if [ ! -f "$BITCOIN_DIR/bitcoin.conf" ]; then
            cat > "$BITCOIN_DIR/bitcoin.conf" <<EOF
          regtest=1
          server=1
          txindex=1
          rpcuser=coordinator
          rpcpassword=coordinatorpass
          rpcallowip=127.0.0.1
          rpcbind=127.0.0.1
          fallbackfee=0.00001
          zmqpubrawblock=tcp://127.0.0.1:28332
          zmqpubrawtx=tcp://127.0.0.1:28333
          [regtest]
          rpcport=18443
          port=18444
          EOF
          fi

          echo "Starting bitcoind in regtest mode..."
          ${pkgs.bitcoind}/bin/bitcoind \
            -datadir="$BITCOIN_DIR" \
            -daemon \
            -printtoconsole=0

          # Wait for bitcoind to be ready
          echo "Waiting for bitcoind..."
          for i in {1..30}; do
            if ${pkgs.bitcoin}/bin/bitcoin-cli \
              -datadir="$BITCOIN_DIR" \
              -rpcuser=coordinator \
              -rpcpassword=coordinatorpass \
              getblockchaininfo > /dev/null 2>&1; then
              echo "bitcoind is ready!"
              break
            fi
            sleep 1
          done

          # Create a wallet if needed
          ${pkgs.bitcoin}/bin/bitcoin-cli \
            -datadir="$BITCOIN_DIR" \
            -rpcuser=coordinator \
            -rpcpassword=coordinatorpass \
            -named createwallet wallet_name="coordinator" descriptors=true 2>/dev/null || true

          echo "Bitcoin regtest ready on port 18443"
        '';

        # Script: Stop Bitcoin
        stop-regtest = pkgs.writeShellScriptBin "stop-regtest" ''
          set -e
          DATA_DIR="''${DATA_DIR:-$PWD/data}"

          ${pkgs.bitcoin}/bin/bitcoin-cli \
            -datadir="$DATA_DIR/bitcoin" \
            -rpcuser=coordinator \
            -rpcpassword=coordinatorpass \
            stop 2>/dev/null || echo "bitcoind not running"

          echo "Bitcoin stopped"
        '';

        # Script: Mine blocks
        mine-blocks = pkgs.writeShellScriptBin "mine-blocks" ''
          set -e
          DATA_DIR="''${DATA_DIR:-$PWD/data}"
          COUNT="''${1:-1}"

          # Get an address from the wallet
          ADDR=$(${pkgs.bitcoin}/bin/bitcoin-cli \
            -datadir="$DATA_DIR/bitcoin" \
            -rpcuser=coordinator \
            -rpcpassword=coordinatorpass \
            getnewaddress)

          ${pkgs.bitcoin}/bin/bitcoin-cli \
            -datadir="$DATA_DIR/bitcoin" \
            -rpcuser=coordinator \
            -rpcpassword=coordinatorpass \
            generatetoaddress "$COUNT" "$ADDR"

          echo "Mined $COUNT blocks"
        '';

        # Script: Setup LND nodes with channels
        setup-lnd = pkgs.writeShellScriptBin "setup-lnd" ''
          set -e
          DATA_DIR="''${DATA_DIR:-$PWD/data}"
          LOGS_DIR="''${LOGS_DIR:-$PWD/logs}"

          LND1_DIR="$DATA_DIR/lnd1"
          LND2_DIR="$DATA_DIR/lnd2"

          mkdir -p "$LND1_DIR" "$LND2_DIR" "$LOGS_DIR"

          BITCOIN_CLI="${pkgs.bitcoin}/bin/bitcoin-cli -datadir=$DATA_DIR/bitcoin -rpcuser=coordinator -rpcpassword=coordinatorpass"

          echo "Starting LND node 1 (coordinator)..."

          # Start LND 1 (coordinator's node)
          ${pkgs.lnd}/bin/lnd \
            --lnddir="$LND1_DIR" \
            --bitcoin.regtest \
            --bitcoin.node=bitcoind \
            --bitcoind.rpcuser=coordinator \
            --bitcoind.rpcpass=coordinatorpass \
            --bitcoind.rpchost=127.0.0.1:18443 \
            --bitcoind.zmqpubrawblock=tcp://127.0.0.1:28332 \
            --bitcoind.zmqpubrawtx=tcp://127.0.0.1:28333 \
            --rpclisten=127.0.0.1:10009 \
            --restlisten=127.0.0.1:8080 \
            --listen=127.0.0.1:9735 \
            --noseedbackup \
            --debuglevel=info \
            > "$LOGS_DIR/lnd1.log" 2>&1 &
          echo $! > "$DATA_DIR/lnd1.pid"

          echo "Starting LND node 2 (participant)..."

          # Start LND 2 (participant's node)
          ${pkgs.lnd}/bin/lnd \
            --lnddir="$LND2_DIR" \
            --bitcoin.regtest \
            --bitcoin.node=bitcoind \
            --bitcoind.rpcuser=coordinator \
            --bitcoind.rpcpass=coordinatorpass \
            --bitcoind.rpchost=127.0.0.1:18443 \
            --bitcoind.zmqpubrawblock=tcp://127.0.0.1:28332 \
            --bitcoind.zmqpubrawtx=tcp://127.0.0.1:28333 \
            --rpclisten=127.0.0.1:10010 \
            --restlisten=127.0.0.1:8081 \
            --listen=127.0.0.1:9736 \
            --noseedbackup \
            --debuglevel=info \
            > "$LOGS_DIR/lnd2.log" 2>&1 &
          echo $! > "$DATA_DIR/lnd2.pid"

          echo "Waiting for LND nodes to initialize..."
          sleep 5

          # Wait for LND1 to be ready
          for i in {1..30}; do
            if ${pkgs.lnd}/bin/lncli --lnddir="$LND1_DIR" --rpcserver=127.0.0.1:10009 --network=regtest getinfo > /dev/null 2>&1; then
              echo "LND1 is ready!"
              break
            fi
            sleep 1
          done

          # Wait for LND2 to be ready
          for i in {1..30}; do
            if ${pkgs.lnd}/bin/lncli --lnddir="$LND2_DIR" --rpcserver=127.0.0.1:10010 --network=regtest getinfo > /dev/null 2>&1; then
              echo "LND2 is ready!"
              break
            fi
            sleep 1
          done

          echo ""
          echo "LND nodes started!"
          echo "  LND1 RPC: 127.0.0.1:10009 (coordinator)"
          echo "  LND1 REST: 127.0.0.1:8080"
          echo "  LND2 RPC: 127.0.0.1:10010 (participant)"
          echo "  LND2 REST: 127.0.0.1:8081"
          echo ""
          echo "Run 'setup-channels' to create channels between nodes"
        '';

        # Script: Setup channels between LND nodes
        setup-channels = pkgs.writeShellScriptBin "setup-channels" ''
          set -e
          DATA_DIR="''${DATA_DIR:-$PWD/data}"

          LND1_DIR="$DATA_DIR/lnd1"
          LND2_DIR="$DATA_DIR/lnd2"

          BITCOIN_CLI="${pkgs.bitcoin}/bin/bitcoin-cli -datadir=$DATA_DIR/bitcoin -rpcuser=coordinator -rpcpassword=coordinatorpass"
          LNCLI1="${pkgs.lnd}/bin/lncli --lnddir=$LND1_DIR --rpcserver=127.0.0.1:10009 --network=regtest"
          LNCLI2="${pkgs.lnd}/bin/lncli --lnddir=$LND2_DIR --rpcserver=127.0.0.1:10010 --network=regtest"

          echo "Getting node pubkeys..."
          LND1_PUBKEY=$($LNCLI1 getinfo | ${pkgs.jq}/bin/jq -r '.identity_pubkey')
          LND2_PUBKEY=$($LNCLI2 getinfo | ${pkgs.jq}/bin/jq -r '.identity_pubkey')

          echo "LND1 pubkey: $LND1_PUBKEY"
          echo "LND2 pubkey: $LND2_PUBKEY"

          # Fund LND1 wallet
          echo "Funding LND1 wallet..."
          LND1_ADDR=$($LNCLI1 newaddress p2wkh | ${pkgs.jq}/bin/jq -r '.address')
          $BITCOIN_CLI sendtoaddress "$LND1_ADDR" 10

          # Fund LND2 wallet
          echo "Funding LND2 wallet..."
          LND2_ADDR=$($LNCLI2 newaddress p2wkh | ${pkgs.jq}/bin/jq -r '.address')
          $BITCOIN_CLI sendtoaddress "$LND2_ADDR" 10

          # Mine blocks to confirm
          echo "Mining blocks to confirm funding..."
          mine-blocks 6

          # Wait for wallets to sync
          sleep 3

          # Connect LND1 to LND2
          echo "Connecting LND1 to LND2..."
          $LNCLI1 connect "$LND2_PUBKEY@127.0.0.1:9736" || true

          # Open channel from LND1 to LND2
          echo "Opening channel LND1 -> LND2 (1,000,000 sats)..."
          $LNCLI1 openchannel "$LND2_PUBKEY" 1000000

          # Mine blocks to confirm channel
          echo "Mining blocks to confirm channel..."
          mine-blocks 6

          # Wait for channel to be active
          echo "Waiting for channel to become active..."
          sleep 5

          echo ""
          echo "Channel setup complete!"
          $LNCLI1 listchannels | ${pkgs.jq}/bin/jq '.channels[] | {remote_pubkey, capacity, local_balance, remote_balance}'
        '';

        # Script: Stop LND nodes
        stop-lnd = pkgs.writeShellScriptBin "stop-lnd" ''
          set -e
          DATA_DIR="''${DATA_DIR:-$PWD/data}"

          for pidfile in "$DATA_DIR/lnd1.pid" "$DATA_DIR/lnd2.pid"; do
            if [ -f "$pidfile" ]; then
              pid=$(cat "$pidfile")
              if kill -0 "$pid" 2>/dev/null; then
                echo "Stopping LND (pid $pid)..."
                kill "$pid" || true
              fi
              rm -f "$pidfile"
            fi
          done

          echo "LND nodes stopped"
        '';

        # Script: Run keymeld the way its own local launcher does: Moto stands in
        # for AWS KMS, enclaves listen on local TCP ports, and the gateway runs in
        # keymeld's development environment with a generated channel credential.
        # Simulated enclaves produce no Nitro attestation; config/local.toml sets
        # keymeld_settings.dangerous_trust_unattested_enclaves for this stack.
        run-keymeld = pkgs.writeShellScriptBin "run-keymeld" ''
          set -euo pipefail
          DATA_DIR="''${DATA_DIR:-$PWD/data}"
          LOGS_DIR="''${LOGS_DIR:-$PWD/logs}"
          KEYMELD_DIR="$DATA_DIR/keymeld"
          KEYMELD_PORT="''${KEYMELD_PORT:-8090}"
          MOTO_PORT="''${MOTO_PORT:-4566}"
          # Compiled support does not enable outbound LNURL requests.
          export COORDINATOR_ESCROW_LNURL_ENABLED="''${COORDINATOR_ESCROW_LNURL_ENABLED:-false}"
          export COORDINATOR_LNURL_RELAY_PORT="''${COORDINATOR_LNURL_RELAY_PORT:-8101}"
          case "$COORDINATOR_ESCROW_LNURL_ENABLED" in
            true|false) ;;
            *) echo "COORDINATOR_ESCROW_LNURL_ENABLED must be true or false" >&2; exit 1 ;;
          esac
          case "$COORDINATOR_LNURL_RELAY_PORT" in
            ""|*[!0-9]*) echo "COORDINATOR_LNURL_RELAY_PORT must be a TCP port" >&2; exit 1 ;;
          esac
          if [ "$COORDINATOR_LNURL_RELAY_PORT" -lt 1 ] || [ "$COORDINATOR_LNURL_RELAY_PORT" -gt 65535 ]; then
            echo "COORDINATOR_LNURL_RELAY_PORT must be between 1 and 65535" >&2
            exit 1
          fi
          # Browser origins allowed to fetch enclave keys directly from the gateway.
          COORDINATOR_ORIGINS="''${COORDINATOR_ORIGINS:-http://localhost:9990,http://127.0.0.1:9990}"
          KMS_ALIAS="alias/keymeld-enclave-master-key"
          KMS_ENDPOINT="http://127.0.0.1:$MOTO_PORT"
          # LD_LIBRARY_PATH from the dev shell must not leak into Python or the
          # nix-built keymeld binaries; see run-moto.
          AWS="env -u LD_LIBRARY_PATH ${pkgs.awscli2}/bin/aws --endpoint-url $KMS_ENDPOINT"
          KEYMELD_GATEWAY="env -u LD_LIBRARY_PATH ${keymeld-gateway}/bin/keymeld-gateway"
          KEYMELD_ENCLAVE="env -u LD_LIBRARY_PATH ${coordinator-verifier-enclave-simulation}/bin/coordinator-verifier-enclave"
          COORDINATOR_LNURL_RELAY="env -u LD_LIBRARY_PATH ${coordinator-lnurl-relay}/bin/coordinator-lnurl-relay"
          CURL="env -u LD_LIBRARY_PATH ${pkgs.curl}/bin/curl -fsS --max-time 2"

          mkdir -p "$KEYMELD_DIR" "$LOGS_DIR"

          export KEYMELD_ENVIRONMENT=development
          export KEYMELD_DANGEROUS_TRUST_UNATTESTED_ENCLAVES=true
          # A fresh ledger is an explicit administrative action, never a startup side effect.
          export COORDINATOR_PAYOUT_WITNESS_MODE="''${COORDINATOR_PAYOUT_WITNESS_MODE:-local-simulation}"
          : "''${COORDINATOR_PAYOUT_WITNESS_LEDGER_ID:?Set the ledger UUID printed by coordinator-payout-witness initialize-empty or from the reviewed import}"
          export COORDINATOR_PAYOUT_WITNESS_LEDGER_ID
          case "$COORDINATOR_PAYOUT_WITNESS_MODE" in
            local-simulation)
              : "''${COORDINATOR_PAYOUT_WITNESS_DATABASE:?Set the existing absolute witness database path}"
              case "$COORDINATOR_PAYOUT_WITNESS_DATABASE" in
                /*) ;;
                *) echo "Witness database path must be absolute" >&2; exit 1 ;;
              esac
              if [ ! -s "$COORDINATOR_PAYOUT_WITNESS_DATABASE" ]; then
                echo "Initialize the witness explicitly before starting enclaves" >&2
                exit 1
              fi
              export COORDINATOR_PAYOUT_WITNESS_DATABASE
              ;;
            https)
              : "''${COORDINATOR_PAYOUT_WITNESS_URL:?Set the fixed HTTPS witness URL}"
              : "''${COORDINATOR_PAYOUT_WITNESS_KEY_FILE:?Set the protected witness authentication key file}"
              export COORDINATOR_PAYOUT_WITNESS_URL COORDINATOR_PAYOUT_WITNESS_KEY_FILE
              ;;
            *) echo "Witness mode must be local-simulation or https" >&2; exit 1 ;;
          esac
          export AWS_ACCESS_KEY_ID=test AWS_SECRET_ACCESS_KEY=test
          export AWS_DEFAULT_REGION=us-west-2 AWS_REGION=us-west-2 AWS_EC2_METADATA_DISABLED=true

          run-moto
          if ! $AWS kms describe-key --key-id "$KMS_ALIAS" > /dev/null 2>&1; then
            echo "Creating Moto KMS key $KMS_ALIAS..."
            KMS_KEY_ID=$($AWS kms create-key \
              --description "Keymeld enclave master key (local simulation)" \
              --query KeyMetadata.KeyId --output text)
            $AWS kms create-alias --alias-name "$KMS_ALIAS" --target-key-id "$KMS_KEY_ID"
          fi

          # The gateway authenticates every enclave command with this credential.
          export KEYMELD_GATEWAY_SIGNING_KEY_FILE="$KEYMELD_DIR/development-channel.key"
          if [ ! -f "$KEYMELD_GATEWAY_SIGNING_KEY_FILE" ]; then
            $KEYMELD_GATEWAY --generate-channel-key "$KEYMELD_GATEWAY_SIGNING_KEY_FILE" > /dev/null
          fi
          chmod 600 "$KEYMELD_GATEWAY_SIGNING_KEY_FILE"
          ENCLAVE_GATEWAY_PUBLIC_KEY=$($KEYMELD_GATEWAY --channel-public-key "$KEYMELD_GATEWAY_SIGNING_KEY_FILE")
          export ENCLAVE_GATEWAY_PUBLIC_KEY
          export ENCLAVE_KMS_KEY_ID="$KMS_ALIAS"
          export ENCLAVE_KMS_ENDPOINT="$KMS_ENDPOINT"

          if [ "$COORDINATOR_ESCROW_LNURL_ENABLED" = true ] || [ "$COORDINATOR_PAYOUT_WITNESS_MODE" = https ]; then
            TRANSPORT_MODE=tcp $COORDINATOR_LNURL_RELAY > "$LOGS_DIR/lnurl-relay.log" 2>&1 &
            echo $! > "$KEYMELD_DIR/lnurl-relay.pid"
          fi
          echo "Starting Coordinator enclaves (simulated, TCP)..."
          for i in 0 1 2; do
            port=$((5000 + i))
            ENCLAVE_ID=$i VSOCK_PORT=$port TRANSPORT_MODE=tcp TCP_HOST=127.0.0.1 \
              $KEYMELD_ENCLAVE > "$LOGS_DIR/enclave-$i.log" 2>&1 &
            echo $! > "$KEYMELD_DIR/enclave-$i.pid"
            echo "  Enclave $i started on 127.0.0.1:$port"
          done

          GATEWAY_CONFIG="$KEYMELD_DIR/gateway.yaml"
          ORIGINS_YAML=$(printf '%s' "$COORDINATOR_ORIGINS" | sed 's/[^,]*/"&"/g')
          cat > "$GATEWAY_CONFIG" <<EOF
          environment: development
          server:
            host: "127.0.0.1"
            port: $KEYMELD_PORT
            enable_cors: true
            cors_allowed_origins: [$ORIGINS_YAML]
            enable_compression: true
          kms:
            enabled: true
            endpoint_url: "$KMS_ENDPOINT"
            key_id: "$KMS_ALIAS"
          database:
            path: "$KEYMELD_DIR/keymeld.db"
            max_connections: 10
            connection_timeout_secs: 30
            idle_timeout_secs: 60
            enable_wal_mode: true
          enclaves:
            enclaves:
              - { id: 0, cid: 2, port: 5000, transport: tcp, tcp_host: "127.0.0.1" }
              - { id: 1, cid: 2, port: 5001, transport: tcp, tcp_host: "127.0.0.1" }
              - { id: 2, cid: 2, port: 5002, transport: tcp, tcp_host: "127.0.0.1" }
          coordinator:
            processing_interval_ms: 100
            health_check_interval_secs: 5
          logging:
            level: info
            format: pretty
            enable_json: false
            enable_file_output: false
            file_path: null
          security:
            enable_attestation: false
            strict_validation: false
            allow_insecure_connections: true
            require_tls: false
          development:
            enable_test_endpoints: false
            disable_enclave_verification: true
            extended_logging: false
          EOF

          echo "Starting keymeld gateway..."
          sleep 1
          CONFIG_PATH="$GATEWAY_CONFIG" RUST_LOG="''${RUST_LOG:-info}" \
            $KEYMELD_GATEWAY > "$LOGS_DIR/gateway.log" 2>&1 &
          echo $! > "$KEYMELD_DIR/gateway.pid"

          echo "Waiting for keymeld gateway..."
          for i in $(seq 1 120); do
            if $CURL "http://127.0.0.1:$KEYMELD_PORT/api/v1/health" > /dev/null 2>&1; then
              break
            fi
            if ! kill -0 "$(cat "$KEYMELD_DIR/gateway.pid")" 2>/dev/null; then
              echo "Keymeld gateway exited; see $LOGS_DIR/gateway.log" >&2
              exit 1
            fi
            sleep 1
          done
          for i in 0 1 2; do
            $CURL "http://127.0.0.1:$KEYMELD_PORT/api/v1/enclaves/$i/public-key" > /dev/null \
              || { echo "Enclave $i is not reachable through the gateway; see $LOGS_DIR" >&2; exit 1; }
          done

          echo ""
          # Verifier capabilities are queried over confidential client transport.
          # Gateway health must not expose installed application rules or policy state.
          echo "Keymeld stack running (simulated enclaves, attestation disabled)"
          echo "  Gateway: http://127.0.0.1:$KEYMELD_PORT"
          echo "  Enclaves: 127.0.0.1:5000-5002 (TCP)"
          echo "  KMS: Moto at $KMS_ENDPOINT"
          echo "  Automatic Lightning Address payouts: $COORDINATOR_ESCROW_LNURL_ENABLED"
          if [ "$COORDINATOR_ESCROW_LNURL_ENABLED" = false ]; then
            echo "  Enable explicitly with COORDINATOR_ESCROW_LNURL_ENABLED=true run-keymeld"
          fi
        '';

        # Script: Stop keymeld
        stop-keymeld = pkgs.writeShellScriptBin "stop-keymeld" ''
          set -e
          DATA_DIR="''${DATA_DIR:-$PWD/data}"
          KEYMELD_DIR="$DATA_DIR/keymeld"

          for pidfile in "$KEYMELD_DIR"/*.pid; do
            if [ -f "$pidfile" ]; then
              pid=$(cat "$pidfile")
              if kill -0 "$pid" 2>/dev/null; then
                echo "Stopping process (pid $pid)..."
                kill "$pid" || true
              fi
              rm -f "$pidfile"
            fi
          done

          echo "Keymeld stopped"
        '';

        # Script: Run moto (AWS S3 mock) for local development
        run-moto = pkgs.writeShellScriptBin "run-moto" ''
          set -e
          export MOTO_PORT=''${MOTO_PORT:-"4566"}
          export DATA_DIR=''${DATA_DIR:-"$PWD/data"}
          export AWS_DEFAULT_REGION=''${AWS_DEFAULT_REGION:-"us-west-2"}
          export AWS_ACCESS_KEY_ID=''${AWS_ACCESS_KEY_ID:-"test"}
          export AWS_SECRET_ACCESS_KEY=''${AWS_SECRET_ACCESS_KEY:-"test"}

          MOTO_DIR="$DATA_DIR/moto"
          mkdir -p "$MOTO_DIR"

          # Check if already running
          if pgrep -f "moto_server" > /dev/null; then
            echo "Moto is already running"
            exit 0
          fi

          echo "Starting Moto (AWS S3 mock server)..."
          echo "  Port: $MOTO_PORT"
          echo "  Region: $AWS_DEFAULT_REGION"
          echo ""
          echo "Endpoint: http://127.0.0.1:$MOTO_PORT"
          echo "Use with AWS CLI: aws --endpoint-url=http://127.0.0.1:$MOTO_PORT s3 ..."

          # The dev shell exports LD_LIBRARY_PATH for cargo's OpenSSL build. That
          # path breaks Python's ssl module, so Moto and the AWS CLI run without it.
          env -u LD_LIBRARY_PATH ${moto-env}/bin/moto_server -p $MOTO_PORT > "$DATA_DIR/moto.log" 2>&1 &
          echo $! > "$MOTO_DIR/moto.pid"

          # A cold start compiles Moto's Python modules and can exceed a minute.
          ready=false
          for i in {1..120}; do
            if env -u LD_LIBRARY_PATH ${pkgs.curl}/bin/curl -s http://127.0.0.1:$MOTO_PORT > /dev/null 2>&1; then
              ready=true
              break
            fi
            if ! kill -0 "$(cat "$MOTO_DIR/moto.pid")" 2>/dev/null; then
              break
            fi
            sleep 1
          done
          if [ "$ready" != true ]; then
            echo "Moto did not start; see $DATA_DIR/moto.log" >&2
            exit 1
          fi
          echo "Moto is ready!"

          # Create the backup bucket used by local Litestream replication
          if env -u LD_LIBRARY_PATH AWS_ACCESS_KEY_ID=test AWS_SECRET_ACCESS_KEY=test \
            ${pkgs.awscli2}/bin/aws --endpoint-url=http://127.0.0.1:$MOTO_PORT \
            s3 mb s3://coordinator-db-backups > /dev/null 2>&1; then
            echo "Created S3 bucket: coordinator-db-backups"
          else
            echo "S3 bucket coordinator-db-backups already exists or could not be created"
          fi
        '';

        # Script: Stop moto
        stop-moto = pkgs.writeShellScriptBin "stop-moto" ''
          set -e
          DATA_DIR="''${DATA_DIR:-$PWD/data}"
          MOTO_DIR="$DATA_DIR/moto"

          if [ -f "$MOTO_DIR/moto.pid" ]; then
            pid=$(cat "$MOTO_DIR/moto.pid")
            if kill -0 "$pid" 2>/dev/null; then
              echo "Stopping Moto (pid $pid)..."
              kill "$pid" || true
            fi
            rm -f "$MOTO_DIR/moto.pid"
          fi

          # Also try pkill as fallback
          pkill -f "moto_server" 2>/dev/null || true

          echo "Moto stopped"
        '';

        # Script: Run litestream replication
        run-litestream = pkgs.writeShellScriptBin "run-litestream" ''
          set -e
          DATA_DIR="''${DATA_DIR:-$PWD/data}"
          CONFIG_FILE="''${LITESTREAM_CONFIG:-$PWD/config/litestream.yml}"

          if [ ! -f "$CONFIG_FILE" ]; then
            echo "Error: Litestream config not found at $CONFIG_FILE"
            echo "Run from project root or set LITESTREAM_CONFIG"
            exit 1
          fi

          # Check if moto is running for local dev
          if ! pgrep -f "moto_server" > /dev/null; then
            echo "Warning: Moto (S3 mock) is not running. Starting it..."
            run-moto
          fi

          echo "Starting Litestream replication..."
          echo "  Config: $CONFIG_FILE"
          echo "  Database: $DATA_DIR/coordinator.db"

          export AWS_ACCESS_KEY_ID=test
          export AWS_SECRET_ACCESS_KEY=test

          ${pkgs.litestream}/bin/litestream replicate -config "$CONFIG_FILE"
        '';

        # Script: Restore database from litestream backup
        restore-litestream = pkgs.writeShellScriptBin "restore-litestream" ''
          set -e
          DATA_DIR="''${DATA_DIR:-$PWD/data}"
          CONFIG_FILE="''${LITESTREAM_CONFIG:-$PWD/config/litestream.yml}"
          DB_PATH="$DATA_DIR/coordinator.db"

          if [ ! -f "$CONFIG_FILE" ]; then
            echo "Error: Litestream config not found at $CONFIG_FILE"
            exit 1
          fi

          # Check if moto is running for local dev
          if ! pgrep -f "moto_server" > /dev/null; then
            echo "Warning: Moto (S3 mock) is not running. Starting it..."
            run-moto
          fi

          echo "Restoring database from Litestream backup..."
          echo "  Config: $CONFIG_FILE"
          echo "  Target: $DB_PATH"

          export AWS_ACCESS_KEY_ID=test
          export AWS_SECRET_ACCESS_KEY=test

          # Use timestamp if provided
          if [ -n "$LITESTREAM_TIMESTAMP" ]; then
            echo "  Timestamp: $LITESTREAM_TIMESTAMP"
            ${pkgs.litestream}/bin/litestream restore -config "$CONFIG_FILE" -timestamp "$LITESTREAM_TIMESTAMP" "$DB_PATH"
          else
            ${pkgs.litestream}/bin/litestream restore -config "$CONFIG_FILE" -if-replica-exists "$DB_PATH"
          fi

          echo "Restore complete!"
        '';

        # Script: Start all services
        start-all = pkgs.writeShellScriptBin "start-all" ''
          set -e
          if ! command -v run-keymeld >/dev/null 2>&1; then
            echo "run-keymeld is not in this dev shell; enter the e2e shell with: nix develop .#e2e" >&2
            exit 1
          fi

          echo "Starting all development services..."
          echo ""

          start-regtest
          echo ""

          setup-lnd
          echo ""

          setup-channels
          echo ""

          run-keymeld
          echo ""

          echo "=========================================="
          echo "Development stack ready!"
          echo "=========================================="
          echo ""
          echo "Bitcoin RPC: http://coordinator:coordinatorpass@127.0.0.1:18443"
          echo "LND1 (coordinator): 127.0.0.1:10009, REST: 127.0.0.1:8080"
          echo "LND2 (participant): 127.0.0.1:10010, REST: 127.0.0.1:8081"
          echo "Keymeld Gateway: http://127.0.0.1:8090"
          echo ""
          echo "Use 'stop-all' to shut down all services"
        '';

        # Script: Stop all services
        stop-all = pkgs.writeShellScriptBin "stop-all" ''
          set -e
          echo "Stopping all services..."

          stop-keymeld || true
          stop-lnd || true
          stop-regtest || true
          stop-moto || true

          echo "All services stopped"
        '';

        # Script: Clean data directories
        clean-data = pkgs.writeShellScriptBin "clean-data" ''
          set -e
          DATA_DIR="''${DATA_DIR:-$PWD/data}"
          LOGS_DIR="''${LOGS_DIR:-$PWD/logs}"

          echo "Cleaning data and logs directories..."
          rm -rf "$DATA_DIR" "$LOGS_DIR"
          echo "Done"
        '';

        # ============================================
        # Development Shells
        # ============================================
        # Keep the default shell free of workspace Crane packages so editing
        # Rust/JS/HTML sources in a dirty tree never triggers release rebuilds
        # of the enclave binaries. Use `nix develop .#e2e` when running the
        # local simulated Keymeld enclave stack (`start-all` / `run-keymeld`).
        mkDevShell = { includeEnclaves ? false }: pkgs.mkShell {
          buildInputs = commonBuildInputs ++ [
            rustToolchain

            # Build tools
            pkgs.just
            pkgs.cargo-mutants
            pkgs.cargo-nextest
            pkgs.jq
            pkgs.curl

            # Database
            pkgs.sqlite
            pkgs.sqlx-cli

            # WASM
            pkgs.wasm-pack
            wasm-bindgen-cli

            # Bitcoin stack
            pkgs.bitcoind
            pkgs.bitcoin

            # Lightning
            pkgs.lnd

            # Utilities
            pkgs.socat
            pkgs.procps
            pkgs.netcat

            # Node.js and Playwright for E2E tests
            pkgs.nodejs_22
            pkgs.playwright-driver.browsers

            # AWS tools for S3 mocking
            moto-env
            pkgs.awscli2
            pkgs.litestream

            # Keymeld gateway + EIF helper
            keymeld-gateway
            build-coordinator-eif

            # Helper scripts
            start-regtest
            stop-regtest
            mine-blocks
            setup-lnd
            setup-channels
            stop-lnd
            stop-keymeld
            run-moto
            stop-moto
            run-litestream
            restore-litestream
            start-all
            stop-all
            clean-data
          ] ++ pkgs.lib.optionals includeEnclaves [
            # Workspace-built Keymeld binaries for local e2e enclave simulation
            coordinator-verifier-enclave-simulation
            coordinator-payout-witness
            coordinator-lnurl-relay
            run-keymeld
          ];

          nativeBuildInputs = shellNativeBuildInputs;
          # Cross-compile secp256k1 without host glibc headers from cc-wrapper.
          CC_wasm32_unknown_unknown = "${wasm32-clang}/bin/wasm32-clang";

          shellHook = ''
            export DATA_DIR="$PWD/data"
            export LOGS_DIR="$PWD/logs"
            mkdir -p "$DATA_DIR" "$LOGS_DIR"

            # sccache prohibits CARGO_INCREMENTAL=1; disable incremental builds
            # when a rustc wrapper is active so sccache can cache compilations.
            if [ -n "''${RUSTC_WRAPPER:-}" ]; then
              export CARGO_INCREMENTAL=0
            elif [ -z "''${CARGO_INCREMENTAL+x}" ]; then
              export CARGO_INCREMENTAL=1
            fi

            # Playwright browser path from Nix
            export PLAYWRIGHT_BROWSERS_PATH="${pkgs.playwright-driver.browsers}"
            export PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1

            echo ""
            echo "Coordinator Development Environment${pkgs.lib.optionalString includeEnclaves " (e2e + simulated enclaves)"}"
            echo "===================================="
            echo ""
            echo "Quick start:"
            echo "  just start    - Start all services (requires: nix develop .#e2e)"
            echo "  just stop     - Stop all services"
            echo "  just test     - Run tests"
            echo "  just build    - Build the project"
            echo ""
            echo "Individual services:"
            echo "  start-regtest   - Start bitcoind in regtest mode"
            echo "  setup-lnd       - Start LND nodes"
            echo "  setup-channels  - Create channels between LND nodes"
            echo "  run-keymeld     - Start keymeld gateway + enclaves (nix develop .#e2e)"
            echo "  mine-blocks N   - Mine N blocks"
            echo ""
            echo "Litestream (database backup):"
            echo "  run-moto        - Start Moto (S3 mock) server"
            echo "  run-litestream  - Start database replication"
            echo "  restore-litestream - Restore database from backup"
            echo ""
            echo "Playwright E2E tests:"
            echo "  just playwright         - Run browser tests"
            echo "  just playwright-headed  - Run with visible browser"
            echo "  just playwright-ui      - Interactive test UI"
            echo ""
            echo "Use 'just help' to see all available commands"
            echo ""
          '';

          inherit (commonEnvs) SQLX_OFFLINE RUST_LOG OPENSSL_NO_VENDOR;
        };

        devShell = mkDevShell { includeEnclaves = false; };
        e2eDevShell = mkDevShell { includeEnclaves = true; };


        # Docker image for k8s deployment
        # Combine frontend assets with WASM module
        # Frontend assets - copy actual files (not symlinks) to ensure they're in the Docker image
        frontend-assets = pkgs.runCommand "coordinator-frontend-assets" {
          # Force rebuild when coordinator or wasm changes
          inherit coordinator coordinator-wasm;
          nativeBuildInputs = [ pkgs.brotli ];
        } ''
          mkdir -p $out/app/ui/pkg

          # The coordinator binary embeds its scripts and styles; the UI
          # directory holds only the WASM module (actual files, not symlinks).
          cp -rL ${coordinator-wasm}/pkg/* $out/app/ui/pkg/
          # Brotli and gzip copies beside each, which the server sends to
          # browsers that accept them instead of compressing every download.
          for f in $out/app/ui/pkg/*.js $out/app/ui/pkg/*.wasm; do
            brotli -q 11 -k "$f"
            gzip -9 -k -n "$f"
          done

          # Verify critical files exist
          for f in pkg/coordinator_wasm.js pkg/coordinator_wasm_bg.wasm; do
            if [ ! -f "$out/app/ui/$f" ]; then
              echo "ERROR: Missing required file: $f"
              echo "Contents of $out/app/ui/:"
              ls -la $out/app/ui/
              exit 1
            fi
          done
          echo "Frontend assets verified successfully"
        '';
        # Symlinks for binaries at standard paths (for k8s helm charts)
        bin-links = pkgs.runCommand "coordinator-bin-links" {
          inherit coordinator;
        } ''
          mkdir -p $out/bin
          ln -s ${coordinator}/bin/coordinator $out/bin/coordinator
        '';


        # Docker image for k8s deployment
        docker-coordinator = pkgs.dockerTools.buildLayeredImage {
          name = "coordinator";
          tag = "latest";
          contents = [
            coordinator
            wallet-cli
            frontend-assets
            bin-links
            pkgs.cacert
            pkgs.tzdata
          ];
          config = {
            Cmd = [ "${coordinator}/bin/coordinator" ];
            Env = [
              "SSL_CERT_FILE=${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt"
              "RUST_LOG=info"
            ];
            ExposedPorts = {
              "8080/tcp" = {};
            };
            WorkingDir = "/data";
            Volumes = {
              "/data" = {};
            };
          };
        };


        # Docker image for synth service
        docker-synth = pkgs.dockerTools.buildLayeredImage {
          name = "synth";
          tag = "latest";
          contents = [
            synth
            pkgs.cacert
            pkgs.tzdata
          ];
          config = {
            Cmd = [ "${synth}/bin/synth" ];
            Env = [
              "SSL_CERT_FILE=${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt"
              "RUST_LOG=info"
            ];
            ExposedPorts = {
              "9980/tcp" = {};
            };
            WorkingDir = "/data";
            Volumes = {
              "/data" = {};
            };
          };
        };

      in {
        packages = {
          default = coordinator;
          inherit coordinator coordinator-wasm coordinator-recover-wasm recovery-page wallet-cli synth docker-coordinator docker-synth;
          inherit coordinator-verifier-enclave coordinator-verifier-enclave-lnurl coordinator-verifier-enclave-simulation coordinator-lnurl-relay coordinator-payout-witness;
          inherit docker-coordinator-verifier-enclave docker-coordinator-verifier-enclave-lnurl docker-coordinator-lnurl-relay;
          inherit build-coordinator-eif;
          inherit start-regtest stop-regtest mine-blocks;
          inherit setup-lnd setup-channels stop-lnd;
          inherit run-keymeld stop-keymeld;
          inherit run-moto stop-moto run-litestream restore-litestream;
          inherit start-all stop-all clean-data;
        };

        devShells = {
          default = devShell;
          e2e = e2eDevShell;
          # Nightly toolchain + cargo-fuzz for libFuzzer targets under fuzz/.
          fuzz = pkgs.mkShell {
            buildInputs = commonBuildInputs ++ [
              (pkgs.rust-bin.selectLatestNightlyWith (toolchain:
                toolchain.minimal.override { extensions = [ "llvm-tools-preview" ]; }
              ))
              pkgs.cargo-fuzz
              pkgs.just
            ];
            nativeBuildInputs = shellNativeBuildInputs;
            inherit (commonEnvs) SQLX_OFFLINE RUST_LOG OPENSSL_NO_VENDOR;
            CARGO_INCREMENTAL = "0";
          };
        };

        # For CI: expose checks
        checks = {
          inherit coordinator;

          # Clippy check
          coordinator-clippy = craneLib.cargoClippy ({
            inherit src;
            cargoArtifacts = workspaceDeps;
            buildInputs = commonBuildInputs;
            nativeBuildInputs = commonNativeBuildInputs;
            cargoClippyExtraArgs = "--all-targets -- -D warnings";
          } // commonEnvs);

          # Format check
          coordinator-fmt = craneLib.cargoFmt {
            inherit src;
          };

          # Test check
          coordinator-test = craneLib.cargoTest ({
            inherit src;
            cargoArtifacts = workspaceDeps;
            buildInputs = commonBuildInputs;
            nativeBuildInputs = commonNativeBuildInputs;
          } // commonEnvs);
        };
      });
}
